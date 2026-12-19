//! Settings of the Continuity camera and microphone windows.
//!
//! Two kinds: this PC's side (`%APPDATA%\Tetherly\camera.json` and `microphone.json`, read when
//! the row starts; a change restarts a running row) and the phone's side (the iPhone app's own
//! settings, read and changed through the data link services `camera-settings` and
//! `microphone-settings`, one JSON line each way; `SettingsLink.swift` in `CameraFeature/Capture`
//! and `MicrophoneFeature/Audio`).
//!
//! Commands: `av_settings_get {feature: "camera" | "microphone"}` -> `{settings, live, hw}`
//! (`hw`: whether the hardware device is set up, for the preview to explain a missing one),
//! `av_settings_set {feature, key, value}` -> `{settings, live}` (a running row restarts),
//! `av_phone_settings {feature, request}` -> the phone's JSON answer, `av_hw_retry {feature}`
//! starts the row again (the microphone window's "Try again" when the USB microphone failed).
//! Camera requests pass `camera_guard` first: low-latency rate control is never sent, and above
//! 60 fps or 50 Mbit/s asks first.
//!
//! Beyond the settings rows, the windows ask the phone with `catalog: true` for what it can
//! capture with. Camera: the answer carries `capture {current, devices}` and `{op: "capture",
//! device, width, height, fps, confirmed?}` switches camera and format. Microphone: the answer
//! carries `inputs {ports, granted}` and `values` (the input and format settings); the choices
//! go through `{op: "set"}` on `in.port`, `in.dataSource`, `in.polarPattern`, `fmt.channels`,
//! `fmt.sampleFormat` and `sess.sampleRate`.

use std::path::PathBuf;
use std::time::Duration;

use datalink::{Link, OpenError, Priority};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tauri::State;

use crate::host::Host;

/// Camera settings on this PC. Defaults match the camera's own (60 fps and 50 Mbit/s are the
/// phone's, untouched here).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct CameraSettings {
    /// "phone" (the phone's own choice, nothing sent), "standard", "low-latency", "low-latency-hevc".
    pub profile: String,
    /// "both", "sw" (DirectShow) or "hw" (Media Foundation).
    pub cams: String,
    pub on_demand: bool,
    pub linger_s: f64,
    // developer
    pub mf_gpu: bool,
    pub catch_up: bool,
    pub reader_spin_us: u32,
    /// "kernel", "memset", "off".
    pub keepalive: String,
    /// "hybrid", "spin", "block".
    pub gpu_wait: String,
    /// "own", "cuvid".
    pub h264_parser: String,
    /// "auto", "aud", "length", "next-frame".
    pub boundary: String,
    /// "linear", "2d".
    pub copy: String,
    pub ds_buffers: u32,
    pub shared_slot: bool,
    pub latency_events: bool,
    pub verbose: bool,
}

impl Default for CameraSettings {
    fn default() -> Self {
        CameraSettings {
            profile: "phone".into(),
            cams: "both".into(),
            on_demand: true,
            linger_s: 8.0,
            mf_gpu: false,
            catch_up: true,
            reader_spin_us: 3000,
            keepalive: "kernel".into(),
            gpu_wait: "hybrid".into(),
            h264_parser: "own".into(),
            boundary: "auto".into(),
            copy: "linear".into(),
            ds_buffers: 1,
            shared_slot: true,
            latency_events: true,
            verbose: false,
        }
    }
}

fn pick(v: &str, allowed: &[&str]) -> String {
    if allowed.contains(&v) { v.to_string() } else { allowed[0].to_string() }
}

impl CameraSettings {
    fn normalized(mut self) -> Self {
        self.profile = pick(&self.profile, &["phone", "standard", "low-latency", "low-latency-hevc"]);
        self.cams = pick(&self.cams, &["both", "sw", "hw"]);
        self.linger_s = self.linger_s.clamp(0.0, 600.0);
        self.reader_spin_us = self.reader_spin_us.min(20_000);
        self.keepalive = pick(&self.keepalive, &["kernel", "memset", "off"]);
        self.gpu_wait = pick(&self.gpu_wait, &["hybrid", "spin", "block"]);
        self.h264_parser = pick(&self.h264_parser, &["own", "cuvid"]);
        self.boundary = pick(&self.boundary, &["auto", "aud", "length", "next-frame"]);
        self.copy = pick(&self.copy, &["linear", "2d"]);
        self.ds_buffers = self.ds_buffers.clamp(1, 4);
        self
    }

    pub fn apply(&self, o: &mut camera_windows::api::Options) {
        use camera_windows::api::{BoundaryMode, Cams, CopyMode, GpuWait, Keepalive, PhoneProfile};
        o.phone_profile = match self.profile.as_str() {
            "standard" => PhoneProfile::Standard,
            "low-latency" => PhoneProfile::LowLatency,
            "low-latency-hevc" => PhoneProfile::LowLatencyHevc,
            _ => PhoneProfile::None,
        };
        // the caller may already have dropped Media Foundation (no virtual camera API here)
        let no_mf = o.no_mf;
        o.set_cams(match self.cams.as_str() {
            "sw" => Cams::Ds,
            "hw" => Cams::Mf,
            _ => Cams::Both,
        });
        o.no_mf |= no_mf;
        o.on_demand = self.on_demand;
        o.linger_s = self.linger_s;
        o.mf_gpu = self.mf_gpu;
        o.catch_up = self.catch_up;
        o.reader_spin_us = self.reader_spin_us;
        o.keepalive = match self.keepalive.as_str() {
            "memset" => Keepalive::Memset,
            "off" => Keepalive::Off,
            _ => Keepalive::Kernel,
        };
        o.gpu_wait = match self.gpu_wait.as_str() {
            "spin" => GpuWait::Spin,
            "block" => GpuWait::Block,
            _ => GpuWait::Hybrid,
        };
        o.own_h264_parser = self.h264_parser != "cuvid";
        o.boundary = match self.boundary.as_str() {
            "aud" => BoundaryMode::Aud,
            "length" => BoundaryMode::Length,
            "next-frame" => BoundaryMode::NextFrame,
            _ => BoundaryMode::Auto,
        };
        o.copy_mode = if self.copy == "2d" { CopyMode::TwoPlane2D } else { CopyMode::Linear };
        o.ds_buffers = self.ds_buffers;
        o.shared_slot = self.shared_slot;
        o.latency_events = self.latency_events;
        o.verbose = self.verbose;
    }
}

/// Microphone settings on this PC.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct MicSettings {
    /// "both", "sw" (DirectShow) or "hw" (USB microphone, or the driver or a cable).
    pub mics: String,
    pub on_demand: bool,
    pub linger_s: f64,
    // developer
    /// "auto", "usb", "cable".
    pub hw_backend: String,
    pub jitter_ms: f64,
    pub jitter_fixed: bool,
    pub hw_catchup_ms: f64,
    pub ds_catchup_ms: f64,
    pub ds_min_ms: f64,
    /// Bluetooth only (Opus).
    pub opus_bitrate: u32,
    /// 2.5 or 5.
    pub opus_frame_ms: f64,
    pub hw_exclusive: bool,
    pub verbose: bool,
}

impl Default for MicSettings {
    fn default() -> Self {
        MicSettings {
            mics: "both".into(),
            on_demand: true,
            linger_s: 8.0,
            hw_backend: "auto".into(),
            jitter_ms: 2.0,
            jitter_fixed: false,
            hw_catchup_ms: 60.0,
            ds_catchup_ms: 100.0,
            ds_min_ms: 0.0,
            opus_bitrate: 48_000,
            opus_frame_ms: 5.0,
            hw_exclusive: false,
            verbose: false,
        }
    }
}

impl MicSettings {
    fn normalized(mut self) -> Self {
        self.mics = pick(&self.mics, &["both", "sw", "hw"]);
        self.linger_s = self.linger_s.clamp(0.0, 600.0);
        self.hw_backend = pick(&self.hw_backend, &["auto", "usb", "cable"]);
        self.jitter_ms = self.jitter_ms.clamp(0.0, 200.0);
        self.hw_catchup_ms = self.hw_catchup_ms.clamp(5.0, 1000.0);
        self.ds_catchup_ms = self.ds_catchup_ms.clamp(5.0, 1000.0);
        self.ds_min_ms = self.ds_min_ms.clamp(0.0, 100.0);
        self.opus_bitrate = self.opus_bitrate.clamp(6_000, 128_000);
        self.opus_frame_ms = if self.opus_frame_ms < 3.75 { 2.5 } else { 5.0 };
        self
    }

    pub fn apply(&self, o: &mut microphone_windows::api::Options) {
        use microphone_windows::api::{HwBackend, Mics};
        o.mics = match self.mics.as_str() {
            "sw" => Mics::Sw,
            "hw" => Mics::Hw,
            _ => Mics::Both,
        };
        o.on_demand = self.on_demand;
        o.linger_s = self.linger_s;
        o.hw_backend = match self.hw_backend.as_str() {
            "usb" => HwBackend::Usb,
            "cable" => HwBackend::Cable,
            _ => HwBackend::Auto,
        };
        o.jitter_ms = self.jitter_ms;
        o.jitter_fixed = self.jitter_fixed;
        o.hw_catchup_ms = self.hw_catchup_ms;
        o.ds_catchup_ms = self.ds_catchup_ms;
        o.ds_min_ms = self.ds_min_ms;
        o.opus_bitrate = self.opus_bitrate;
        o.opus_frame_48k = if self.opus_frame_ms < 3.75 { 120 } else { 240 };
        o.hw_exclusive = self.hw_exclusive;
        o.verbose = self.verbose;
    }
}

fn path(file: &str) -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join(file)
}

fn load_file<T: DeserializeOwned + Default>(file: &str) -> T {
    std::fs::read_to_string(path(file)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_file<T: Serialize>(file: &str, v: &T) -> Result<(), String> {
    let p = path(file);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(v).map_err(|e| e.to_string())?)
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("cannot write {}: {e}", p.display()))
}

pub fn camera() -> CameraSettings {
    load_file::<CameraSettings>("camera.json").normalized()
}

pub fn microphone() -> MicSettings {
    load_file::<MicSettings>("microphone.json").normalized()
}

/// Sets one field by its JSON name; the value must have the field's type.
fn set_key<T: Serialize + DeserializeOwned>(s: &T, key: &str, value: Value) -> Result<T, String> {
    let mut m = serde_json::to_value(s).map_err(|e| e.to_string())?;
    let obj = m.as_object_mut().ok_or("not an object")?;
    if !obj.contains_key(key) {
        return Err(format!("unknown setting {key}"));
    }
    obj.insert(key.to_string(), value);
    serde_json::from_value(m).map_err(|e| format!("{key}: {e}"))
}

#[derive(Serialize)]
pub struct AvSettings {
    pub settings: Value,
    /// The row runs now (a change restarts it).
    pub live: bool,
    /// Only from `av_settings_get`: the checks start processes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hw: Option<HwDevice>,
}

/// The hardware device's setup: the Media Foundation camera, or the USB microphone (usbip-win2
/// and its attach task). The startup setup batch installs what is missing, in its one prompt.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct HwDevice {
    pub installed: bool,
    /// This PC cannot have it (too old a Windows).
    pub unsupported: bool,
    /// What is missing, for the log and developer mode.
    pub detail: String,
    /// Microphone only, from the running receiver: "off", "attaching", "attached" or "failed".
    pub state: &'static str,
    /// With "failed": why.
    pub error: String,
    /// Seconds in `state`.
    pub since_s: f64,
}

/// The running receiver's hardware microphone, as `HwDevice` fields.
fn mic_state() -> (&'static str, String, f64) {
    use microphone_windows::api::{HwState, hw_state};
    let (s, held) = hw_state();
    let since = held.as_secs_f64();
    match s {
        HwState::Off => ("off", String::new(), since),
        HwState::Attaching => ("attaching", String::new(), since),
        HwState::Attached => ("attached", String::new(), since),
        HwState::Failed(e) => ("failed", e, since),
    }
}

fn hw_device(feature: &str) -> HwDevice {
    let from = |r: tetherly_windows::setup::SetupReport, ids: &[&str]| {
        let missing: Vec<String> = ids
            .iter()
            .filter_map(|i| r.get(i))
            .filter(|i| !i.ok)
            .map(|i| format!("{}: {}", i.title, i.detail))
            .collect();
        HwDevice {
            installed: missing.is_empty(),
            unsupported: false,
            detail: missing.join("; "),
            state: "off",
            error: String::new(),
            since_s: 0.0,
        }
    };
    let unsupported = |detail: &str| HwDevice {
        installed: false,
        unsupported: true,
        detail: detail.into(),
        state: "off",
        error: String::new(),
        since_s: 0.0,
    };
    if feature == "camera" {
        let r = camera_windows::setup::check();
        if !r.is_ok("pre:windows") {
            return unsupported(i18n::t("settings.backend.cameraNeedsWin11"));
        }
        from(r, &["pre:mf-registered"])
    } else {
        use microphone_windows::setup as s;
        if !s::usbip_supported() {
            return unsupported(i18n::t("settings.backend.micNeedsWin1903"));
        }
        let mut d = from(s::check(), &["usbip_win2", "attach_task", "installed_exe"]);
        (d.state, d.error, d.since_s) = mic_state();
        d
    }
}

/// "Try again" on the hardware device: starts the row again, so the receiver serves the USB
/// microphone and runs the attach task anew (the task runs elevated; no prompt).
#[tauri::command]
pub async fn av_hw_retry(host: State<'_, Host>, feature: String) -> Result<(), String> {
    let r = row(&feature)?;
    let host = host.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if host.row_live(r) {
            let _ = host.stop(r);
        }
        crate::uiwin::apply(&host);
    })
    .await
    .map_err(|e| e.to_string())
}

fn row(feature: &str) -> Result<&'static str, String> {
    match feature {
        "camera" => Ok("camera"),
        "microphone" => Ok("microphone"),
        _ => Err(format!("unknown feature {feature}")),
    }
}

fn current(feature: &str) -> Result<Value, String> {
    match row(feature)? {
        "camera" => serde_json::to_value(camera()),
        _ => serde_json::to_value(microphone()),
    }
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn av_settings_get(host: State<'_, Host>, feature: String) -> Result<AvSettings, String> {
    let r = row(&feature)?;
    let f = feature.clone();
    let hw = tauri::async_runtime::spawn_blocking(move || std::panic::catch_unwind(|| hw_device(&f)).ok())
        .await
        .ok()
        .flatten();
    Ok(AvSettings { settings: current(&feature)?, live: host.row_live(r), hw })
}

#[tauri::command]
pub async fn av_settings_set(
    host: State<'_, Host>,
    feature: String,
    key: String,
    value: Value,
) -> Result<AvSettings, String> {
    let r = row(&feature)?;
    let changed = match r {
        "camera" => {
            let old = camera();
            let new = set_key(&old, &key, value)?.normalized();
            save_file("camera.json", &new)?;
            old != new
        }
        _ => {
            let old = microphone();
            let new = set_key(&old, &key, value)?.normalized();
            save_file("microphone.json", &new)?;
            old != new
        }
    };
    let live = host.row_live(r);
    if changed && live {
        // the options are read at start; the card logic starts it again if it is on and allowed
        let host = host.inner().clone();
        let _ = std::thread::Builder::new().name(format!("{r}-restart")).spawn(move || {
            let _ = host.stop(r);
            crate::uiwin::apply(&host);
        });
    }
    Ok(AvSettings { settings: current(&feature)?, live, hw: None })
}

fn phone_service(feature: &str) -> Result<&'static str, String> {
    match feature {
        "camera" => Ok("camera-settings"),
        "microphone" => Ok("microphone-settings"),
        _ => Err(format!("unknown feature {feature}")),
    }
}

fn open_text(e: &OpenError) -> String {
    match e {
        OpenError::NoTransport => i18n::t("settings.backend.phoneNotConnected").into(),
        OpenError::UnknownService(_) => i18n::t("settings.backend.updateApp").into(),
        e => i18n::tf("settings.backend.cannotReach", &[("error", e)]),
    }
}

/// One request line, one answer line, on a fresh interactive channel.
async fn exchange(service: &'static str, req: Value) -> Result<Value, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let link = Link::global();
    let task = link.runtime().spawn(async move {
        let ch = link.open_async(service, Priority::Interactive).await.map_err(|e| open_text(&e))?;
        let (mut rd, mut wr) = tokio::io::split(ch);
        let mut line = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
        line.push(b'\n');
        wr.write_all(&line).await.map_err(|e| e.to_string())?;
        wr.flush().await.map_err(|e| e.to_string())?;
        let read = async {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 64 << 10];
            loop {
                let n = rd.read(&mut chunk).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.contains(&b'\n') || buf.len() > (16 << 20) {
                    break;
                }
            }
            Ok::<_, String>(buf)
        };
        let buf = tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .map_err(|_| i18n::t("settings.backend.noAnswer").to_string())??;
        let end = buf.iter().position(|b| *b == b'\n').unwrap_or(buf.len());
        if end == 0 {
            return Err(i18n::t("settings.backend.channelClosed").into());
        }
        serde_json::from_slice::<Value>(&buf[..end]).map_err(|e| i18n::tf("settings.backend.badAnswer", &[("error", &e)]))
    });
    task.await.map_err(|e| e.to_string())?
}

/// Above these the phone's encoder has panicked (120 fps capture, 150 Mbit/s); the defaults stay at
/// 60 fps and 50 Mbit/s and anything higher asks first, here as well as on the phone.
const SAFE_FPS: f64 = 60.0;
const MAX_FPS: f64 = 240.0;
const SAFE_BITRATE: f64 = 50_000_000.0;
const FPS_IDS: [&str; 3] = ["enc.expectedFrameRate", "dev.frameRateOverride", "vt.ExpectedFrameRate"];

fn ask(title: String, message: &str) -> Value {
    serde_json::json!({ "ok": false, "confirm": { "title": title, "message": message } })
}

fn fps_text(fps: f64) -> String {
    let r = (fps * 1000.0).round() / 1000.0;
    if r == r.trunc() { format!("{}", r as i64) } else { format!("{r}") }
}

/// Checks a camera request before it reaches the phone: low-latency rate control is never sent
/// (it made the phone restart), and frame rates above 60 fps or bitrates above 50 Mbit/s ask
/// first unless the request says `confirmed`. Ok(Some) is the answer to give instead of asking
/// the phone.
fn camera_guard(req: &Value) -> Result<Option<Value>, String> {
    let confirmed = req.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
    let num = |k: &str| req.get(k).and_then(Value::as_f64);
    match req.get("op").and_then(Value::as_str).unwrap_or("") {
        "row" if req.get("key").and_then(Value::as_str) == Some("lowLatencyRC") => {
            Err(i18n::t("settings.backend.lowLatencyOff").into())
        }
        "set" => {
            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
            let v = req.get("value").and_then(Value::as_f64);
            if id == "enc.spec.lowLatencyRC" {
                return Err(i18n::t("settings.backend.lowLatencyOff").into());
            }
            match v {
                Some(f) if FPS_IDS.contains(&id) && f > SAFE_FPS + 0.01 && !confirmed => Ok(Some(ask(
                    i18n::tf("settings.backend.confirmFpsTitle", &[("fps", &fps_text(f))]),
                    i18n::t("settings.backend.confirmFpsMessage"),
                ))),
                Some(b) if id == "enc.bitrate1080p60" && b > SAFE_BITRATE && !confirmed => Ok(Some(ask(
                    i18n::tf("settings.backend.confirmBitrateTitle", &[("mbps", &(b / 1_000_000.0).round())]),
                    i18n::t("settings.backend.confirmBitrateMessage"),
                ))),
                _ => Ok(None),
            }
        }
        "capture" => {
            if req.get("device").and_then(Value::as_str).unwrap_or("").is_empty() {
                return Err(i18n::t("settings.backend.noCamera").into());
            }
            let (w, h, fps) = (num("width").unwrap_or(0.0), num("height").unwrap_or(0.0), num("fps").unwrap_or(0.0));
            if w < 1.0 || h < 1.0 || !(fps > 0.0 && fps <= MAX_FPS + 0.01) {
                return Err(i18n::t("settings.backend.badFormat").into());
            }
            if fps > SAFE_FPS + 0.01 && !confirmed {
                return Ok(Some(ask(
                    i18n::tf("settings.backend.confirmFpsTitle", &[("fps", &fps_text(fps))]),
                    i18n::t("settings.backend.confirmFpsMessage"),
                )));
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

#[tauri::command]
pub async fn av_phone_settings(feature: String, request: Value) -> Result<Value, String> {
    let service = phone_service(&feature)?;
    if service == "camera-settings" {
        if let Some(answer) = camera_guard(&request)? {
            return Ok(answer);
        }
    }
    exchange(service, request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_defaults_ask_the_phone_for_nothing() {
        let mut o = camera_windows::api::Options::default();
        CameraSettings::default().apply(&mut o);
        assert_eq!(o.phone_profile, camera_windows::api::PhoneProfile::None);
        assert!(o.on_demand);
        assert!(!o.no_ds && !o.no_mf);
    }

    #[test]
    fn camera_keeps_media_foundation_off_when_absent() {
        let mut o = camera_windows::api::Options { no_mf: true, ..Default::default() };
        CameraSettings::default().apply(&mut o);
        assert!(o.no_mf);
    }

    #[test]
    fn set_key_checks_names_and_types() {
        let s = CameraSettings::default();
        assert_eq!(set_key(&s, "cams", Value::from("sw")).unwrap().cams, "sw");
        assert!(set_key(&s, "nope", Value::from(1)).is_err());
        assert!(set_key(&s, "on_demand", Value::from("yes")).is_err());
        let bad = set_key(&s, "profile", Value::from("ultra")).unwrap().normalized();
        assert_eq!(bad.profile, "phone");
    }

    #[test]
    fn camera_guard_keeps_the_safe_limits() {
        use serde_json::json;
        // never sent, confirmed or not
        assert!(camera_guard(&json!({"op": "set", "id": "enc.spec.lowLatencyRC", "value": true, "confirmed": true})).is_err());
        assert!(camera_guard(&json!({"op": "row", "key": "lowLatencyRC", "option": 1})).is_err());
        // 60 fps and 50 Mbit/s go straight through
        assert_eq!(camera_guard(&json!({"op": "capture", "device": "d", "width": 1920, "height": 1080, "fps": 60})).unwrap(), None);
        assert_eq!(camera_guard(&json!({"op": "set", "id": "enc.bitrate1080p60", "value": 50_000_000})).unwrap(), None);
        // above them asks first, until confirmed
        let a = camera_guard(&json!({"op": "capture", "device": "d", "width": 1920, "height": 1080, "fps": 120})).unwrap().unwrap();
        assert_eq!(a["confirm"]["title"], "Use 120 fps?");
        assert_eq!(camera_guard(&json!({"op": "capture", "device": "d", "width": 1920, "height": 1080, "fps": 120, "confirmed": true})).unwrap(), None);
        assert!(camera_guard(&json!({"op": "set", "id": "enc.bitrate1080p60", "value": 150_000_000})).unwrap().is_some());
        assert!(camera_guard(&json!({"op": "set", "id": "dev.frameRateOverride", "value": 120.0})).unwrap().is_some());
        // nonsense formats never reach the phone
        assert!(camera_guard(&json!({"op": "capture", "device": "d", "width": 1920, "height": 1080, "fps": 1000})).is_err());
        assert!(camera_guard(&json!({"op": "capture", "width": 1920, "height": 1080, "fps": 30})).is_err());
        assert_eq!(fps_text(29.97), "29.97");
    }

    #[test]
    fn both_devices_by_default_even_for_old_files() {
        // a saved file from before the setting existed, or an empty one
        let c: CameraSettings = serde_json::from_str(r#"{"profile":"standard"}"#).unwrap();
        assert_eq!(c.normalized().cams, "both");
        let m: MicSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(m.normalized().mics, "both");
        let mut o = microphone_windows::api::Options::default();
        MicSettings::default().apply(&mut o);
        assert_eq!(o.mics, microphone_windows::api::Mics::Both);
        let mut c = camera_windows::api::Options::default();
        CameraSettings::default().apply(&mut c);
        assert!(!c.no_ds && !c.no_mf);
    }

    #[test]
    fn mic_opus_frame_is_2_5_or_5() {
        let m = MicSettings { opus_frame_ms: 3.0, ..Default::default() }.normalized();
        assert_eq!(m.opus_frame_ms, 2.5);
        let mut o = microphone_windows::api::Options::default();
        m.apply(&mut o);
        assert_eq!(o.opus_frame_48k, 120);
        assert!(o.on_demand);
    }
}
