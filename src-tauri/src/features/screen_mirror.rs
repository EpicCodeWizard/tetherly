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
    /// for video only, so its sound stays on the phone. The mirror window decides while open.
    pub play_audio: bool,
    /// Set once the old default (on) was reset; a file without it predates that.
    #[serde(default)]
    pub audio_off_default: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { play_audio: false, audio_off_default: true }
    }
}

fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("screen-mirror.json")
}

/// Defaults when the file is missing or broken.
pub fn load_settings() -> Settings {
    let s: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    migrate(s)
}

/// Audio used to default on, which took the phone's sound.
fn migrate(mut s: Settings) -> Settings {
    if !s.audio_off_default {
        s.play_audio = false;
        s.audio_off_default = true;
    }
    s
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
        label: i18n::t("settings.feature.screenMirror.playAudioLabel").into(),
        kind: "bool".into(),
        value: s.play_audio.to_string(),
        options: vec![],
        note: i18n::t("settings.feature.screenMirror.playAudioNote").into(),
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

/// A session's end: Apple's driver back on the phone, the libusb0 package kept staged for the next
/// session (Uninstall removes it).
fn restore_driver(o: &tetherly_windows::setup::Opts, log: &tetherly_windows::setup::Log) -> Result<(), String> {
    let r = log.step(&screen_mirror_windows::setup::driver::RESTORE, || screen_mirror_windows::setup::driver::release_to_apple(o, log));
    if r.failed() { Err(r.message().into()) } else { Ok(()) }
}

fn start_apple_service(_o: &tetherly_windows::setup::Opts, log: &tetherly_windows::setup::Log) -> Result<(), String> {
    screen_mirror_windows::setup::apple::start_service(log)
}

impl Feature for ScreenMirror {
    fn spec(&self) -> Spec {
        Spec::new("screen-mirror", i18n::t("settings.featureGroup.screenAudio"), Kind::Toggle)
            .realtime()
            .variant(
                "screen-mirror",
                i18n::t("settings.feature.screenMirror.label"),
                i18n::t("settings.feature.screenMirror.note"),
            )
            .variant(
                "screen-audio",
                i18n::t("settings.feature.screenMirror.audioLabel"),
                i18n::t("settings.feature.screenMirror.audioNote"),
            )
            .requires("csmuxd")
            .exit_note(api::ALREADY_RUNNING_IN_PROCESS, i18n::t("settings.feature.screenMirror.exitAlreadyRunning"))
            .with_settings()
            .setup_actions()
    }

    fn before_start(&self, _row: &str) -> Option<&'static str> {
        // a switch the cable watcher already started: wait for it rather than prompt again
        crate::wired::wait_idle(std::time::Duration::from_secs(120));
        // on Apple's driver (the default) the phone is on libusb0 for this session only: Stop,
        // exit or the next start after a crash gives it back
        crate::wired::mirror_begin();
        let switch = !screen_mirror_windows::muxd::phone_on_libusb0();
        // and the other order: this switch re-plugs the phone, which the cable watcher must not
        // answer with a second switch of its own
        if switch {
            crate::wired::mirror_switch_started();
        }
        switch.then_some("setup")
    }

    fn start_failed(&self, _row: &str) {
        crate::wired::mirror_start_failed();
    }

    /// The screen audio row asks the phone for audio only; the mirror follows Play audio.
    fn run(&self, variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        if variant == "screen-audio" {
            return api::run_audio(ctx);
        }
        // In the mirror window the phone is always asked for audio: the QuickTime protocol
        // negotiates it once (HPA1 against the CWPA clock at the start), so the window's Audio
        // button plays or drops it live (`api::set_play_audio`) and never restarts the session.
        // Without the window, Play audio off still asks for video only (the sound stays on the
        // phone).
        let mut s = load_settings();
        if crate::mirrorwin::audio().is_some() {
            s.play_audio = true;
        }
        match Options::from_args(&super::args(run_args(&s))) {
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
            // the driver switch alone: before a start, and back to Apple's driver after it
            "driver-install" | "driver-uninstall" => {
                let f = if verb == "driver-install" { switch_driver } else { restore_driver };
                Some(tetherly_windows::setup::run_tool("screen-mirror", verb, rest, Some(sink), f))
            }
            // Apple Mobile Device Service installed (iTunes) but stopped
            crate::elevhelper::proto::APPLE_SERVICE_START => {
                Some(tetherly_windows::setup::run_tool("screen-mirror", verb, rest, Some(sink), start_apple_service))
            }
            _ => None,
        }
    }
}

pub struct Csmuxd;

impl Feature for Csmuxd {
    fn spec(&self) -> Spec {
        Spec::new("csmuxd", i18n::t("settings.featureGroup.screenAudio"), Kind::Toggle)
            .realtime()
            .hidden()
            .variant(
                "csmuxd",
                i18n::t("settings.feature.csmuxd.label"),
                i18n::t("settings.feature.csmuxd.note"),
            )
            // csmuxd returns 0 at once when another csmuxd holds its mutex
            .exit_note(0, i18n::t("settings.feature.csmuxd.exitAlreadyRunning"))
            .exit_note(1, i18n::t("settings.feature.csmuxd.exitNoLibusb"))
            .exit_note(2, i18n::t("settings.feature.csmuxd.exitPortTaken"))
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        api::muxd::run(api::muxd::Options::default(), ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_audio_defaults_off_and_maps_to_flags() {
        let s = Settings::default();
        assert!(!s.play_audio);
        let o = Options::from_args(&super::super::args(run_args(&s))).unwrap();
        assert!(!o.audio && o.video_only, "off asks the phone for video only");
        let on = Settings { play_audio: true, ..s };
        let o = Options::from_args(&super::super::args(run_args(&on))).unwrap();
        assert!(o.audio && !o.video_only);
    }

    #[test]
    fn settings_parse_and_form() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(!s.play_audio);
        // an old file with the old default on is reset once, a later choice is kept
        let mut s = migrate(serde_json::from_str(r#"{"play_audio": true}"#).unwrap());
        assert!(!s.play_audio && s.audio_off_default);
        set_field(&mut s, "play_audio", "true").unwrap();
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(migrate(back.clone()).play_audio);
        assert_eq!(back, s);
        set_field(&mut s, "play_audio", "false").unwrap();
        assert!(!s.play_audio);
        assert!(set_field(&mut s, "play_audio", "maybe").is_err());
        assert!(set_field(&mut s, "volume", "1").is_err());
        let f = form(&s);
        assert_eq!((f[0].id.as_str(), f[0].kind.as_str(), f[0].value.as_str()), ("play_audio", "bool", "false"));
    }
}
