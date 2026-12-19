//! AirPlay receiver: screen mirroring, or audio only (the phone's audio output picker). Starts
//! only from the window (or the user's sign-in list).

use std::sync::mpsc::Receiver;
use std::time::Duration;

use airplay_windows::api::{self, Options};
use airplay_windows::settings;
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, SettingField, Spec};

pub struct Airplay;

fn form(s: &settings::Settings) -> Vec<SettingField> {
    settings::fields(s)
        .into_iter()
        .map(|f| SettingField {
            id: f.id.into(),
            label: f.label.into(),
            kind: f.kind.into(),
            value: f.value,
            options: f.options,
            note: f.note.into(),
        })
        .collect()
}

impl Feature for Airplay {
    fn spec(&self) -> Spec {
        Spec::new("airplay", i18n::t("settings.featureGroup.screenAudio"), Kind::Toggle)
            .realtime()
            .variant(
                "airplay",
                i18n::t("settings.feature.airplay.label"),
                i18n::t("settings.feature.airplay.note"),
            )
            .variant(
                "airplay-audio",
                i18n::t("settings.feature.airplay.audioLabel"),
                i18n::t("settings.feature.airplay.audioNote"),
            )
            .stop_timeout(Duration::from_secs(8))
            .exit_note(api::EXIT_NO_DECODER, i18n::t("settings.feature.airplay.exitNoDecoder"))
            .exit_note(api::EXIT_PORT_IN_USE, i18n::t("settings.feature.airplay.exitPortInUse"))
            .exit_note(api::EXIT_ALREADY_RUNNING, i18n::t("settings.feature.airplay.exitAlreadyRunning"))
            .with_settings()
            .setup_actions()
    }

    fn run(&self, variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        if variant == "airplay-audio" {
            return api::run_audio(Options::default(), ctx);
        }
        api::run(Options::default(), ctx)
    }

    fn settings(&self) -> Vec<SettingField> {
        form(&settings::load())
    }

    fn set_setting(&self, id: &str, value: &str) -> Result<Vec<SettingField>, String> {
        let mut s = settings::load();
        settings::set(&mut s, id, value)?;
        let s = s.normalized();
        settings::save(&s)?;
        Ok(form(&s))
    }

    /// `--tool airplay setup|uninstall [opts]` (elevated by the window's Set up / Uninstall):
    /// the firewall rules.
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            "setup" => Some(tetherly_windows::setup::run_tool("airplay", verb, rest, Some(sink), airplay_windows::setup::install)),
            "uninstall" => Some(tetherly_windows::setup::run_tool("airplay", verb, rest, Some(sink), airplay_windows::setup::uninstall)),
            _ => None,
        }
    }
}
