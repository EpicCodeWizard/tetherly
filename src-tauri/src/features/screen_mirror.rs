//! Screen mirror, screen audio (the same QuickTime capture with audio only) and csmuxd. One
//! capture per process: the crate's hot-path rings are process-static, and the phone has one
//! capture session.

use std::path::PathBuf;
use std::sync::mpsc::Receiver;

use screen_mirror_windows::api::{self, Options};
use serde::{Deserialize, Serialize};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, SettingField, Spec};

pub struct ScreenMirror;

/// Kept in `%APPDATA%\Tetherly\screen-mirror.json`; read at each Start.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    /// Ask the phone for its audio and play it on the default output. Off: the phone is asked
    /// for video only, so no audio crosses the cable and no audio device is opened.
    pub play_audio: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { play_audio: true }
    }
}

fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("screen-mirror.json")
}

/// Defaults when the file is missing or broken.
pub fn load_settings() -> Settings {
    std::fs::read_to_string(settings_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_settings(s: &Settings) -> Result<(), String> {
    let p = settings_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    // write then rename, so a crash never leaves half a file
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("cannot write {}: {e}", p.display()))
}

fn set_field(s: &mut Settings, id: &str, value: &str) -> Result<(), String> {
    match id {
        "play_audio" => {
            s.play_audio = match value {
                "true" => true,
                "false" => false,
                _ => return Err(format!("play_audio: expected true or false, got {value}")),
            }
        }
        _ => return Err(format!("unknown setting: {id}")),
    }
    Ok(())
}

fn form(s: &Settings) -> Vec<SettingField> {
    vec![SettingField {
        id: "play_audio".into(),
        label: "Play audio".into(),
        kind: "bool".into(),
        value: s.play_audio.to_string(),
        options: vec![],
        note: "The phone's sound on this PC's default output, with the lowest delay the output allows. Applies at the next Start.".into(),
    }]
}

/// The mirror's flags for these settings.
fn run_args(s: &Settings) -> &'static [&'static str] {
    if s.play_audio { &["--audio"] } else { &[] }
}

// Picture and sound come from Apple's own USB screen capture (QuickTime/Valeria), not the data
// link: `featuregate` lets either row start only while the cable transport is up.

fn switch_driver(o: &tetherly_windows::setup::Opts, log: &tetherly_windows::setup::Log) -> Result<(), String> {
    let r = log.step(&screen_mirror_windows::setup::driver::SWITCH, || screen_mirror_windows::setup::driver::switch_to_libusb0(o, log));
    if r.failed() { Err(r.message().into()) } else { Ok(()) }
}

fn restore_driver(o: &tetherly_windows::setup::Opts, log: &tetherly_windows::setup::Log) -> Result<(), String> {
    let r = log.step(&screen_mirror_windows::setup::driver::RESTORE, || screen_mirror_windows::setup::driver::restore_apple_driver(o, log));
    if r.failed() { Err(r.message().into()) } else { Ok(()) }
}

impl Feature for ScreenMirror {
    fn spec(&self) -> Spec {
        Spec::new("screen-mirror", "Screen and audio", Kind::Toggle)
            .realtime()
            .variant(
                "screen-mirror",
                "Screen mirror",
                "Start switches the phone to the mirror's USB driver if needed (one administrator prompt); csmuxd then serves files, clipboard, camera and microphone. Uninstall switches it back to Apple's driver.",
            )
            .variant(
                "screen-audio",
                "Screen audio",
                "Plays what the phone plays, over the cable, with no video. Same driver as screen mirror; one of the two runs at a time. Output and volume apply at once.",
            )
            .requires("csmuxd")
            .exit_note(api::ALREADY_RUNNING_IN_PROCESS, "Screen mirror or screen audio is already running.")
            .with_settings()
            .setup_actions()
    }

    fn before_start(&self, _row: &str) -> Option<&'static str> {
        (!screen_mirror_windows::muxd::phone_on_libusb0()).then_some("setup")
    }

    /// The screen audio row asks the phone for audio only; the mirror follows Play audio.
    fn run(&self, variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        if variant == "screen-audio" {
            return api::run_audio(ctx);
        }
        match Options::from_args(&super::args(run_args(&load_settings()))) {
            Ok(o) => api::run(o, ctx),
            Err(e) => {
                ctx.err(&e);
                1
            }
        }
    }

    fn settings(&self) -> Vec<SettingField> {
        form(&load_settings())
    }

    fn set_setting(&self, id: &str, value: &str) -> Result<Vec<SettingField>, String> {
        let mut s = load_settings();
        set_field(&mut s, id, value)?;
        save_settings(&s)?;
        Ok(form(&s))
    }

    /// `--tool screen-mirror setup|uninstall [opts]` (elevated by the window's Set up / Uninstall);
    /// the step lines go to the host's `--tool-log` (or `--log <file>`).
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            "setup" => Some(tetherly_windows::setup::run_tool("screen-mirror", verb, rest, Some(sink), screen_mirror_windows::setup::install)),
            "uninstall" => Some(tetherly_windows::setup::run_tool("screen-mirror", verb, rest, Some(sink), screen_mirror_windows::setup::uninstall)),
            // the driver switch alone: before a start, and Use Apple's driver
            "driver-install" | "driver-uninstall" => {
                let f = if verb == "driver-install" { switch_driver } else { restore_driver };
                Some(tetherly_windows::setup::run_tool("screen-mirror", verb, rest, Some(sink), f))
            }
            _ => None,
        }
    }
}

pub struct Csmuxd;

impl Feature for Csmuxd {
    fn spec(&self) -> Spec {
        Spec::new("csmuxd", "Screen and audio", Kind::Toggle)
            .realtime()
            .hidden()
            .variant(
                "csmuxd",
                "csmuxd (usbmux on libusb0)",
                "Only for the phone on the libusb0 driver: stands in for Apple's usbmux so files, clipboard, camera, microphone and the status app link still reach the phone. Started by screen mirror.",
            )
            // csmuxd returns 0 at once when another csmuxd holds its mutex
            .exit_note(0, "Already running elsewhere (another csmuxd).")
            .exit_note(1, "libusb0.dll is missing: run Set up on the screen mirror row.")
            .exit_note(2, "127.0.0.1:27015 is taken (Apple's service serves the phone, so csmuxd is not needed).")
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        api::muxd::run(api::muxd::Options::default(), ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_audio_defaults_on_and_maps_to_flags() {
        let s = Settings::default();
        assert!(s.play_audio);
        let o = Options::from_args(&super::super::args(run_args(&s))).unwrap();
        assert!(o.audio && !o.video_only);
        let off = Settings { play_audio: false };
        let o = Options::from_args(&super::super::args(run_args(&off))).unwrap();
        assert!(!o.audio && o.video_only, "off asks the phone for video only");
    }

    #[test]
    fn settings_parse_and_form() {
        let mut s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.play_audio, "a file without the key keeps audio on");
        set_field(&mut s, "play_audio", "false").unwrap();
        assert!(!s.play_audio);
        assert!(set_field(&mut s, "play_audio", "maybe").is_err());
        assert!(set_field(&mut s, "volume", "1").is_err());
        let f = form(&s);
        assert_eq!((f[0].id.as_str(), f[0].kind.as_str(), f[0].value.as_str()), ("play_audio", "bool", "false"));
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }
}
