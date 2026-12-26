//! The settings windows' data and the rules that turn it into what they show, phone
//! pickers and status lines included. Pure: no
//! GPUI state, so the rules are unit tested.

use gpui_kit::SharedString;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::AvKind;
use crate::core::types::{Gate, StateName};
use crate::i18n::{t, tf, tk};

// ---- the feature row ----

/// `useRow`: the row's state, its link gate and the main window's card for it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowInfo {
    /// None until the store loaded.
    pub state: Option<StateName>,
    pub gate: Option<Gate>,
    /// None until the cards are known.
    pub card: Option<bool>,
}

impl RowInfo {
    pub fn live(&self) -> bool {
        self.state.is_some_and(|s| s.live())
    }

    pub fn running(&self) -> bool {
        self.state == Some(StateName::Running)
    }

    /// The card is off and nothing runs: the status offers Turn on.
    pub fn off(&self) -> bool {
        self.card == Some(false) && !self.live()
    }
}

/// `heldText`: why the feature cannot run now, or None.
pub fn held_text(g: Option<&Gate>) -> Option<SharedString> {
    let g = g?;
    if g.allowed {
        return None;
    }
    Some(match g.link.as_str() {
        "needs_cable" => t("settings.held.needsCable"),
        "bandwidth" => t("settings.held.bandwidth"),
        "no_transport" => t("settings.held.noTransport"),
        _ => g.reason.clone().map(SharedString::from).unwrap_or_else(|| t("settings.held.other")),
    })
}

// ---- this PC's side ----

/// avsettings.rs `HwDevice`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct HwDevice {
    pub installed: bool,
    pub unsupported: bool,
    pub detail: String,
    pub state: String,
    pub error: String,
    pub since_s: f64,
}

/// `av_settings_get` / `av_settings_set`.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct PcAnswer {
    pub settings: Value,
    pub live: bool,
    pub hw: Option<HwDevice>,
}

/// A settings object's field as text, a switch or a number.
pub fn s_str<'a>(s: &'a Value, key: &str) -> &'a str {
    s.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn s_bool(s: &Value, key: &str) -> bool {
    s.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn s_num(s: &Value, key: &str) -> f64 {
    s.get(key).and_then(Value::as_f64).unwrap_or(0.)
}

/// A number as JavaScript's `String(n)` writes it: no trailing `.0`.
pub fn num(v: f64) -> String {
    if v.is_finite() && v.fract() == 0. && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") }
}

/// `Math.round(v * 100) / 100`.
pub fn round2(v: f64) -> f64 {
    (v * 100.).round() / 100.
}

// ---- the preview and the status line ----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Off,
    Looking,
    Missing,
    Waiting,
    Live,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Wait,
    Off,
    Bad,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub tone: Tone,
    pub text: SharedString,
    pub detail: Option<SharedString>,
}

fn st(tone: Tone, text: SharedString) -> Status {
    Status { tone, text, detail: None }
}

fn sd(tone: Tone, text: SharedString, detail: impl Into<SharedString>) -> Status {
    Status { tone, text, detail: Some(detail.into()) }
}

/// What the status line reads from.
#[derive(Clone, Copy)]
pub struct StatusIn<'a> {
    pub kind: AvKind,
    pub row: &'a RowInfo,
    pub restarting: bool,
    pub phase: Phase,
    pub detail: &'a str,
    pub slow: bool,
    pub visible: bool,
    /// `cams` or `mics` of this PC's settings.
    pub which: Option<&'a str>,
    pub hw: Option<&'a HwDevice>,
    /// Mic only: av_hw_retry runs.
    pub retrying: bool,
}

impl StatusIn<'_> {
    /// Mic: attached for 30 s without Windows listing an endpoint.
    pub fn list_stuck(&self) -> bool {
        self.hw.is_some_and(|h| h.state == "attached" && h.since_s > 30.)
    }

    /// Mic: Try again restarts the row instead of reopening the preview.
    pub fn hw_failed(&self) -> bool {
        self.phase == Phase::Missing && self.which != Some("sw") && (self.hw.is_some_and(|h| h.state == "failed") || self.list_stuck())
    }
}

pub fn status(i: &StatusIn) -> Status {
    let cam = i.kind == AvKind::Camera;
    let k = |c: &'static str, m: &'static str| if cam { t(c) } else { t(m) };
    if i.row.off() {
        return st(Tone::Off, k("camera.status.off", "mic.status.off"));
    }
    if i.restarting && !i.row.running() {
        return st(Tone::Wait, k("camera.status.restarting", "mic.status.restarting"));
    }
    if !i.row.running() {
        return match held_text(i.row.gate.as_ref()) {
            Some(h) => st(Tone::Wait, h),
            None => st(Tone::Wait, k("camera.status.starting", "mic.status.starting")),
        };
    }
    match i.phase {
        Phase::Live => sd(Tone::Ok, t("settings.liveFromIphone"), i.detail.to_string()),
        Phase::Waiting => {
            let detail = if i.slow {
                Some(k("camera.status.waitingSlow", "mic.status.waitingSlow"))
            } else if !cam && !i.detail.is_empty() {
                Some(SharedString::from(i.detail.to_string()))
            } else {
                None
            };
            Status { tone: Tone::Wait, text: t("settings.waitingForIphone"), detail }
        }
        Phase::Missing if cam => {
            let detail = if i.which == Some("sw") {
                t("camera.status.missingSw")
            } else if i.hw.is_some_and(|h| h.unsupported) {
                t("camera.status.missingUnsupported")
            } else if i.hw.is_some_and(|h| !h.installed) {
                t("camera.status.missingNotInstalled")
            } else {
                t("camera.status.missingListing")
            };
            sd(Tone::Wait, t("camera.status.missing"), detail)
        }
        Phase::Missing => {
            let hw = i.hw;
            if i.which == Some("sw") {
                sd(Tone::Wait, t("mic.status.noPreview"), t("mic.status.noPreviewSw"))
            } else if hw.is_some_and(|h| h.unsupported) {
                sd(Tone::Off, t("mic.status.unsupported"), t("mic.status.unsupportedDetail"))
            } else if hw.is_some_and(|h| !h.installed) {
                sd(Tone::Wait, t("mic.status.notInstalled"), t("mic.status.notInstalledDetail"))
            } else if i.retrying {
                st(Tone::Wait, t("mic.status.restarting"))
            } else if let Some(h) = hw.filter(|h| h.state == "failed") {
                Status { tone: Tone::Bad, text: t("mic.status.failed"), detail: (!h.error.is_empty()).then(|| h.error.clone().into()) }
            } else if i.list_stuck() {
                sd(Tone::Bad, t("mic.status.notListed"), t("mic.status.notListedDetail"))
            } else if hw.is_some_and(|h| h.state == "attaching") {
                sd(Tone::Wait, t("mic.status.adding"), t("mic.status.attachingDetail"))
            } else if hw.is_some_and(|h| h.state == "attached") {
                sd(Tone::Wait, t("mic.status.adding"), t("mic.status.attachedDetail"))
            } else {
                sd(Tone::Wait, t("settings.waitingForIphone"), t("mic.status.waitingDetail"))
            }
        }
        Phase::Error => Status {
            tone: Tone::Bad,
            text: k("camera.status.error", "mic.status.error"),
            detail: (!i.detail.is_empty()).then(|| i.detail.to_string().into()),
        },
        _ if !i.visible => st(Tone::Off, t("settings.previewPaused")),
        _ => st(Tone::Wait, k("camera.status.opening", "mic.status.opening")),
    }
}

// ---- the phone's side (avsettings.rs, SettingsLink.swift) ----

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Risk {
    pub title: String,
    pub message: String,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PhoneOption {
    pub title: String,
    pub risk: Option<Risk>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RowSlider {
    pub id: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub neutral: f64,
    pub value: Option<f64>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Torch {
    pub has: bool,
    pub available: bool,
    pub active: bool,
    pub chosen: bool,
    pub level: f64,
    pub error: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PhoneRow {
    pub key: String,
    pub section: String,
    pub title: String,
    pub toggle: bool,
    pub current: i64,
    pub options: Vec<PhoneOption>,
    pub failed: Vec<String>,
    pub slider: Option<RowSlider>,
    pub torch: Option<Torch>,
}

impl PhoneRow {
    pub fn warn_any(&self) -> bool {
        self.options.iter().any(|o| o.risk.is_some())
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct PhoneSetting {
    pub id: String,
    pub group: String,
    pub title: String,
    pub info: String,
    pub scope: String,
    pub read_only: bool,
    pub explicit: bool,
    pub risky: bool,
    pub kind: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub unit: Option<String>,
    pub choices: Option<Vec<String>>,
    pub value: Value,
    pub shipped: Value,
    pub status: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CaptureRate {
    pub fps: f64,
    pub label: String,
    pub risk: Option<Risk>,
    pub failed: Option<String>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CaptureFormat {
    pub width: u32,
    pub height: u32,
    pub rates: Vec<CaptureRate>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CaptureDevice {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub position: String,
    pub formats: Vec<CaptureFormat>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CaptureCurrent {
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CaptureCatalog {
    pub current: Option<CaptureCurrent>,
    pub devices: Vec<CaptureDevice>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct MicDataSource {
    pub id: i64,
    pub name: String,
    pub location: String,
    pub orientation: String,
    pub patterns: Vec<String>,
    pub selected: Option<bool>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct MicPort {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub channels: u32,
    pub current: bool,
    pub data_sources: Vec<MicDataSource>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Granted {
    pub sample_rate: f64,
    pub channels: u32,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct MicInputs {
    pub ports: Vec<MicPort>,
    pub granted: Option<Granted>,
}

/// One answer of `av_phone_settings`.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Answer {
    pub ok: bool,
    pub error: Option<String>,
    pub confirm: Option<Risk>,
    pub running: Option<bool>,
    pub rows: Option<Vec<PhoneRow>>,
    pub settings: Option<Vec<PhoneSetting>>,
    pub capture: Option<CaptureCatalog>,
    pub inputs: Option<MicInputs>,
    pub values: Option<Map<String, Value>>,
}

/// `PhoneState`: what the phone last told this window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PhoneData {
    pub rows: Vec<PhoneRow>,
    pub settings: Option<Vec<PhoneSetting>>,
    pub running: bool,
    /// Camera only; None when the phone's app predates it.
    pub capture: Option<CaptureCatalog>,
    /// Microphone only; None when the phone's app predates it.
    pub inputs: Option<MicInputs>,
    /// Values the windows show outside the rows; None means the default.
    pub values: Option<Map<String, Value>>,
}

impl PhoneData {
    pub fn from_answer(a: Answer) -> Self {
        // an older phone app sends no values, but in developer mode every setting carries its own
        let values = a
            .values
            .or_else(|| a.settings.as_ref().map(|s| s.iter().map(|s| (s.id.clone(), s.value.clone())).collect()));
        PhoneData { rows: a.rows.unwrap_or_default(), settings: a.settings, running: a.running.unwrap_or(false), capture: a.capture, inputs: a.inputs, values }
    }

    pub fn value(&self, id: &str) -> Option<&Value> {
        self.values.as_ref().and_then(|v| v.get(id)).filter(|v| !v.is_null())
    }
}

/// The request sent for an operation: `{...req, dev, catalog}`.
pub fn request(req: &Value, dev: bool, catalog: bool) -> Value {
    let mut m = req.as_object().cloned().unwrap_or_default();
    m.insert("dev".into(), Value::Bool(dev));
    m.insert("catalog".into(), Value::Bool(catalog));
    Value::Object(m)
}

/// The same request, confirmed after the alert.
pub fn confirmed(req: &Value) -> Value {
    let mut m = req.as_object().cloned().unwrap_or_default();
    m.insert("confirmed".into(), Value::Bool(true));
    Value::Object(m)
}

// ---- the camera picker ----

/// `FrameRateLimits.safeFPS` on the phone: 120 fps made it restart.
pub const SAFE_FPS: f64 = 60.;
/// The phone's Mirror row, drawn with the lens and format.
pub const MIRROR_KEY: &str = "mirror";
/// Never offered from the PC: low-latency rate control made the phone restart.
pub const NEVER: &[&str] = &["lowLatencyRC"];

pub fn camera_label(d: &CaptureDevice) -> SharedString {
    let key = format!("settings.lens.types.{}", d.kind);
    let ty: SharedString = if crate::i18n::has(&key) { tk(&key) } else { d.name.clone().into() };
    match d.position.as_str() {
        "front" => tf("settings.lens.front", &[("type", &ty)]),
        "back" => tf("settings.lens.back", &[("type", &ty)]),
        _ => tf("settings.lens.other", &[("type", &ty)]),
    }
}

pub fn pixels(f: &CaptureFormat) -> u64 {
    f.width as u64 * f.height as u64
}

pub fn same_size(f: &CaptureFormat, w: u32, h: u32) -> bool {
    f.width == w && f.height == h
}

pub fn risky(r: &CaptureRate) -> bool {
    r.risk.is_some() || r.fps > SAFE_FPS + 0.01
}

pub fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.01
}

/// The rate to keep when the format changes: the same one if offered and safe, else the fastest
/// safe one.
pub fn keep_rate(f: &CaptureFormat, fps: f64) -> f64 {
    let ok: Vec<&CaptureRate> = f.rates.iter().filter(|r| r.failed.is_none()).collect();
    if let Some(same) = ok.iter().find(|r| near(r.fps, fps) && !risky(r)) {
        return same.fps;
    }
    let mut safe: Vec<&&CaptureRate> = ok.iter().filter(|r| !risky(r)).collect();
    safe.sort_by(|a, b| b.fps.total_cmp(&a.fps));
    safe.first().map(|r| r.fps).or_else(|| ok.first().map(|r| r.fps)).or_else(|| f.rates.first().map(|r| r.fps)).unwrap_or(SAFE_FPS)
}

/// The device, formats (largest first), format and rates (slowest first) the picker shows.
pub struct CameraPick<'a> {
    pub device: &'a CaptureDevice,
    pub formats: Vec<&'a CaptureFormat>,
    pub format: Option<&'a CaptureFormat>,
    pub rates: Vec<&'a CaptureRate>,
    pub rate: Option<&'a CaptureRate>,
}

pub fn camera_pick(cat: &CaptureCatalog) -> Option<CameraPick<'_>> {
    let cur = cat.current.as_ref();
    let device = cur.and_then(|c| cat.devices.iter().find(|d| d.id == c.device)).or_else(|| cat.devices.first())?;
    let mut formats: Vec<&CaptureFormat> = device.formats.iter().collect();
    formats.sort_by(|a, b| pixels(b).cmp(&pixels(a)));
    let format = cur.and_then(|c| formats.iter().copied().find(|f| same_size(f, c.width, c.height))).or_else(|| formats.first().copied());
    let mut rates: Vec<&CaptureRate> = format.map(|f| f.rates.iter().collect()).unwrap_or_default();
    rates.sort_by(|a, b| a.fps.total_cmp(&b.fps));
    let rate = cur.filter(|c| c.device == device.id).and_then(|c| rates.iter().copied().find(|r| near(r.fps, c.fps)));
    Some(CameraPick { device, formats, format, rates, rate })
}

/// Picking another camera keeps the resolution when it offers it, else 1080p, else its largest.
pub fn format_for_camera<'a>(d: &'a CaptureDevice, keep: Option<(u32, u32)>) -> Option<&'a CaptureFormat> {
    let mut list: Vec<&CaptureFormat> = d.formats.iter().collect();
    list.sort_by(|a, b| pixels(b).cmp(&pixels(a)));
    keep.and_then(|(w, h)| list.iter().copied().find(|x| same_size(x, w, h)))
        .or_else(|| list.iter().copied().find(|x| same_size(x, 1920, 1080)))
        .or_else(|| list.first().copied())
}

/// Labels repeat when a phone has two cameras of one kind on one side: those get the name too.
pub fn camera_labels(devices: &[CaptureDevice]) -> Vec<SharedString> {
    let labels: Vec<SharedString> = devices.iter().map(camera_label).collect();
    labels
        .iter()
        .zip(devices)
        .map(|(l, d)| {
            if labels.iter().filter(|x| *x == l).count() > 1 {
                tf("settings.lens.duplicate", &[("label", l), ("name", &d.name)])
            } else {
                l.clone()
            }
        })
        .collect()
}

// ---- the microphone picker ----

/// `StaticCatalogue.polarChoices` on the phone; choices travel as their index.
pub const POLAR: [&str; 4] = ["omnidirectional", "cardioid", "subcardioid", "stereo"];

pub fn polar_label(i: usize) -> SharedString {
    match i {
        0 => t("settings.micPicker.patterns.omnidirectional"),
        1 => t("settings.micPicker.patterns.cardioid"),
        2 => t("settings.micPicker.patterns.subcardioid"),
        _ => t("settings.micPicker.patterns.stereo"),
    }
}

pub fn sample_format_label(i: usize) -> SharedString {
    match i {
        0 => t("settings.micPicker.sampleFormats.float32"),
        1 => t("settings.micPicker.sampleFormats.int16"),
        2 => t("settings.micPicker.sampleFormats.int24"),
        _ => t("settings.micPicker.sampleFormats.int32"),
    }
}

pub fn channels_label(n: u32) -> SharedString {
    match n {
        1 => t("settings.micPicker.mono"),
        2 => t("settings.micPicker.stereo"),
        _ => tf("settings.micPicker.nChannels", &[("count", &n)]),
    }
}

pub fn source_label(name: &str, location: &str) -> SharedString {
    let where_ = if !location.is_empty() && location != "unknown" { location.to_lowercase() } else { String::new() };
    if !where_.is_empty() && !name.to_lowercase().contains(&where_) {
        tf("settings.micPicker.sourceWhere", &[("name", &name), ("where", &where_)])
    } else {
        name.to_string().into()
    }
}

/// What the microphone picker reads from the phone's values.
pub struct MicPick<'a> {
    pub port_id: Option<String>,
    pub source_id: Option<i64>,
    pub pattern: Option<i64>,
    pub channels: u32,
    pub sample_format: i64,
    pub port: Option<&'a MicPort>,
    pub source: Option<&'a MicDataSource>,
    /// Indexes into [`POLAR`].
    pub patterns: Vec<usize>,
}

pub fn mic_pick(data: &PhoneData) -> MicPick<'_> {
    let port_id = data.value("in.port").and_then(Value::as_str).map(str::to_string);
    let source_id = data.value("in.dataSource").and_then(Value::as_i64);
    let pattern = data.value("in.polarPattern").and_then(Value::as_i64);
    let channels = data.value("fmt.channels").and_then(Value::as_u64).unwrap_or(1) as u32;
    let sample_format = data.value("fmt.sampleFormat").and_then(Value::as_i64).unwrap_or(0);
    let ports: &[MicPort] = data.inputs.as_ref().map(|i| i.ports.as_slice()).unwrap_or(&[]);
    let port = port_id
        .as_deref()
        .and_then(|id| ports.iter().find(|p| p.id == id))
        .or_else(|| ports.iter().find(|p| p.current))
        .or_else(|| ports.iter().find(|p| p.kind == "Built-in microphone"));
    let sources: &[MicDataSource] = port.map(|p| p.data_sources.as_slice()).unwrap_or(&[]);
    let source = source_id.and_then(|id| sources.iter().find(|d| d.id == id)).or_else(|| sources.iter().find(|d| d.selected == Some(true)));
    let patterns = source.map(|s| s.patterns.iter().filter_map(|p| POLAR.iter().position(|x| x == p)).collect()).unwrap_or_default();
    MicPick { port_id, source_id, pattern, channels, sample_format, port, source, patterns }
}

// ---- the phone's rows ----

pub fn torch_text(v: f64) -> SharedString {
    if v < 0.01 { t("settings.torch.off") } else { tf("settings.torch.percent", &[("percent", &((v * 100.).round() as i64))]) }
}

pub fn torch_level(v: f64) -> f64 {
    if v < 0.01 { 0. } else { round2(v) }
}

/// Sliders the phone follows while they are dragged, as the flashlight does.
pub fn live_slider(id: &str) -> bool {
    matches!(id, "dev.zoom" | "dev.exposureBias")
}

/// What a row slider sends: the rounded value, and None at the neutral point (the default).
pub fn slider_send(v: f64, neutral: f64) -> (f64, Option<f64>) {
    let r = round2(v);
    (r, if (r - neutral).abs() < 0.001 { None } else { Some(r) })
}

pub fn slider_text(id: &str, v: f64, auto: bool) -> SharedString {
    match id {
        "sess.inputGain" => {
            if auto {
                t("settings.slider.auto")
            } else {
                tf("settings.slider.percent", &[("percent", &((v * 100.).round() as i64))])
            }
        }
        "dev.zoom" => tf("settings.slider.zoom", &[("value", &format!("{v:.1}"))]),
        _ => {
            if v.abs() < 0.05 {
                "0".into()
            } else {
                format!("{}{v:.1}", if v > 0. { "+" } else { "" }).into()
            }
        }
    }
}

pub fn section_footer(section: &str) -> Option<SharedString> {
    match section {
        "Video" => Some(t("settings.sectionFooter.video")),
        "Audio" => Some(t("settings.sectionFooter.audio")),
        _ => None,
    }
}

/// A setting's value as the text field shows it.
pub fn show_value(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map(num).unwrap_or_else(|| n.to_string()),
        v => v.to_string(),
    }
}

/// The settings that match the search and the changed-only switch, grouped in first-seen order.
pub fn filter_groups<'a>(all: &'a [PhoneSetting], q: &str, only_changed: bool) -> Vec<(&'a str, Vec<&'a PhoneSetting>)> {
    let needle = q.trim().to_lowercase();
    let mut out: Vec<(&str, Vec<&PhoneSetting>)> = Vec::new();
    for s in all {
        if only_changed && !s.explicit {
            continue;
        }
        if !needle.is_empty() && !format!("{} {} {} {}", s.id, s.group, s.title, s.info).to_lowercase().contains(&needle) {
            continue;
        }
        match out.iter_mut().find(|(g, _)| *g == s.group) {
            Some((_, list)) => list.push(s),
            None => out.push((&s.group, vec![s])),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rate(fps: f64) -> CaptureRate {
        CaptureRate { fps, label: num(fps), ..Default::default() }
    }

    #[test]
    fn numbers_print_as_javascript_does() {
        assert_eq!(num(8.), "8");
        assert_eq!(num(2.5), "2.5");
        assert_eq!(num(round2(29.970_03)), "29.97");
    }

    #[test]
    fn keep_rate_prefers_the_same_safe_rate_then_the_fastest_safe_one() {
        let f = CaptureFormat { width: 1920, height: 1080, rates: vec![rate(30.), rate(60.), rate(120.)] };
        assert_eq!(keep_rate(&f, 30.), 30.);
        // 120 is above the safe limit: the fastest safe one instead
        assert_eq!(keep_rate(&f, 120.), 60.);
        let failed = CaptureFormat { rates: vec![CaptureRate { failed: Some("x".into()), ..rate(60.) }, rate(24.)], ..f };
        assert_eq!(keep_rate(&failed, 60.), 24.);
    }

    #[test]
    fn the_camera_pick_follows_the_current_capture() {
        let cat: CaptureCatalog = serde_json::from_value(json!({
            "current": {"device": "b", "width": 1280, "height": 720, "fps": 30},
            "devices": [
                {"id": "a", "name": "Front", "type": "TrueDepthCamera", "position": "front", "formats": [{"width": 640, "height": 480, "rates": [{"fps": 30, "label": "30"}]}]},
                {"id": "b", "name": "Back", "type": "WideAngleCamera", "position": "back", "formats": [
                    {"width": 1280, "height": 720, "rates": [{"fps": 60, "label": "60"}, {"fps": 30, "label": "30"}]},
                    {"width": 1920, "height": 1080, "rates": [{"fps": 30, "label": "30"}]}
                ]}
            ]
        }))
        .unwrap();
        let p = camera_pick(&cat).unwrap();
        assert_eq!(p.device.id, "b");
        assert_eq!(p.formats[0].width, 1920);
        assert_eq!(p.format.unwrap().width, 1280);
        assert_eq!(p.rates.iter().map(|r| r.fps).collect::<Vec<_>>(), vec![30., 60.]);
        assert_eq!(p.rate.unwrap().fps, 30.);
        assert_eq!(format_for_camera(&cat.devices[0], Some((1280, 720))).unwrap().width, 640);
    }

    #[test]
    fn mic_pick_falls_back_to_the_current_port() {
        let a: Answer = serde_json::from_value(json!({
            "ok": true,
            "inputs": {"ports": [
                {"id": "p1", "name": "iPhone Microphone", "type": "Built-in microphone", "channels": 2, "current": true,
                 "dataSources": [{"id": 7, "name": "Bottom", "location": "Lower", "orientation": "Bottom", "patterns": ["omnidirectional", "cardioid", "weird"], "selected": true}]}
            ]},
            "values": {"in.port": null, "fmt.channels": 2}
        }))
        .unwrap();
        let d = PhoneData::from_answer(a);
        let p = mic_pick(&d);
        assert_eq!(p.port.unwrap().id, "p1");
        assert_eq!(p.source.unwrap().id, 7);
        assert_eq!(p.patterns, vec![0, 1]);
        assert_eq!(p.channels, 2);
        assert_eq!(p.port_id, None);
    }

    #[test]
    fn settings_filter_and_group_in_order() {
        let s: Vec<PhoneSetting> = serde_json::from_value(json!([
            {"id": "a.one", "group": "A", "title": "One", "explicit": true},
            {"id": "b.two", "group": "B", "title": "Two"},
            {"id": "a.three", "group": "A", "title": "Three", "info": "zoom"}
        ]))
        .unwrap();
        let g = filter_groups(&s, "", false);
        assert_eq!(g.iter().map(|(g, l)| (*g, l.len())).collect::<Vec<_>>(), vec![("A", 2), ("B", 1)]);
        assert_eq!(filter_groups(&s, "ZOOM", false)[0].1[0].id, "a.three");
        assert_eq!(filter_groups(&s, "", true).len(), 1);
    }

    #[test]
    fn requests_carry_dev_and_catalog() {
        let r = request(&json!({"op": "get"}), true, false);
        assert_eq!(r, json!({"op": "get", "dev": true, "catalog": false}));
        assert_eq!(confirmed(&json!({"op": "row"}))["confirmed"], json!(true));
    }

    #[test]
    fn the_status_line_follows_the_react_rules() {
        let row = RowInfo { state: Some(StateName::Running), gate: None, card: Some(true) };
        let base = StatusIn { kind: AvKind::Mic, row: &row, restarting: false, phase: Phase::Missing, detail: "", slow: false, visible: true, which: Some("both"), hw: None, retrying: false };
        let hw = HwDevice { installed: true, state: "attached".into(), since_s: 40., ..Default::default() };
        let s = status(&StatusIn { hw: Some(&hw), ..base });
        assert_eq!(s.tone, Tone::Bad);
        assert!(StatusIn { hw: Some(&hw), ..base }.hw_failed());
        let off = RowInfo { state: Some(StateName::Stopped), gate: None, card: Some(false) };
        assert_eq!(status(&StatusIn { row: &off, ..base }).tone, Tone::Off);
        let live = status(&StatusIn { kind: AvKind::Camera, phase: Phase::Live, detail: "1920x1080", ..base });
        assert_eq!((live.tone, live.detail.as_deref()), (Tone::Ok, Some("1920x1080")));
    }
}
