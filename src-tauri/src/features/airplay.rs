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
        Spec::new("airplay", "Screen and audio", Kind::Toggle)
            .realtime()
            .variant(
                "airplay",
                "AirPlay",
                "On the phone: Control Center, Screen Mirroring. The phone and this PC must share a network (the Mobile hotspot works). Settings apply at the next Start.",
            )
            .variant(
                "airplay-audio",
                "AirPlay audio",
                "Plays the phone's audio, no video. On the phone: the AirPlay button in Control Center's music controls or in an app. Same network as AirPlay. Output and volume apply at once.",
            )
            .stop_timeout(Duration::from_secs(8))
            .exit_note(api::EXIT_NO_DECODER, "No video decoder under the Hardware acceleration setting (GPU only, and no GPU here decodes H.264). Set it to Auto.")
            .exit_note(api::EXIT_PORT_IN_USE, "TCP port 7000 is in use (another AirPlay receiver?).")
            .exit_note(api::EXIT_ALREADY_RUNNING, "AirPlay is already running.")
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
