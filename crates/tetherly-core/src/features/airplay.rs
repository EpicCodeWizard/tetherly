//! AirPlay receiver: screen mirroring, or audio only (the phone's audio output picker). Starts
//! only from the window (or the user's sign-in list).

use std::sync::mpsc::Receiver;
use std::time::Duration;

use airplay_windows::api::{self, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct Airplay;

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
            .setup_actions()
    }

    fn run(&self, variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        if variant == "airplay-audio" {
            return api::run_audio(Options::default(), ctx);
        }
        api::run(Options::default(), ctx)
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
