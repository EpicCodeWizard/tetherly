//! The ANCS state machine: Control Point queue, response reassembly, app
//! names and toast decisions. WinRT-free; the driver feeds it bytes and runs
//! the `EngineActions` it returns.

use crate::ancs::{
    encode, ActionId, AppAttributeId, AttributeLimits, CategoryId, DataSourceResponse, EventId,
    NotificationAttributeId, NotificationSourceEvent, Reassembler, ReassemblyState,
};
use crate::config::Settings;
use crate::filter::{Filter, FloodControl};
use crate::model::{ActionKind, AppNameCache, DismissReason, NotificationRecord};
use crate::output::event::*;
use std::collections::HashMap;
use std::time::Duration;

/// Run by the driver, which owns the real `Toaster`.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // low-rate, short-lived; boxing buys nothing
pub enum ToastCommand {
    Show {
        record: NotificationRecord,
        suppress_popup: bool,
        scenario: ToastScenario,
        update: bool,
    },
    Remove {
        uid: u32,
    },
    Failure {
        uid: u32,
        app_name: String,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastScenario {
    Default,
    IncomingCall,
    Urgent,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // one per queued command; boxing buys nothing
enum Pending {
    NotificationAttrs {
        record: NotificationRecord,
        modified: bool,
        replay: bool,
    },
    /// `deferred: None` refreshes a name remembered from an earlier session
    /// after its toast already went out.
    AppAttrs {
        app_id: String,
        deferred: Option<Box<Pending>>,
    },
    /// No Data Source response; success is silent, 0xA3 shows a failure.
    Action {
        uid: u32,
        action: ActionKind,
        app_name: String,
    },
}

impl Pending {
    /// Reassembly is complete once all of these have arrived.
    fn expected_attribute_ids(&self) -> Vec<u8> {
        match self {
            Pending::NotificationAttrs { .. } => NotificationAttributeId::ALL
                .iter()
                .map(|a| *a as u8)
                .collect(),
            Pending::AppAttrs { .. } => vec![AppAttributeId::DisplayName as u8],
            Pending::Action { .. } => Vec::new(),
        }
    }
}

struct QueuedCommand {
    bytes: Vec<u8>,
    pending: Pending,
}

pub struct Engine {
    settings: Settings,
    limits: AttributeLimits,
    filter: Filter,
    flood: FloodControl,
    app_cache: AppNameCache,
    remembered: HashMap<String, String>,
    reassembler: Reassembler,

    queue: std::collections::VecDeque<QueuedCommand>,
    in_flight: Option<Pending>,
    command_timeout: Duration,

    /// Removed events carry no attributes; this also lets dismissal spot an
    /// IncomingCall.
    shown_categories: HashMap<u32, CategoryId>,
    shown_names: HashMap<u32, String>,
}

#[derive(Default)]
pub struct EngineActions {
    pub events: Vec<OutputEvent>,
    pub toasts: Vec<ToastCommand>,
    /// At most one per step: the queue is serialized.
    pub write: Option<Vec<u8>>,
    /// A Data Source response finished (complete or malformed) this step.
    pub response_complete: bool,
    /// Icons wanted soon; the toast may still be waiting for the app name.
    pub icon_hints: Vec<String>,
}

/// Survives engine rebuilds on reconnect and Service Changed: the name cache
/// (no re-fetch) and the flood window (reconnects are when floods happen).
pub struct SessionState {
    pub app_cache: AppNameCache,
    pub flood: FloodControl,
    /// Names from earlier runs, not yet confirmed with the phone.
    pub remembered: HashMap<String, String>,
}

impl SessionState {
    pub fn new() -> Self {
        SessionState {
            app_cache: AppNameCache::new(),
            flood: FloodControl::new(),
            remembered: HashMap::new(),
        }
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new(settings: Settings, session: SessionState) -> Self {
        let limits = settings.attribute_limits();
        let filter = Filter::from_settings(&settings);
        Engine {
            settings,
            limits,
            filter,
            flood: session.flood,
            app_cache: session.app_cache,
            remembered: session.remembered,
            reassembler: Reassembler::new(),
            queue: std::collections::VecDeque::new(),
            in_flight: None,
            command_timeout: Duration::from_secs(5),
            shown_categories: HashMap::new(),
            shown_names: HashMap::new(),
        }
    }

    pub fn into_session_state(self) -> SessionState {
        SessionState {
            app_cache: self.app_cache,
            flood: self.flood,
            remembered: self.remembered,
        }
    }

    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    /// False for Perform Notification Action: no response, so no timeout to arm.
    pub fn in_flight_expects_response(&self) -> bool {
        matches!(
            self.in_flight,
            Some(Pending::NotificationAttrs { .. }) | Some(Pending::AppAttrs { .. })
        )
    }

    /// For the latency timeline. `None` for actions and an empty slot.
    pub fn in_flight_info(&self) -> Option<(u32, crate::notify_latency::Exchange)> {
        use crate::notify_latency::Exchange;
        match self.in_flight.as_ref()? {
            Pending::NotificationAttrs { record, .. } => Some((record.uid, Exchange::Attributes)),
            Pending::AppAttrs { deferred, .. } => match deferred.as_deref() {
                Some(Pending::NotificationAttrs { record, .. }) => {
                    Some((record.uid, Exchange::AppName))
                }
                _ => None,
            },
            Pending::Action { .. } => None,
        }
    }

    /// Call after a successful Control Point write. Completes a Perform
    /// Notification Action; a no-op for `Get*`, which the response completes.
    pub fn on_command_written(&mut self) -> EngineActions {
        let mut actions = EngineActions::default();
        if matches!(self.in_flight, Some(Pending::Action { .. })) {
            if let Some(Pending::Action { uid, .. }) = self.in_flight.take() {
                actions.events.push(OutputEvent::ActionResult {
                    uid,
                    outcome: ActionOutcome::Success,
                });
            }
            self.pump(&mut actions);
        }
        actions
    }

    pub fn on_notification_source(&mut self, bytes: &[u8]) -> EngineActions {
        let mut actions = EngineActions::default();
        let ev = match NotificationSourceEvent::parse(bytes) {
            Some(ev) => ev,
            None => {
                actions.events.push(OutputEvent::Raw {
                    context: "notification source: short packet".into(),
                    hex: to_hex(bytes),
                });
                return actions;
            }
        };

        logging::notiflog::log(
            "ancs",
            &format!(
                "event={:?} uid={} category={:?} flags=0x{:02x} count={}",
                ev.event_id, ev.notification_uid, ev.category_id, ev.event_flags.0, ev.category_count
            ),
        );
        if let EventId::Unknown(v) = ev.event_id {
            actions.events.push(OutputEvent::Raw {
                context: format!("unknown EventID 0x{v:02x}"),
                hex: to_hex(bytes),
            });
        }
        if let CategoryId::Unknown(v) = ev.category_id {
            actions.events.push(OutputEvent::Raw {
                context: format!("unknown CategoryID 0x{v:02x}"),
                hex: to_hex(bytes),
            });
        }
        if ev.event_flags.unknown_bits() != 0 {
            actions.events.push(OutputEvent::Raw {
                context: format!(
                    "unknown EventFlags bits 0x{:02x}",
                    ev.event_flags.unknown_bits()
                ),
                hex: to_hex(bytes),
            });
        }

        match ev.event_id {
            EventId::Removed => {
                let record = NotificationRecord::from_source(&ev);
                let uid = ev.notification_uid;
                actions.events.push(OutputEvent::Notification {
                    record: record.clone(),
                    replay: false,
                });
                actions.toasts.push(ToastCommand::Remove { uid });
                actions.events.push(OutputEvent::Toast {
                    uid,
                    app_name: record.display_name(),
                    phase: ToastPhase::Removed,
                });
                self.shown_categories.remove(&uid);
                self.shown_names.remove(&uid);
            }
            EventId::Added | EventId::Modified | EventId::Unknown(_) => {
                // unknown event ids fetch like Added (already logged raw above)
                let modified = matches!(ev.event_id, EventId::Modified);
                let record = NotificationRecord::from_source(&ev);
                let replay = ev.event_flags.pre_existing();
                let cmd = encode::get_notification_attributes(ev.notification_uid, &self.limits);
                self.enqueue(QueuedCommand {
                    bytes: cmd,
                    pending: Pending::NotificationAttrs {
                        record,
                        modified,
                        replay,
                    },
                });
                self.pump(&mut actions);
            }
        }
        actions
    }

    pub fn on_data_source(&mut self, bytes: &[u8]) -> EngineActions {
        let mut actions = EngineActions::default();

        // ANCS errors arrive as the Control Point write result, not here
        match self.reassembler.push(bytes) {
            ReassemblyState::NeedMore => {}
            ReassemblyState::Malformed(e) => {
                actions.response_complete = true;
                actions.events.push(OutputEvent::Error {
                    detail: format!("malformed data source response: {e}"),
                    uid: None,
                });
                self.in_flight = None;
                self.pump(&mut actions);
            }
            ReassemblyState::Complete(resp) => {
                actions.response_complete = true;
                let finished = self.in_flight.take();
                if let Some(Pending::NotificationAttrs { record, .. }) = &finished {
                    logging::notiflog::log("fetch-end", &format!("uid={}", record.uid));
                }
                self.handle_response(resp, finished, &mut actions);
                self.pump(&mut actions);
            }
        }
        actions
    }

    /// The Control Point write failed; ANCS errors 0xA0..0xA3 come back here.
    pub fn on_command_error(&mut self, detail: &str) -> EngineActions {
        let mut actions = EngineActions::default();
        // 0xA2 usually means the notification was dismissed before the fetch landed
        let is_invalid_param = detail.contains("0xA2");
        if let Some(pending) = self.in_flight.take() {
            match pending {
                Pending::NotificationAttrs { record, .. } => {
                    if is_invalid_param {
                        actions.events.push(OutputEvent::Error {
                            detail: format!(
                                "notification #{} vanished before fetch (0xA2 Invalid Parameter); dropping",
                                record.uid
                            ),
                            uid: Some(record.uid),
                        });
                    } else {
                        actions.events.push(OutputEvent::Error {
                            detail: format!("notification fetch failed: {detail}"),
                            uid: Some(record.uid),
                        });
                    }
                }
                Pending::AppAttrs {
                    app_id,
                    deferred: None,
                } => {
                    // keep the remembered name
                    actions.events.push(OutputEvent::Error {
                        detail: format!("app-name refresh for {app_id} failed: {detail}"),
                        uid: None,
                    });
                }
                Pending::AppAttrs {
                    app_id,
                    deferred: Some(deferred),
                } => {
                    // empty name: the bundle id stands in
                    self.app_cache.insert(&app_id, "");
                    actions.events.push(OutputEvent::Error {
                        detail: format!("app-name fetch for {app_id} failed: {detail}"),
                        uid: None,
                    });
                    if let Pending::NotificationAttrs {
                        record,
                        modified,
                        replay,
                    } = *deferred
                    {
                        self.finish_notification(record, modified, replay, &mut actions);
                    }
                }
                Pending::Action {
                    uid,
                    action,
                    app_name,
                } => {
                    tracing::debug!(uid, ?action, "action write failed");
                    actions.events.push(OutputEvent::ActionResult {
                        uid,
                        outcome: ActionOutcome::Failed {
                            detail: detail.to_string(),
                        },
                    });
                    if detail.contains("0xA3") {
                        actions.toasts.push(ToastCommand::Failure {
                            uid,
                            app_name,
                            detail: "action failed on phone".into(),
                        });
                    }
                }
            }
        }
        self.pump(&mut actions);
        actions
    }

    /// Drops the in-flight command and resets reassembly so the queue proceeds.
    pub fn on_command_timeout(&mut self) -> EngineActions {
        let mut actions = EngineActions::default();
        if let Some(pending) = self.in_flight.take() {
            let uid = pending_uid(&pending);
            actions.events.push(OutputEvent::Error {
                detail: "Control Point command timed out (no Data Source response in 5 s)".into(),
                uid,
            });
        }
        self.reassembler.reset();
        self.pump(&mut actions);
        actions
    }

    pub fn on_toast_activated(&mut self, uid: u32, action: ActionKind) -> EngineActions {
        let mut actions = EngineActions::default();
        let app_name = self.app_name_for_uid(uid);
        actions.events.push(OutputEvent::Toast {
            uid,
            app_name: app_name.clone(),
            phase: ToastPhase::Clicked {
                action,
                label: action.label().to_string(),
            },
        });
        self.send_action(uid, action, app_name, &mut actions);
        actions
    }

    /// Sends Negative only with `dismiss_sends_negative`, and never for an
    /// IncomingCall.
    pub fn on_toast_dismissed(&mut self, uid: u32, reason: DismissReason) -> EngineActions {
        let mut actions = EngineActions::default();
        let app_name = self.app_name_for_uid(uid);
        actions.events.push(OutputEvent::Toast {
            uid,
            app_name: app_name.clone(),
            phase: ToastPhase::Dismissed {
                reason: reason.as_str().to_string(),
            },
        });

        // timeouts and app-hidden are not an intent signal
        if reason != DismissReason::UserCanceled {
            return actions;
        }
        if !self.settings.dismiss_sends_negative {
            return actions;
        }
        // negative on a ringing call is Decline; not configurable
        if matches!(self.shown_categories.get(&uid), Some(c) if c.is_incoming_call()) {
            actions.events.push(OutputEvent::Error {
                detail: format!(
                    "dismissal of IncomingCall #{uid} did NOT send negative (safeguard)"
                ),
                uid: Some(uid),
            });
            return actions;
        }
        self.send_action(uid, ActionKind::Negative, app_name, &mut actions);
        actions
    }

    fn send_action(
        &mut self,
        uid: u32,
        action: ActionKind,
        app_name: String,
        actions: &mut EngineActions,
    ) {
        let action_id = match action {
            ActionKind::Positive => ActionId::Positive,
            ActionKind::Negative => ActionId::Negative,
        };
        let cmd = encode::perform_notification_action(uid, action_id);
        actions.events.push(OutputEvent::ActionSent {
            uid,
            action,
            app_name: app_name.clone(),
        });
        self.enqueue(QueuedCommand {
            bytes: cmd,
            pending: Pending::Action {
                uid,
                action,
                app_name,
            },
        });
        self.pump(actions);
    }

    /// Does not pump: callers decide when the next command goes out.
    fn enqueue(&mut self, cmd: QueuedCommand) {
        self.queue.push_back(cmd);
    }

    /// The only place `in_flight` is set.
    fn pump(&mut self, actions: &mut EngineActions) {
        if self.in_flight.is_some() {
            return;
        }
        if let Some(cmd) = self.queue.pop_front() {
            if let Pending::NotificationAttrs { record, .. } = &cmd.pending {
                logging::notiflog::log(
                    "fetch-start",
                    &format!("uid={} queued={}", record.uid, self.queue.len()),
                );
            }
            self.reassembler.begin(cmd.pending.expected_attribute_ids());
            self.in_flight = Some(cmd.pending);
            actions.write = Some(cmd.bytes);
        }
    }

    /// `finished` was already taken out of the slot by the caller.
    fn handle_response(
        &mut self,
        resp: DataSourceResponse,
        finished: Option<Pending>,
        actions: &mut EngineActions,
    ) {
        match resp {
            DataSourceResponse::NotificationAttributes { uid, attributes } => {
                if let Some(Pending::NotificationAttrs {
                    mut record,
                    modified,
                    replay,
                }) = finished
                {
                    if record.uid != uid {
                        tracing::warn!(
                            expected = record.uid,
                            got = uid,
                            "uid mismatch in response"
                        );
                    }
                    record.apply_attributes(&attributes);
                    self.finish_notification(record, modified, replay, actions);
                } else {
                    actions.events.push(OutputEvent::Error {
                        detail: format!("unexpected notification-attributes response for #{uid}"),
                        uid: Some(uid),
                    });
                }
            }
            DataSourceResponse::AppAttributes { app_id, attributes } => {
                let display = attributes
                    .iter()
                    .find(|a| a.id == crate::ancs::AppAttributeId::DisplayName as u8)
                    .map(|a| a.as_string())
                    .unwrap_or_default();
                self.app_cache.insert(&app_id, &display);
                actions.events.push(OutputEvent::AppInfo {
                    app_id: app_id.clone(),
                    display_name: self.app_cache.get(&app_id).unwrap_or(&app_id).to_string(),
                });
                if let Some(Pending::AppAttrs {
                    deferred: Some(deferred),
                    ..
                }) = finished
                {
                    if let Pending::NotificationAttrs {
                        record,
                        modified,
                        replay,
                    } = *deferred
                    {
                        self.finish_notification(record, modified, replay, actions);
                    }
                }
            }
        }
    }

    fn finish_notification(
        &mut self,
        mut record: NotificationRecord,
        modified: bool,
        replay: bool,
        actions: &mut EngineActions,
    ) {
        // start the icon download now, alongside the name exchange: the first
        // toast from a new app waits for its icon
        if !record.app_id.is_empty() && !actions.icon_hints.contains(&record.app_id) {
            actions.icon_hints.push(record.app_id.clone());
        }

        if !record.app_id.is_empty() && !self.app_cache.contains(&record.app_id) {
            let app_id = record.app_id.clone();
            let cmd = encode::get_app_attributes(&app_id);
            // known from an earlier run: toast now, confirm the name afterwards
            if let Some(name) = self.remembered.remove(&app_id) {
                self.app_cache.insert(&app_id, &name);
                self.enqueue(QueuedCommand {
                    bytes: cmd,
                    pending: Pending::AppAttrs {
                        app_id,
                        deferred: None,
                    },
                });
                record.app_name = name;
                self.emit_notification(record, modified, replay, actions);
                return;
            }
            let deferred = Pending::NotificationAttrs {
                record,
                modified,
                replay,
            };
            self.enqueue(QueuedCommand {
                bytes: cmd,
                pending: Pending::AppAttrs {
                    app_id,
                    deferred: Some(Box::new(deferred)),
                },
            });
            return;
        }

        if let Some(name) = self.app_cache.get(&record.app_id) {
            record.app_name = name.to_string();
        } else if record.app_name.is_empty() {
            record.app_name = record.app_id.clone();
        }

        self.emit_notification(record, modified, replay, actions);
    }

    fn emit_notification(
        &mut self,
        record: NotificationRecord,
        modified: bool,
        replay: bool,
        actions: &mut EngineActions,
    ) {
        // a call ringing at subscribe is ringing now, not history: it pops and names the caller
        // like one that rang while connected
        let replay = replay && !record.category.is_incoming_call();
        // always logged in full, whatever the filters and flood control say
        actions.events.push(OutputEvent::Notification {
            record: record.clone(),
            replay,
        });

        self.shown_categories.insert(record.uid, record.category);
        self.shown_names.insert(record.uid, record.display_name());

        if !self.filter.allows(&record) {
            return;
        }

        if replay && !self.settings.replay {
            return;
        }

        let scenario = if record.category.is_incoming_call() {
            ToastScenario::IncomingCall
        } else if record.flags.important() {
            ToastScenario::Urgent
        } else {
            ToastScenario::Default
        };

        let mut suppress_popup = record.flags.silent() && !self.settings.show_silent;

        if replay {
            suppress_popup = true;
        }

        // by default Modified re-pops so new content in a thread is seen
        if modified && self.settings.quiet_modify {
            suppress_popup = true;
        }

        // ringing calls are exempt from flood control
        let is_incoming = record.category.is_incoming_call();
        if !suppress_popup && !is_incoming && !self.flood.allow_popup() {
            suppress_popup = true;
            actions.events.push(OutputEvent::Toast {
                uid: record.uid,
                app_name: record.display_name(),
                phase: ToastPhase::FloodSuppressed,
            });
        }

        let uid = record.uid;
        let app_name = record.display_name();
        actions.toasts.push(ToastCommand::Show {
            record,
            suppress_popup,
            scenario,
            update: modified,
        });
        actions.events.push(OutputEvent::Toast {
            uid,
            app_name,
            phase: if modified {
                ToastPhase::Updated {
                    popup: !suppress_popup,
                }
            } else {
                ToastPhase::Shown {
                    popup: !suppress_popup,
                }
            },
        });
    }

    fn app_name_for_uid(&self, uid: u32) -> String {
        self.shown_names
            .get(&uid)
            .cloned()
            .unwrap_or_else(|| "(app)".to_string())
    }
}

fn pending_uid(p: &Pending) -> Option<u32> {
    match p {
        Pending::NotificationAttrs { record, .. } => Some(record.uid),
        Pending::AppAttrs { deferred, .. } => deferred.as_deref().and_then(pending_uid),
        Pending::Action { uid, .. } => Some(*uid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigFile;
    use clap::Parser;

    fn engine_with(args: &[&str]) -> Engine {
        let mut v = vec!["ancs-bridge"];
        v.extend_from_slice(args);
        let cli = crate::cli::Cli::parse_from(v);
        let settings = Settings::resolve(&cli, &ConfigFile::default());
        Engine::new(settings, SessionState::new())
    }

    /// All eight attributes, so the reassembler judges it complete; only
    /// AppIdentifier and Title are filled.
    fn notif_attrs_body(uid: u32, app_id: &str, title: &str) -> Vec<u8> {
        let mut body = vec![0x00];
        body.extend_from_slice(&uid.to_le_bytes());
        body.push(0x00);
        body.extend_from_slice(&(app_id.len() as u16).to_le_bytes());
        body.extend_from_slice(app_id.as_bytes());
        body.push(0x01);
        body.extend_from_slice(&(title.len() as u16).to_le_bytes());
        body.extend_from_slice(title.as_bytes());
        for id in 2u8..=7 {
            body.push(id);
            body.extend_from_slice(&0u16.to_le_bytes());
        }
        body
    }

    fn app_attrs_body(app_id: &str, display: &str) -> Vec<u8> {
        let mut body = vec![0x01];
        body.extend_from_slice(app_id.as_bytes());
        body.push(0x00);
        body.push(0x00); // DisplayName id
        body.extend_from_slice(&(display.len() as u16).to_le_bytes());
        body.extend_from_slice(display.as_bytes());
        body
    }

    #[test]
    fn remembered_app_name_skips_the_name_exchange() {
        let mut v = vec!["ancs-bridge"];
        v.extend_from_slice(&[]);
        let cli = crate::cli::Cli::parse_from(v);
        let settings = Settings::resolve(&cli, &ConfigFile::default());
        let mut session = SessionState::new();
        session
            .remembered
            .insert("com.apple.x".into(), "Old X".into());
        let mut eng = Engine::new(settings, session);
        eng.on_notification_source(&[0x00, 0x00, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00]);
        let a = eng.on_data_source(&notif_attrs_body(42, "com.apple.x", "Hi"));
        assert!(a.response_complete);
        let shown = a.toasts.iter().find_map(|t| match t {
            ToastCommand::Show { record, .. } => Some(record.app_name.clone()),
            _ => None,
        });
        assert_eq!(shown.as_deref(), Some("Old X"));
        assert!(a.write.is_some());
        assert!(matches!(
            eng.in_flight,
            Some(Pending::AppAttrs { deferred: None, .. })
        ));
        assert_eq!(eng.in_flight_info(), None);
        let r = eng.on_data_source(&app_attrs_body("com.apple.x", "X"));
        assert!(r.toasts.is_empty());
        assert!(r.events.iter().any(|e| matches!(
            e,
            OutputEvent::AppInfo { display_name, .. } if display_name == "X"
        )));
        eng.on_notification_source(&[0x00, 0x00, 0x04, 0x03, 0x2B, 0x00, 0x00, 0x00]);
        let b = eng.on_data_source(&notif_attrs_body(43, "com.apple.x", "Yo"));
        assert!(b.write.is_none());
        assert!(b.toasts.iter().any(|t| matches!(
            t,
            ToastCommand::Show { record, .. } if record.app_name == "X"
        )));
        let mut session = SessionState::new();
        session.remembered.insert("com.b".into(), "B".into());
        let mut eng = engine_with(&[]);
        eng.remembered = session.remembered;
        eng.on_notification_source(&[0x00, 0x00, 0x04, 0x03, 0x01, 0x00, 0x00, 0x00]);
        eng.on_data_source(&notif_attrs_body(1, "com.b", "t"));
        eng.on_command_error("0xA1");
        assert_eq!(eng.app_cache.get("com.b"), Some("B"));
    }

    #[test]
    fn in_flight_info_names_the_exchange() {
        use crate::notify_latency::Exchange;
        let mut eng = engine_with(&[]);
        eng.on_notification_source(&[0x00, 0x00, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00]);
        assert_eq!(eng.in_flight_info(), Some((42, Exchange::Attributes)));
        eng.on_data_source(&notif_attrs_body(42, "com.apple.x", "Hi"));
        assert_eq!(eng.in_flight_info(), Some((42, Exchange::AppName)));
    }

    #[test]
    fn added_event_fetches_then_toasts() {
        let mut eng = engine_with(&[]);
        // Added, social, uid 42
        let src = [0x00, 0x00, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00];
        let a1 = eng.on_notification_source(&src);
        assert!(a1.write.is_some());
        assert!(matches!(
            eng.in_flight,
            Some(Pending::NotificationAttrs { .. })
        ));

        let body = notif_attrs_body(42, "com.apple.x", "Hi");
        let a2 = eng.on_data_source(&body);
        assert!(a2.write.is_some());
        assert!(matches!(eng.in_flight, Some(Pending::AppAttrs { .. })));

        let app = app_attrs_body("com.apple.x", "X");
        let a3 = eng.on_data_source(&app);
        assert!(a3
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::Notification { .. })));
        assert!(a3
            .toasts
            .iter()
            .any(|t| matches!(t, ToastCommand::Show { .. })));
        assert!(eng.in_flight.is_none());
    }

    #[test]
    fn session_state_survives_engine_rebuild() {
        let mut eng = engine_with(&[]);
        eng.app_cache.insert("com.apple.x", "X");
        // 5 popups fill the default window
        for _ in 0..5 {
            assert!(eng.flood.allow_popup());
        }
        assert!(!eng.flood.allow_popup(), "6th popup suppressed in engine 1");

        let carried = eng.into_session_state();
        let mut eng2 = Engine::new(
            Settings::resolve(
                &crate::cli::Cli::parse_from(["ancs-bridge"]),
                &ConfigFile::default(),
            ),
            carried,
        );
        assert!(eng2.app_cache.contains("com.apple.x"));
        assert!(
            !eng2.flood.allow_popup(),
            "flood window must persist across rebuild"
        );
    }

    #[test]
    fn fragmented_response_on_boundaries_does_not_lose_attributes() {
        let mut eng = engine_with(&[]);
        eng.app_cache.insert("com.apple.x", "X"); // avoid app-fetch deferral
        let src = [0x00, 0x00, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00];
        eng.on_notification_source(&src);

        let body = notif_attrs_body(42, "com.apple.x", "Hello");
        // split exactly after the AppIdentifier tuple
        let after_app = 5 + 3 + "com.apple.x".len();
        let a1 = eng.on_data_source(&body[0..after_app]);
        assert!(
            a1.events
                .iter()
                .all(|e| !matches!(e, OutputEvent::Notification { .. })),
            "must not emit on a partial (boundary) fragment"
        );
        let a2 = eng.on_data_source(&body[after_app..]);
        let emitted = a2.events.iter().find_map(|e| match e {
            OutputEvent::Notification { record, .. } => Some(record.clone()),
            _ => None,
        });
        let rec = emitted.expect("notification must emit once complete");
        assert_eq!(rec.title.value, "Hello");
        assert_eq!(rec.app_id, "com.apple.x");
        assert!(eng.in_flight.is_none());
    }

    #[test]
    fn removed_event_removes_toast_without_fetch() {
        let mut eng = engine_with(&[]);
        let src = [0x02, 0x00, 0x04, 0x02, 0x2A, 0x00, 0x00, 0x00]; // Removed uid 42
        let a = eng.on_notification_source(&src);
        assert!(a.write.is_none());
        assert!(a
            .toasts
            .iter()
            .any(|t| matches!(t, ToastCommand::Remove { uid: 42 })));
    }

    #[test]
    fn incoming_call_dismissal_never_sends_negative() {
        let mut eng = engine_with(&["--dismiss-negative"]);
        eng.shown_categories.insert(5, CategoryId::IncomingCall);
        let a = eng.on_toast_dismissed(5, DismissReason::UserCanceled);
        assert!(a.write.is_none());
        assert!(!a
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::ActionSent { .. })));
    }

    #[test]
    fn dismissal_sends_negative_for_normal_category() {
        let mut eng = engine_with(&["--dismiss-negative"]);
        eng.shown_categories.insert(9, CategoryId::Social);
        let a = eng.on_toast_dismissed(9, DismissReason::UserCanceled);
        assert!(a
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::ActionSent { .. })));
    }

    #[test]
    fn timeout_dismissal_does_nothing() {
        let mut eng = engine_with(&["--dismiss-negative"]);
        eng.shown_categories.insert(9, CategoryId::Social);
        let a = eng.on_toast_dismissed(9, DismissReason::TimedOut);
        assert!(!a
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::ActionSent { .. })));
    }

    #[test]
    fn invalid_parameter_drops_notification() {
        let mut eng = engine_with(&[]);
        let src = [0x00, 0x00, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00];
        eng.on_notification_source(&src);
        let a = eng.on_command_error("Control Point write protocol error 0xA2");
        assert!(a.events.iter().any(|e| matches!(
            e,
            OutputEvent::Error { detail, .. } if detail.contains("vanished")
        )));
        assert!(eng.in_flight.is_none());
    }

    #[test]
    fn pre_existing_not_toasted_by_default() {
        let mut eng = engine_with(&[]);
        // Added + PreExisting flag (0x04), uid 1
        let src = [0x00, 0x04, 0x04, 0x01, 0x01, 0x00, 0x00, 0x00];
        eng.on_notification_source(&src);
        // empty bundle id counts as cached: no app fetch
        let body = notif_attrs_body(1, "", "Hi");
        let a = eng.on_data_source(&body);
        assert!(a
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::Notification { .. })));
        assert!(!a
            .toasts
            .iter()
            .any(|t| matches!(t, ToastCommand::Show { .. })));
    }

    /// A call already ringing when ANCS subscribes pops and reaches the call hint as live.
    #[test]
    fn pre_existing_incoming_call_counts_as_live() {
        let mut eng = engine_with(&[]);
        // Added + PreExisting, category IncomingCall, uid 2
        let src = [0x00, 0x04, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00];
        eng.on_notification_source(&src);
        let a = eng.on_data_source(&notif_attrs_body(2, "", "Caller"));
        assert!(a.events.iter().any(|e| matches!(
            e,
            OutputEvent::Notification { record, replay: false } if record.category.is_incoming_call()
        )));
        assert!(a.toasts.iter().any(|t| matches!(t, ToastCommand::Show { .. })));
    }

    #[test]
    fn deny_app_filters_toast_but_logs() {
        let mut eng = engine_with(&["--deny-app", "com.apple.x"]);
        let src = [0x00, 0x00, 0x04, 0x01, 0x07, 0x00, 0x00, 0x00];
        eng.on_notification_source(&src);
        eng.app_cache.insert("com.apple.x", "X");
        let body = notif_attrs_body(7, "com.apple.x", "hello");
        let a = eng.on_data_source(&body);
        assert!(a
            .events
            .iter()
            .any(|e| matches!(e, OutputEvent::Notification { .. })));
        assert!(!a
            .toasts
            .iter()
            .any(|t| matches!(t, ToastCommand::Show { .. })));
    }
}
