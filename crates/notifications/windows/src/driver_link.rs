//! The feature side of `bluetooth::ancs::driver`: settings, sink,
//! session state, toasts, icons and app names. Also the icon cache as the media
//! flyout's [`AppIcons`].

use crate::config::Settings;
use crate::engine::{Engine, EngineActions, SessionState, ToastCommand, ToastScenario};
use crate::error::AppResult;
use crate::output::event::*;
use crate::output::Sink;
use crate::win::toast::{
    DismissReason as WinDismiss, Scenario, ToastBehavior, ToastInteraction, Toaster,
};
use bluetooth::ancs::driver::AncsFeature;
use logging::timeline::Tracker;
use media_ios::ams::client::AmsHub;
use media_windows::media::AppIcons;
use std::time::Instant;
use tokio::sync::mpsc;

pub struct AncsApp {
    settings: Settings,
    sink: Box<dyn Sink>,
    /// Moved into each `Engine` and reclaimed when it retires.
    session: Option<SessionState>,
    icons: crate::icons::IconCache,
    media: Option<AmsHub>,
    names: std::collections::HashMap<String, String>,
    /// `None`: names are not kept between runs.
    names_path: Option<std::path::PathBuf>,
    identities: crate::win::toast_identity::Identities,
}

impl AncsApp {
    pub fn new(
        mut settings: Settings,
        sink: Box<dyn Sink>,
        media: Option<AmsHub>,
        icons: crate::icons::IconCache,
    ) -> Self {
        proxy_user_dismissals(&mut settings);
        logging::notiflog::enable();
        let names_path = settings
            .app_name_cache
            .then(crate::app_names::default_path)
            .flatten();
        let names = names_path
            .as_deref()
            .map(crate::app_names::load)
            .unwrap_or_default();
        // icons on disk before these apps' next notification
        icons.prefetch_all(names.keys().cloned().collect());
        let mut session = SessionState::new();
        session.remembered = names.clone();
        let identities = crate::win::toast_identity::Identities::new(
            names_path
                .is_some()
                .then(crate::win::toast_identity::default_path)
                .flatten(),
        );
        AncsApp {
            identities,
            settings,
            sink,
            session: Some(session),
            names,
            names_path,
            icons,
            media,
        }
    }
}

impl AncsFeature for AncsApp {
    type Engine = Engine;
    type Presenter = Toaster;
    type Interaction = ToastInteraction;

    fn connection(&mut self, phase: ConnectionPhase) {
        self.sink.emit(&OutputEvent::Connection(phase));
    }

    fn pairing(&mut self, phase: PairingPhase) {
        self.sink.emit(&OutputEvent::Pairing(phase));
    }

    fn error(&mut self, detail: String) {
        self.sink.emit(&OutputEvent::Error { detail, uid: None });
    }

    fn new_engine(&mut self) -> Engine {
        let session = self.session.take().unwrap_or_default();
        Engine::new(self.settings.clone(), session)
    }

    fn rebuild_engine(&mut self, engine: Engine) -> Engine {
        let carried = engine.into_session_state();
        Engine::new(self.settings.clone(), carried)
    }

    fn retire_engine(&mut self, engine: Engine) {
        self.session = Some(engine.into_session_state());
    }

    fn new_presenter(
        &mut self,
        interactions: mpsc::UnboundedSender<ToastInteraction>,
    ) -> AppResult<Toaster> {
        let mut toaster = Toaster::new(
            interactions,
            self.icons.clone(),
            self.identities.clone(),
            self.settings.presenter,
            self.settings.overlay,
        )?;
        toaster.warm_up();
        Ok(toaster)
    }

    fn on_interaction(
        &mut self,
        engine: &mut Engine,
        interaction: ToastInteraction,
    ) -> EngineActions {
        match interaction {
            ToastInteraction::Activated { uid, action } => engine.on_toast_activated(uid, action),
            ToastInteraction::Dismissed { uid, reason } => {
                engine.on_toast_dismissed(uid, map_dismiss(reason))
            }
        }
    }

    fn emit(&mut self, actions: EngineActions, toaster: &mut Toaster, latency: &mut Tracker) {
        for app_id in &actions.icon_hints {
            self.icons.prefetch(app_id);
        }
        // a ringing call's caller first: the call screen waits on nothing else
        for event in &actions.events {
            if let OutputEvent::Notification { record, replay: false } = event {
                if record.category.is_incoming_call() && !record.title.value.is_empty() {
                    crate::api::incoming_call(&record.title.value);
                }
            }
        }
        // toasts first, log lines after
        let mut failures = Vec::new();
        for cmd in &actions.toasts {
            let start = Instant::now();
            let res = run_toast_command(toaster, cmd);
            match cmd {
                ToastCommand::Show { record, .. } => {
                    if let Some(r) = latency.toast(record.uid, start, Instant::now()) {
                        crate::console::event("latency", &r.to_json());
                    }
                }
                ToastCommand::Remove { uid } => latency.abandon(*uid),
                ToastCommand::Failure { .. } => {}
            }
            if let Err(e) = res {
                failures.push(OutputEvent::Toast {
                    uid: toast_command_uid(cmd),
                    app_name: toast_command_app_name(cmd),
                    phase: ToastPhase::Failed {
                        detail: format!("{e}"),
                    },
                });
            }
        }
        let mut names_changed = false;
        for event in actions.events.iter().chain(failures.iter()) {
            self.sink.emit(event);
            if let OutputEvent::AppInfo {
                app_id,
                display_name,
            } = event
            {
                if let Some(media) = &self.media {
                    media.learn_app(app_id, display_name);
                }
                if self.names_path.is_some() {
                    names_changed |= crate::app_names::learn(&mut self.names, app_id, display_name);
                }
            }
        }
        if names_changed {
            if let Some(p) = &self.names_path {
                if let Err(e) = crate::app_names::save(p, &self.names) {
                    tracing::debug!("could not save app names: {e}");
                }
            }
        }
    }
}

/// Closing a toast (X, swipe) clears the notification on the phone too, with
/// its negative action. Our own Hide() and timeouts never do; the engine also never declines a
/// ringing call this way.
fn proxy_user_dismissals(settings: &mut Settings) {
    settings.dismiss_sends_negative = true;
}

fn map_dismiss(r: WinDismiss) -> crate::model::DismissReason {
    match r {
        WinDismiss::UserCanceled => crate::model::DismissReason::UserCanceled,
        WinDismiss::TimedOut => crate::model::DismissReason::TimedOut,
        WinDismiss::ApplicationHidden => crate::model::DismissReason::ApplicationHidden,
    }
}

fn map_scenario(s: ToastScenario) -> Scenario {
    match s {
        ToastScenario::Default => Scenario::Default,
        ToastScenario::IncomingCall => Scenario::IncomingCall,
        ToastScenario::Urgent => Scenario::Urgent,
    }
}

fn toast_command_uid(cmd: &ToastCommand) -> u32 {
    match cmd {
        ToastCommand::Show { record, .. } => record.uid,
        ToastCommand::Remove { uid } => *uid,
        ToastCommand::Failure { uid, .. } => *uid,
    }
}

fn toast_command_app_name(cmd: &ToastCommand) -> String {
    match cmd {
        ToastCommand::Show { record, .. } => record.display_name(),
        ToastCommand::Remove { .. } => String::new(),
        ToastCommand::Failure { app_name, .. } => app_name.clone(),
    }
}

fn run_toast_command(toaster: &mut Toaster, cmd: &ToastCommand) -> AppResult<()> {
    match cmd {
        ToastCommand::Show {
            record,
            suppress_popup,
            scenario,
            update,
        } => {
            logging::notiflog::log(
                "show",
                &format!(
                    "uid={} app={} category={:?} flags=0x{:02x} update={update} silent={suppress_popup} scenario={scenario:?}",
                    record.uid, record.app_id, record.category, record.flags.0
                ),
            );
            let behavior = ToastBehavior {
                suppress_popup: *suppress_popup,
                scenario: map_scenario(*scenario),
            };
            toaster.show(record, behavior, *update)
        }
        ToastCommand::Remove { uid } => {
            logging::notiflog::log("ancs-removed", &format!("uid={uid}"));
            toaster.remove(*uid)
        }
        ToastCommand::Failure {
            uid,
            app_name,
            detail,
        } => toaster.show_failure(*uid, app_name, detail),
    }
}

impl AppIcons for crate::icons::IconCache {
    fn fetch_enabled(&self) -> bool {
        crate::icons::IconCache::fetch_enabled(self)
    }
    fn search_bundle_id(&self, name: &str) -> Result<Option<String>, String> {
        crate::icons::search_bundle_id(name)
    }
    fn resolve(&self, bundle: &str) -> Option<String> {
        crate::icons::IconCache::resolve(self, bundle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigFile;
    use clap::Parser;

    fn proxying_engine() -> Engine {
        let cli = crate::cli::Cli::parse_from(["tetherly"]);
        let mut settings = Settings::resolve(&cli, &ConfigFile::default());
        proxy_user_dismissals(&mut settings);
        Engine::new(settings, SessionState::new())
    }

    fn sent_negative(a: &EngineActions) -> bool {
        a.events.iter().any(|e| {
            matches!(
                e,
                OutputEvent::ActionSent {
                    action: crate::model::ActionKind::Negative,
                    ..
                }
            )
        })
    }

    #[test]
    fn only_a_user_dismissal_clears_the_notification_on_the_phone() {
        let mut eng = proxying_engine();
        let user = eng.on_toast_dismissed(7, map_dismiss(WinDismiss::UserCanceled));
        assert!(sent_negative(&user), "X or swipe proxies to the phone");
        let mut eng = proxying_engine();
        for own in [WinDismiss::ApplicationHidden, WinDismiss::TimedOut] {
            let a = eng.on_toast_dismissed(8, map_dismiss(own));
            assert!(!sent_negative(&a), "our own Hide() or a timeout: {own:?}");
        }
    }
}
