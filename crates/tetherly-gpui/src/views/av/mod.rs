//! The camera and microphone settings windows and the Screen card's mirror window hookup: owner `av`.
//!
//! - [`root`]: the window (title bar, the preview and settings split).
//! - [`preview`]: the camera picture or the microphone waveform and meter, and the status line;
//!   sources in [`capture`] (Media Foundation, WASAPI), each on its own thread.
//! - [`settings`]: the phone's settings, this PC's, developer mode, Reset; [`pc`] is this PC's side.
//! - [`model`]: the data and the rules, unit tested; [`list`]: the grouped list's pieces.
//! - [`mirror`]: opens core's native mirror window.
//!
//! Test seams (unset, they do nothing): `TETHERLY_GPUI_OPEN=camera-settings,mic-settings,mirror`
//! opens those windows a few seconds after start, for runs without the main window's cards;
//! `TETHERLY_GPUI_AV_FAKE_PHONE=1` answers the phone's settings with made-up data (the mock phone
//! has no settings service).

mod capture;
mod list;
pub mod mirror;
mod model;
mod pc;
mod prefs;
mod preview;
mod root;
mod settings;


use gpui_kit::SharedString;
use serde_json::{Value, json};
use tetherly_core::uiwin::{CAMERA_SETTINGS, MIC_SETTINGS};

use crate::i18n::t;
use crate::windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvKind {
    Camera,
    Mic,
}

impl AvKind {
    /// The feature and row id, and the `feature` argument of core's commands.
    pub fn feature(self) -> &'static str {
        match self {
            AvKind::Camera => "camera",
            AvKind::Mic => "microphone",
        }
    }

    pub fn title(self) -> SharedString {
        match self {
            AvKind::Camera => t("camera.title"),
            AvKind::Mic => t("mic.title"),
        }
    }
}

pub fn register() {
    windows::register(CAMERA_SETTINGS, |window, cx| root::AvWindow::build(AvKind::Camera, window, cx));
    windows::register(MIC_SETTINGS, |window, cx| root::AvWindow::build(AvKind::Mic, window, cx));
    open_from_env();
}

/// `TETHERLY_GPUI_OPEN`: opens the listed windows once the host runs.
fn open_from_env() {
    let Ok(list) = std::env::var("TETHERLY_GPUI_OPEN") else { return };
    let labels: Vec<String> = list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if labels.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("av-open-from-env".into()).spawn(move || {
        while crate::core::host().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
        for l in labels {
            if let Err(e) = tetherly_core::uiwin::open(crate::core::app(), &l) {
                eprintln!("open {l}: {e}");
            }
        }
    });
}

// ---- made-up phone settings for screenshots (TETHERLY_GPUI_AV_FAKE_PHONE) ----

fn fake_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("TETHERLY_GPUI_AV_FAKE_PHONE").is_ok_and(|v| v == "1"))
}

/// A made-up answer instead of the phone's when the seam is on. Choices stick for the run.
pub(crate) fn fake_phone(feature: &str, req: &Value) -> Option<Value> {
    if !fake_on() {
        return None;
    }
    use std::sync::Mutex;
    static STATE: Mutex<Option<Value>> = Mutex::new(None);
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let key = if feature == "camera" { "camera" } else { "microphone" };
    let st = g.get_or_insert_with(|| json!({"camera": fake_camera(), "microphone": fake_mic()}));
    let s = &mut st[key];
    match req["op"].as_str() {
        Some("row") => {
            if let Some(r) = s["rows"].as_array_mut().and_then(|rows| rows.iter_mut().find(|r| r["key"] == req["key"])) {
                r["current"] = req["option"].clone();
            }
        }
        Some("set") => {
            let id = req["id"].as_str().unwrap_or("").to_string();
            s["values"][&id] = req["value"].clone();
            if let Some(r) = s["rows"].as_array_mut().and_then(|rows| rows.iter_mut().find(|r| r["slider"]["id"] == json!(id))) {
                r["slider"]["value"] = req["value"].clone();
            }
            if let Some(x) = s["settings"].as_array_mut().and_then(|l| l.iter_mut().find(|x| x["id"] == json!(id))) {
                x["explicit"] = json!(!req["value"].is_null());
                x["value"] = req["value"].clone();
            }
        }
        Some("torch") => {
            if let Some(r) = s["rows"].as_array_mut().and_then(|rows| rows.iter_mut().find(|r| r["key"] == "torch")) {
                r["torch"]["level"] = req["level"].clone();
            }
        }
        Some("capture") => {
            s["capture"]["current"] = json!({"device": req["device"], "width": req["width"], "height": req["height"], "fps": req["fps"]});
        }
        _ => {}
    }
    let mut a = s.clone();
    a["ok"] = json!(true);
    a["running"] = json!(true);
    if req["dev"] != json!(true)
        && let Some(m) = a.as_object_mut()
    {
        m.remove("settings");
    }
    Some(a)
}

fn fake_camera() -> Value {
    json!({
        "rows": [
            {"key": "mirror", "section": "Video", "title": "Mirror", "toggle": true, "current": 0, "options": [{"title": "Off"}, {"title": "On"}], "failed": []},
            {"key": "bitrate", "section": "Video", "title": "Bitrate", "toggle": false, "current": 1, "options": [{"title": "20 Mbit/s"}, {"title": "50 Mbit/s"}, {"title": "100 Mbit/s", "risk": {"title": "Use 100 Mbit/s?", "message": "Made-up warning."}}], "failed": []},
            {"key": "focus", "section": "Camera", "title": "Focus", "toggle": false, "current": 0, "options": [{"title": "Continuous"}, {"title": "Locked"}], "failed": []},
            {"key": "zoom", "section": "Camera", "title": "Zoom", "toggle": false, "current": 0, "options": [], "failed": [], "slider": {"id": "dev.zoom", "min": 1, "max": 5, "step": 0.1, "neutral": 1, "value": null}},
            {"key": "torch", "section": "Camera", "title": "Flashlight", "toggle": false, "current": 0, "options": [], "failed": [], "torch": {"has": true, "available": true, "active": false, "chosen": true, "level": 0}}
        ],
        "capture": {
            "current": {"device": "back-wide", "width": 1920, "height": 1080, "fps": 30},
            "devices": [
                {"id": "back-wide", "name": "Back Camera", "type": "WideAngleCamera", "position": "back", "formats": [
                    {"width": 1280, "height": 720, "rates": [{"fps": 30, "label": "30"}, {"fps": 60, "label": "60"}]},
                    {"width": 1920, "height": 1080, "rates": [{"fps": 30, "label": "30"}, {"fps": 60, "label": "60"}, {"fps": 120, "label": "120"}]}
                ]},
                {"id": "front", "name": "Front Camera", "type": "TrueDepthCamera", "position": "front", "formats": [
                    {"width": 1920, "height": 1080, "rates": [{"fps": 30, "label": "30"}]}
                ]}
            ]
        },
        "values": {},
        "settings": [
            {"id": "enc.keyframeInterval", "group": "Encoder", "title": "Keyframe interval", "info": "Seconds between keyframes.", "scope": "camera", "kind": "double", "min": 0.5, "max": 10, "unit": "s", "value": null, "shipped": 2},
            {"id": "enc.hevc", "group": "Encoder", "title": "HEVC", "info": "", "scope": "camera", "kind": "bool", "value": null, "shipped": false, "risky": true},
            {"id": "dev.stabilization", "group": "Device", "title": "Stabilization", "info": "", "scope": "camera", "kind": "choice", "choices": ["Off", "Standard", "Cinematic"], "value": 1, "shipped": 0, "explicit": true}
        ]
    })
}

fn fake_mic() -> Value {
    json!({
        "rows": [
            {"key": "gain", "section": "Microphone", "title": "Input gain", "toggle": false, "current": 0, "options": [], "failed": [], "slider": {"id": "sess.inputGain", "min": 0, "max": 1, "step": 0.01, "neutral": 0.5, "value": null}},
            {"key": "sampleRate", "section": "Microphone", "title": "Sample rate", "toggle": false, "current": 1, "options": [{"title": "44.1 kHz"}, {"title": "48 kHz"}], "failed": []},
            {"key": "voice", "section": "Microphone", "title": "Voice processing", "toggle": true, "current": 1, "options": [{"title": "Off"}, {"title": "On"}], "failed": []},
            {"key": "buffer", "section": "Audio", "title": "Buffer", "toggle": false, "current": 0, "options": [{"title": "5 ms"}, {"title": "10 ms"}], "failed": []}
        ],
        "inputs": {"ports": [
            {"id": "builtin", "name": "iPhone Microphone", "type": "Built-in microphone", "channels": 2, "current": true, "dataSources": [
                {"id": 1, "name": "Bottom", "location": "Lower", "orientation": "Bottom", "patterns": ["omnidirectional"], "selected": true},
                {"id": 2, "name": "Front", "location": "Upper", "orientation": "Front", "patterns": ["omnidirectional", "cardioid"]}
            ]}
        ], "granted": {"sampleRate": 48000, "channels": 1}},
        "values": {"in.port": null, "fmt.channels": null},
        "settings": [
            {"id": "sess.mode", "group": "Session", "title": "Mode", "info": "", "scope": "microphone", "kind": "choice", "choices": ["Default", "Measurement"], "value": null, "shipped": 0}
        ]
    })
}
