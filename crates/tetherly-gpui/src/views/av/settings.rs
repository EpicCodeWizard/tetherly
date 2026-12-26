//! The settings side of a settings window (`.av-settings`): the phone's settings through the data
//! link, developer mode, this PC's
//! settings, every iPhone setting in developer mode, Reset, and the confirmation alert.
//!
//! The phone is read when the window opens, when developer mode changes, when the window gets
//! focus (at most every 5 s) and when this feature's link gate opens or moves; event-driven, no
//! polling. A dragged slider follows the thumb at the phone's pace: one request in flight per
//! slider, the latest value waits, nothing queues behind it.
//!
//! Controls with state (pop-up buttons, sliders, text fields) are entities kept by a key, made on
//! first use and updated from the data on each render; their events come back by key, so a
//! handler always reads the data current at that moment.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::*;
use serde_json::{Value, json};
use tetherly_core::avsettings;

use super::list::{self, Row, action_row, changed_dot, group, warn_icon};
use super::model::{self, *};
use super::pc::PcState;
use super::preview::row_info;
use super::{AvKind, prefs};
use crate::core::{self, store};
use crate::fonts;
use crate::i18n::{t, tf};
use crate::theme::{self, IosColors};
use crate::ui::css;
use crate::ui::{Button, Choice, Look, Modal, ModalLook, SearchFieldState, SelectEvent, SelectState, SliderEvent, SliderState, Switch, TextFieldEvent, TextFieldState, Tip};

/// Focusing the window again sooner than this after a full read skips one.
const FOCUS_REFRESH: Duration = Duration::from_secs(5);

// ---- this PC's rows ----

enum Ctl {
    Select(&'static [(&'static str, &'static str)]),
    /// Choices shown as their own value.
    Raw(&'static [&'static str]),
    Switch,
    Field { min: f64, max: f64, step: f64, unit: Option<&'static str>, scale: f64 },
}

struct PcRow {
    key: &'static str,
    label: &'static str,
    detail: Option<&'static str>,
    ctl: Ctl,
}

const fn field(min: f64, max: f64, step: f64, unit: Option<&'static str>) -> Ctl {
    Ctl::Field { min, max, step, unit, scale: 1. }
}

const CAMERA_PC: &[PcRow] = &[
    PcRow { key: "cams", label: "camera.cameras", detail: Some("camera.camerasDetail"), ctl: Ctl::Select(&[("both", "camera.cams.both"), ("hw", "camera.cams.hw"), ("sw", "camera.cams.sw")]) },
    PcRow {
        key: "profile",
        label: "camera.streamProfile",
        detail: Some("camera.streamProfileDetail"),
        ctl: Ctl::Select(&[("phone", "camera.profiles.phone"), ("standard", "camera.profiles.standard"), ("low-latency", "camera.profiles.lowLatency"), ("low-latency-hevc", "camera.profiles.lowLatencyHevc")]),
    },
    PcRow { key: "on_demand", label: "settings.onlyWhileInUse", detail: Some("camera.onDemandDetail"), ctl: Ctl::Switch },
];

const CAMERA_DEV: &[PcRow] = &[
    PcRow { key: "linger_s", label: "settings.keepStreaming", detail: Some("settings.keepStreamingDetail"), ctl: field(0., 600., 1., Some("settings.unit.seconds")) },
    PcRow { key: "mf_gpu", label: "camera.mfGpu", detail: None, ctl: Ctl::Switch },
    PcRow { key: "catch_up", label: "camera.catchUp", detail: None, ctl: Ctl::Switch },
    PcRow { key: "reader_spin_us", label: "camera.readerSpin", detail: None, ctl: field(0., 20000., 100., Some("settings.unit.microseconds")) },
    PcRow { key: "keepalive", label: "camera.keepalive", detail: None, ctl: Ctl::Raw(&["kernel", "memset", "off"]) },
    PcRow { key: "gpu_wait", label: "camera.gpuWait", detail: None, ctl: Ctl::Raw(&["hybrid", "spin", "block"]) },
    PcRow { key: "h264_parser", label: "camera.h264Parser", detail: None, ctl: Ctl::Raw(&["own", "cuvid"]) },
    PcRow { key: "boundary", label: "camera.boundary", detail: None, ctl: Ctl::Raw(&["auto", "aud", "length", "next-frame"]) },
    PcRow { key: "copy", label: "camera.readback", detail: None, ctl: Ctl::Raw(&["linear", "2d"]) },
    PcRow { key: "ds_buffers", label: "camera.dsBuffers", detail: None, ctl: field(1., 4., 1., None) },
    PcRow { key: "shared_slot", label: "camera.sharedSlot", detail: Some("camera.sharedSlotDetail"), ctl: Ctl::Switch },
    PcRow { key: "latency_events", label: "camera.latencyEvents", detail: None, ctl: Ctl::Switch },
    PcRow { key: "verbose", label: "settings.verboseLog", detail: None, ctl: Ctl::Switch },
];

const MIC_PC: &[PcRow] = &[
    PcRow { key: "mics", label: "mic.microphones", detail: Some("mic.microphonesDetail"), ctl: Ctl::Select(&[("both", "mic.mics.both"), ("hw", "mic.mics.hw"), ("sw", "mic.mics.sw")]) },
    PcRow { key: "on_demand", label: "settings.onlyWhileInUse", detail: Some("mic.onDemandDetail"), ctl: Ctl::Switch },
];

const MIC_DEV: &[PcRow] = &[
    PcRow { key: "linger_s", label: "settings.keepStreaming", detail: Some("settings.keepStreamingDetail"), ctl: field(0., 600., 1., Some("settings.unit.seconds")) },
    PcRow { key: "hw_backend", label: "mic.hwBackend", detail: Some("mic.hwBackendDetail"), ctl: Ctl::Select(&[("auto", "mic.backends.auto"), ("usb", "mic.backends.usb"), ("cable", "mic.backends.cable")]) },
    PcRow { key: "hw_exclusive", label: "mic.exclusive", detail: Some("mic.exclusiveDetail"), ctl: Ctl::Switch },
    PcRow { key: "jitter_ms", label: "mic.jitter", detail: None, ctl: field(0., 200., 1., Some("settings.unit.ms")) },
    PcRow { key: "jitter_fixed", label: "mic.jitterFixed", detail: Some("mic.jitterFixedDetail"), ctl: Ctl::Switch },
    PcRow { key: "hw_catchup_ms", label: "mic.hwCatchup", detail: None, ctl: field(5., 1000., 1., Some("settings.unit.ms")) },
    PcRow { key: "ds_catchup_ms", label: "mic.swCatchup", detail: None, ctl: field(5., 1000., 1., Some("settings.unit.ms")) },
    PcRow { key: "ds_min_ms", label: "mic.swMin", detail: None, ctl: field(0., 100., 1., Some("settings.unit.ms")) },
    PcRow { key: "opus_bitrate", label: "mic.btBitrate", detail: Some("mic.btBitrateDetail"), ctl: Ctl::Field { min: 6., max: 128., step: 1., unit: Some("settings.unit.kbits"), scale: 1000. } },
    PcRow { key: "opus_frame_ms", label: "mic.btFrame", detail: None, ctl: Ctl::Select(&[("2.5", "mic.frame25"), ("5", "mic.frame5")]) },
    PcRow { key: "verbose", label: "settings.verboseLog", detail: None, ctl: Ctl::Switch },
];

fn pc_rows(kind: AvKind, dev: bool) -> &'static [PcRow] {
    match (kind, dev) {
        (AvKind::Camera, false) => CAMERA_PC,
        (AvKind::Camera, true) => CAMERA_DEV,
        (AvKind::Mic, false) => MIC_PC,
        (AvKind::Mic, true) => MIC_DEV,
    }
}

fn find_pc_row(kind: AvKind, key: &str) -> Option<&'static PcRow> {
    pc_rows(kind, false).iter().chain(pc_rows(kind, true)).find(|r| r.key == key)
}

// ---- the pane ----

struct Ask {
    title: SharedString,
    message: SharedString,
    go: AskGo,
    action: SharedString,
}

enum AskGo {
    /// The request again, confirmed.
    Resend(Value),
    Reset,
}

#[derive(Default)]
struct Queue {
    running: bool,
    next: Option<(Value, bool)>,
}

#[derive(Default)]
struct Controls {
    selects: HashMap<SharedString, (Entity<SelectState>, Option<SharedString>)>,
    sliders: HashMap<SharedString, (Entity<SliderState>, (f64, f64, f64), Rc<Cell<bool>>)>,
    fields: HashMap<SharedString, (Entity<TextFieldState>, String)>,
    subs: Vec<Subscription>,
}

pub struct SettingsPane {
    kind: AvKind,
    pc: Entity<PcState>,
    narrow: bool,
    dev: bool,
    data: Option<PhoneData>,
    error: Option<String>,
    busy: bool,
    seq: u64,
    refreshed_at: Option<Instant>,
    seen_gate: String,
    queues: HashMap<String, Queue>,
    /// slider values on their way to the phone, shown until it answered
    wants: HashMap<String, f64>,
    ask: Option<Ask>,
    ask_focused: bool,
    ask_focus: FocusHandle,
    query: SharedString,
    only_changed: bool,
    search: Option<(Entity<SearchFieldState>, usize)>,
    ctl: Controls,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

fn gate_key(kind: AvKind, cx: &App) -> String {
    match row_info(kind, cx).gate {
        Some(g) if g.allowed => g.transport.map(|t| t.key()).unwrap_or_else(|| "none".into()),
        _ => String::new(),
    }
}

impl SettingsPane {
    pub fn new(kind: AvKind, pc: Entity<PcState>, narrow: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&pc, |_, _, cx| cx.notify()),
            // the phone is asked again only when this feature's gate opened or moved
            cx.observe(&store::get(cx), |this: &mut Self, _, cx| {
                let key = gate_key(this.kind, cx);
                if !key.is_empty() && key != this.seen_gate {
                    this.refresh(cx);
                }
                this.seen_gate = key;
            }),
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if window.is_window_active() && this.refreshed_at.is_none_or(|t| t.elapsed() >= FOCUS_REFRESH) {
                    this.refresh(cx);
                }
            }),
        ];
        let mut s = SettingsPane {
            kind,
            pc,
            narrow,
            dev: prefs::developer(kind),
            data: None,
            error: None,
            busy: false,
            seq: 0,
            refreshed_at: None,
            seen_gate: gate_key(kind, cx),
            queues: HashMap::new(),
            wants: HashMap::new(),
            ask: None,
            ask_focused: false,
            ask_focus: cx.focus_handle(),
            query: SharedString::default(),
            only_changed: false,
            search: None,
            ctl: Controls::default(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        };
        s.refresh(cx);
        s
    }

    pub fn set_narrow(&mut self, narrow: bool, cx: &mut Context<Self>) {
        if self.narrow != narrow {
            self.narrow = narrow;
            cx.notify();
        }
    }

    // ---- talking to the phone ----

    /// One request; `light` for a slider step (rows only back, no busy state).
    fn exchange(&mut self, req: Value, light: bool, cx: &mut Context<Self>) -> Task<()> {
        self.seq += 1;
        let n = self.seq;
        if !light && !self.busy {
            self.busy = true;
            cx.notify();
        }
        let full = if light { model::request(&req, false, false) } else { model::request(&req, self.dev, true) };
        let feature = self.kind.feature().to_string();
        cx.spawn(async move |this, cx| {
            let r = if let Some(fake) = super::fake_phone(&feature, &full) {
                Ok(fake)
            } else {
                core::call_async(move |_, _| avsettings::av_phone_settings(feature, full)).await
            };
            let _ = this.update(cx, |this, cx| this.answer(n, req, light, r, cx));
        })
    }

    fn answer(&mut self, n: u64, req: Value, light: bool, r: Result<Value, String>, cx: &mut Context<Self>) {
        if n != self.seq {
            return;
        }
        self.busy = false;
        match r.and_then(|v| serde_json::from_value::<Answer>(v).map_err(|e| e.to_string())) {
            Err(e) => self.error = Some(e),
            Ok(a) if !light && a.confirm.is_some() => {
                let c = a.confirm.unwrap_or_default();
                self.open_ask(Ask { title: c.title.into(), message: c.message.into(), go: AskGo::Resend(confirmed(&req)), action: t("settings.useAnyway") });
            }
            Ok(a) if !a.ok => self.error = Some(a.error.unwrap_or_else(|| t("settings.phoneRefused").to_string())),
            Ok(a) => {
                self.error = None;
                if light {
                    let running = a.running.unwrap_or(false);
                    if let (Some(d), Some(rows)) = (self.data.as_mut(), a.rows) {
                        d.rows = rows;
                        d.running = running;
                    }
                } else {
                    self.data = Some(PhoneData::from_answer(a));
                }
            }
        }
        cx.notify();
    }

    fn call(&mut self, req: Value, cx: &mut Context<Self>) -> Task<()> {
        self.exchange(req, false, cx)
    }

    fn send(&mut self, req: Value, cx: &mut Context<Self>) {
        self.call(req, cx).detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let task = self.call(json!({"op": "get"}), cx);
        cx.spawn(async move |this, cx| {
            task.await;
            let _ = this.update(cx, |this, _| this.refreshed_at = Some(Instant::now()));
        })
        .detach();
    }

    fn set_value(&mut self, id: &str, value: Value, cx: &mut Context<Self>) -> Task<()> {
        self.call(json!({"op": "set", "id": id, "value": value}), cx)
    }

    /// Several requests one after the other (a port change clears its source and pattern first).
    fn chain(&mut self, reqs: Vec<Value>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for req in reqs {
                let Ok(task) = this.update(cx, |this, cx| this.call(req, cx)) else { return };
                task.await;
            }
        })
        .detach();
    }

    fn follow(&mut self, key: String, shown: f64, req: Value, live: bool, cx: &mut Context<Self>) {
        let q = self.queues.entry(key.clone()).or_default();
        q.next = Some((req, live));
        let running = q.running;
        if self.wants.get(&key) != Some(&shown) {
            self.wants.insert(key.clone(), shown);
            cx.notify();
        }
        if running {
            return;
        }
        if let Some(q) = self.queues.get_mut(&key) {
            q.running = true;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let next = this.update(cx, |this, _| this.queues.get_mut(&key).and_then(|q| q.next.take())).ok().flatten();
                let Some((req, live)) = next else { break };
                let Ok(task) = this.update(cx, |this, cx| this.exchange(req, live, cx)) else { return };
                task.await;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(q) = this.queues.get_mut(&key) {
                    q.running = false;
                }
                this.wants.remove(&key);
                cx.notify();
            });
        })
        .detach();
    }

    fn open_ask(&mut self, ask: Ask) {
        self.ask = Some(ask);
        self.ask_focused = false;
    }

    fn close_ask(&mut self, go: bool, cx: &mut Context<Self>) {
        if let Some(a) = self.ask.take()
            && go
        {
            match a.go {
                AskGo::Resend(req) => self.send(req, cx),
                AskGo::Reset => self.send(json!({"op": "reset"}), cx),
            }
        }
        cx.notify();
    }

    fn set_dev(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.dev != on {
            self.dev = on;
            prefs::set_developer(self.kind, on);
            // what the phone sends depends on it
            self.refresh(cx);
            cx.notify();
        }
    }

    // ---- control events, by key ----

    fn on_select(&mut self, key: &str, v: SharedString, cx: &mut Context<Self>) {
        let v = v.to_string();
        if let Some(k) = key.strip_prefix("pc:") {
            let value = if k == "opus_frame_ms" { json!(v.parse::<f64>().unwrap_or(5.)) } else { json!(v) };
            self.pc.update(cx, |pc, cx| pc.set(k, value, cx));
        } else if let Some(k) = key.strip_prefix("row:") {
            if let Ok(i) = v.parse::<i64>() {
                self.send(json!({"op": "row", "key": k, "option": i}), cx);
            }
        } else if let Some(id) = key.strip_prefix("set:") {
            let kind = self.setting(id).map(|s| s.kind.clone()).unwrap_or_default();
            let value = match (kind.as_str(), v.as_str()) {
                (_, "") => Value::Null,
                ("bool", x) => json!(x == "1"),
                (_, x) => x.parse::<i64>().map(|n| json!(n)).unwrap_or(Value::Null),
            };
            self.set_value(id, value, cx).detach();
        } else if key.starts_with("cap:") {
            self.on_capture(key, &v, cx);
        } else if key.starts_with("mic:") {
            self.on_mic(key, &v, cx);
        }
    }

    fn on_capture(&mut self, key: &str, v: &str, cx: &mut Context<Self>) {
        let Some(cat) = self.data.as_ref().and_then(|d| d.capture.clone()) else { return };
        let Some(p) = camera_pick(&cat) else { return };
        let keep_fps = p.rate.map(|r| r.fps).unwrap_or(SAFE_FPS);
        let go = |d: &CaptureDevice, f: Option<&CaptureFormat>, fps: f64| {
            f.map(|f| json!({"op": "capture", "device": d.id, "width": f.width, "height": f.height, "fps": fps}))
        };
        let req = match key {
            "cap:camera" => cat.devices.iter().find(|d| d.id == v).and_then(|d| {
                let f = format_for_camera(d, p.format.map(|f| (f.width, f.height)));
                f.and_then(|f| go(d, Some(f), keep_rate(f, keep_fps)))
            }),
            "cap:size" => p.formats.iter().find(|f| format!("{}x{}", f.width, f.height) == v).and_then(|f| go(p.device, Some(f), keep_rate(f, keep_fps))),
            "cap:fps" => v.parse::<f64>().ok().and_then(|fps| go(p.device, p.format, fps)),
            _ => None,
        };
        if let Some(req) = req {
            self.send(req, cx);
        }
    }

    fn on_mic(&mut self, key: &str, v: &str, cx: &mut Context<Self>) {
        let Some(data) = self.data.clone() else { return };
        let p = mic_pick(&data);
        let set = |id: &str, value: Value| json!({"op": "set", "id": id, "value": value});
        match key {
            // a data source and pattern belong to one port: cleared before switching ports
            "mic:port" => {
                let mut reqs = Vec::new();
                if p.source_id.is_some() {
                    reqs.push(set("in.dataSource", Value::Null));
                }
                if p.pattern.is_some() {
                    reqs.push(set("in.polarPattern", Value::Null));
                }
                reqs.push(set("in.port", if v.is_empty() { Value::Null } else { json!(v) }));
                self.chain(reqs, cx);
            }
            "mic:source" => {
                let sources = p.port.map(|p| p.data_sources.clone()).unwrap_or_default();
                let next = sources.iter().find(|d| d.id.to_string() == v);
                let mut reqs = Vec::new();
                if let Some(pat) = p.pattern {
                    let name = POLAR.get(pat as usize).copied().unwrap_or("");
                    if !next.is_some_and(|n| n.patterns.iter().any(|x| x == name)) {
                        reqs.push(set("in.polarPattern", Value::Null));
                    }
                }
                reqs.push(set("in.dataSource", v.parse::<i64>().map(|n| json!(n)).unwrap_or(Value::Null)));
                self.chain(reqs, cx);
            }
            "mic:pattern" => self.send(set("in.polarPattern", v.parse::<i64>().map(|n| json!(n)).unwrap_or(Value::Null)), cx),
            "mic:channels" => self.send(set("fmt.channels", if v == "1" { Value::Null } else { v.parse::<i64>().map(|n| json!(n)).unwrap_or(Value::Null) }), cx),
            "mic:format" => self.send(set("fmt.sampleFormat", if v == "0" { Value::Null } else { v.parse::<i64>().map(|n| json!(n)).unwrap_or(Value::Null) }), cx),
            _ => {}
        }
    }

    fn on_field(&mut self, key: &str, v: SharedString, cx: &mut Context<Self>) {
        let text = v.trim().to_string();
        if let Some(k) = key.strip_prefix("pc:") {
            let Ok(n) = text.parse::<f64>() else { return };
            let scale = match find_pc_row(self.kind, k).map(|r| &r.ctl) {
                Some(Ctl::Field { scale, .. }) => *scale,
                _ => 1.,
            };
            let value = if scale != 1. { json!((n * scale).round() as i64) } else { json!(n) };
            self.pc.update(cx, |pc, cx| pc.set(k, value, cx));
        } else if let Some(id) = key.strip_prefix("set:") {
            let kind = self.setting(id).map(|s| s.kind.clone()).unwrap_or_default();
            let value = if text.is_empty() {
                Value::Null
            } else if matches!(kind.as_str(), "int" | "double") {
                text.parse::<f64>().map(|n| if kind == "int" { json!(n as i64) } else { json!(n) }).unwrap_or(Value::Null)
            } else {
                json!(text)
            };
            self.set_value(id, value, cx).detach();
        }
    }

    fn on_switch(&mut self, key: &str, on: bool, cx: &mut Context<Self>) {
        if key == "dev" {
            self.set_dev(on, cx);
        } else if key == "changed" {
            self.only_changed = on;
            cx.notify();
        } else if let Some(k) = key.strip_prefix("pc:") {
            self.pc.update(cx, |pc, cx| pc.set(k, json!(on), cx));
        } else if let Some(k) = key.strip_prefix("row:") {
            let Some(row) = self.data.as_ref().and_then(|d| d.rows.iter().find(|r| r.key == k)) else { return };
            let want = if on { "On" } else { "Off" };
            if let Some(i) = row.options.iter().position(|o| o.title == want) {
                self.send(json!({"op": "row", "key": k, "option": i}), cx);
            }
        }
    }

    fn on_slider(&mut self, key: &str, e: SliderEvent, cx: &mut Context<Self>) {
        let (v, commit) = match e {
            SliderEvent::Input(v) => (v, false),
            SliderEvent::Commit(v) => (v, true),
        };
        if key == "torch" {
            let level = torch_level(v);
            // steps while dragging get a light answer; the release refreshes the whole window
            self.follow("torch".into(), level, json!({"op": "torch", "level": level}), !commit, cx);
            return;
        }
        let Some(id) = key.strip_prefix("sl:") else { return };
        let Some(s) = self.data.as_ref().and_then(|d| d.rows.iter().find_map(|r| r.slider.clone().filter(|s| s.id == id))) else { return };
        let (shown, value) = slider_send(v, s.neutral);
        let req = json!({"op": "set", "id": id, "value": value});
        if live_slider(id) {
            self.follow(id.to_string(), shown, req, !commit, cx);
        } else if commit {
            self.send(req, cx);
        }
    }

    fn setting(&self, id: &str) -> Option<&PhoneSetting> {
        self.data.as_ref()?.settings.as_ref()?.iter().find(|s| s.id == id)
    }

    // ---- kept controls ----

    fn select(&mut self, key: &str, choices: Vec<Choice>, value: &str, disabled: bool, custom: Option<SharedString>, cx: &mut Context<Self>) -> Entity<SelectState> {
        let k = SharedString::from(key.to_string());
        if let Some((e, c)) = self.ctl.selects.get(&k)
            && *c == custom
        {
            let e = e.clone();
            e.update(cx, |s, cx| {
                s.set_choices(choices, cx);
                s.set_value(value.to_string(), cx);
                s.set_disabled(disabled, cx);
            });
            return e;
        }
        let c2 = custom.clone();
        let e = cx.new(|cx| {
            let mut s = SelectState::new(choices, value.to_string(), cx);
            if let Some(c) = c2 {
                s = s.custom_label(c);
            }
            s.set_disabled(disabled, cx);
            s
        });
        let k2 = k.clone();
        self.ctl.subs.push(cx.subscribe(&e, move |this: &mut Self, _, SelectEvent::Change(v), cx| this.on_select(&k2, v.clone(), cx)));
        self.ctl.selects.insert(k, (e.clone(), custom));
        e
    }

    #[allow(clippy::too_many_arguments)]
    fn field(&mut self, key: &str, value: String, numeric: Option<(f64, f64, f64)>, unit: Option<SharedString>, wide: bool, disabled: bool, window: &mut Window, cx: &mut Context<Self>) -> Entity<TextFieldState> {
        let k = SharedString::from(key.to_string());
        // a field is made again only when its kind of input changes
        let shape = format!("{numeric:?}{unit:?}{wide}");
        if let Some((e, s)) = self.ctl.fields.get(&k)
            && *s == shape
        {
            let e = e.clone();
            e.update(cx, |f, cx| {
                f.set_value(value, window, cx);
                f.set_disabled(disabled, cx);
            });
            return e;
        }
        let e = cx.new(|cx| {
            let mut f = match numeric {
                Some((min, max, step)) => TextFieldState::numeric(value, min, max, step, window, cx),
                None => TextFieldState::new(value, window, cx),
            };
            if let Some(u) = unit {
                f = f.unit(u);
            }
            if wide {
                f = f.wide();
            }
            f.set_disabled(disabled, cx);
            f
        });
        let k2 = k.clone();
        self.ctl.subs.push(cx.subscribe(&e, move |this: &mut Self, _, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Commit(v) = ev {
                this.on_field(&k2, v.clone(), cx);
            }
        }));
        self.ctl.fields.insert(k, (e.clone(), shape));
        e
    }

    #[allow(clippy::too_many_arguments)]
    fn slider(&mut self, key: &str, range: (f64, f64, f64), value: f64, auto: bool, fmt: fn(&str, f64, bool) -> SharedString, disabled: bool, cx: &mut Context<Self>) -> Entity<SliderState> {
        let k = SharedString::from(key.to_string());
        if let Some((e, r, flag)) = self.ctl.sliders.get(&k)
            && *r == range
        {
            flag.set(auto);
            let e = e.clone();
            e.update(cx, |s, cx| {
                s.set_value(value, cx);
                s.set_disabled(disabled, cx);
                // the text may change with `auto` alone
                cx.notify();
            });
            return e;
        }
        let flag = Rc::new(Cell::new(auto));
        let (f2, id) = (flag.clone(), key.strip_prefix("sl:").unwrap_or(key).to_string());
        let e = cx.new(|cx| {
            let mut s = SliderState::new(range.0, range.1, range.2, value, move |v| fmt(&id, v, f2.get()), cx);
            s.set_disabled(disabled, cx);
            s
        });
        let k2 = k.clone();
        self.ctl.subs.push(cx.subscribe(&e, move |this: &mut Self, _, ev: &SliderEvent, cx| this.on_slider(&k2, *ev, cx)));
        self.ctl.sliders.insert(k, (e.clone(), range, flag));
        e
    }

    fn switch(&self, key: &'static str, id: impl Into<ElementId>, on: bool, disabled: bool, cx: &mut Context<Self>) -> Switch {
        let key: SharedString = key.into();
        Switch::new(id, on).disabled(disabled).on_change(cx.listener(move |this, on: &bool, _, cx| this.on_switch(&key, *on, cx)))
    }

    fn switch_dyn(&self, key: String, on: bool, disabled: bool, cx: &mut Context<Self>) -> Switch {
        let id = ElementId::Name(SharedString::from(format!("sw-{key}")));
        Switch::new(id, on).disabled(disabled).on_change(cx.listener(move |this, on: &bool, _, cx| this.on_switch(&key, *on, cx)))
    }
}

/// The children of the list, and whether the next one is its first.
struct Out {
    items: Vec<AnyElement>,
    first: bool,
    scale: f32,
    dark: bool,
    ios: IosColors,
}

impl Out {
    fn push(&mut self, e: impl IntoElement) {
        self.items.push(e.into_any_element());
        self.first = false;
    }

    fn group(&mut self, title: Option<SharedString>, footer: Option<AnyElement>, rows: Vec<AnyElement>) {
        let g = group(title, footer, rows, self.first, self.scale, self.dark, &self.ios);
        self.push(g);
    }

    fn row(&self, r: Row) -> AnyElement {
        r.into_div(&self.ios).into_any_element()
    }
}

impl SettingsPane {
    fn render_pc_rows(&mut self, out: &mut Out, settings: &Value, rows: &'static [PcRow], window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut list = Vec::new();
        for r in rows {
            let key = format!("pc:{}", r.key);
            let control = match &r.ctl {
                Ctl::Select(choices) => {
                    let choices = choices.iter().map(|(v, l)| Choice::new(*v, t(l))).collect();
                    let value = if r.key == "opus_frame_ms" { num(s_num(settings, r.key)) } else { s_str(settings, r.key).to_string() };
                    self.select(&key, choices, &value, false, None, cx).into_any_element()
                }
                Ctl::Raw(choices) => {
                    let choices = choices.iter().map(|v| Choice::new(*v, *v)).collect();
                    self.select(&key, choices, s_str(settings, r.key), false, None, cx).into_any_element()
                }
                Ctl::Switch => self.switch_dyn(key.clone(), s_bool(settings, r.key), false, cx).into_any_element(),
                Ctl::Field { min, max, step, unit, scale } => {
                    let v = num(s_num(settings, r.key) / scale);
                    self.field(&key, v, Some((*min, *max, *step)), unit.map(t), false, false, window, cx).into_any_element()
                }
            };
            let mut row = Row::new(t(r.label)).control(control);
            if let Some(d) = r.detail {
                row = row.detail(t(d));
            }
            list.push(out.row(row));
        }
        list
    }

    fn row_control(&mut self, out: &Out, row: &PhoneRow, data: &PhoneData, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let _ = window;
        let ios = &out.ios;
        let busy = self.busy;
        let warn = row.warn_any();
        let label_warn = |r: Row| if warn { r.label_extra(warn_icon(SharedString::from(format!("warn-{}", row.key)), ios)) } else { r };
        // an older phone app sends no torch state: its Off, On and Auto choice below
        if let Some(torch) = &row.torch {
            let why = if !torch.chosen {
                t("settings.torch.chooseCamera")
            } else if !torch.has {
                t("settings.torch.noFlashlight")
            } else if !torch.available {
                t("settings.torch.unavailable")
            } else {
                SharedString::default()
            };
            // iOS can switch it off when hot while the setting stays on
            let dark = data.running && torch.level > 0. && torch.available && !torch.active && torch.error.is_none();
            let detail = torch
                .error
                .clone()
                .map(SharedString::from)
                .or_else(|| dark.then(|| t("settings.torch.dark")))
                .map(|d| div().text_color(ios.red).child(d).into_any_element());
            let value = if torch.has { self.wants.get("torch").copied().unwrap_or(torch.level) } else { 0. };
            let slider = self.slider("torch", (0., 1., 0.01), value, false, |_, v, _| torch_text(v), busy || !why.is_empty(), cx);
            let tip = div().id("torch-tip").w_full().flex().tip(why).child(slider);
            return out.row(Row::new(row.title.clone()).detail_opt(detail).control(tip).stacked());
        }
        if let Some(s) = &row.slider {
            let value = self.wants.get(&s.id).copied().or(s.value).unwrap_or(s.neutral);
            let key = format!("sl:{}", s.id);
            let slider = self.slider(&key, (s.min, s.max, s.step), value, s.value.is_none(), slider_text, busy, cx);
            return out.row(label_warn(Row::new(row.title.clone())).control(slider).stacked());
        }
        if row.toggle {
            let on = row.options.iter().position(|o| o.title == "On").map(|i| i as i64);
            let sw = self.switch_dyn(format!("row:{}", row.key), on == Some(row.current), busy, cx);
            return out.row(label_warn(Row::new(row.title.clone())).control(sw));
        }
        let choices = row.options.iter().enumerate().map(|(i, o)| {
            let c = Choice::new(i.to_string(), o.title.clone());
            if o.risk.is_some() { c.warn() } else { c }
        });
        let sel = self.select(&format!("row:{}", row.key), choices.collect(), &row.current.to_string(), busy, None, cx);
        out.row(label_warn(Row::new(row.title.clone())).control(sel))
    }

    fn render_camera_picker(&mut self, out: &mut Out, data: &PhoneData, window: &mut Window, cx: &mut Context<Self>) {
        let title = Some(t("settings.lens.title"));
        let mirror = data.rows.iter().find(|r| r.key == MIRROR_KEY).cloned();
        let mut rows = Vec::new();
        let Some(cat) = data.capture.clone() else {
            rows.push(out.row(Row::new(t("settings.lens.cameraResolutionRate")).detail(t("settings.updateApp"))));
            if let Some(m) = &mirror {
                rows.push(self.row_control(out, m, data, window, cx));
            }
            out.group(title, None, rows);
            return;
        };
        let Some(p) = camera_pick(&cat) else {
            rows.push(out.row(Row::new(t("settings.lens.noCameras")).detail(t("settings.lens.noCamerasDetail"))));
            if let Some(m) = &mirror {
                rows.push(self.row_control(out, m, data, window, cx));
            }
            out.group(title, None, rows);
            return;
        };
        let cur = cat.current.as_ref();
        let busy = self.busy;
        let labels = camera_labels(&cat.devices);
        let cameras = cat.devices.iter().zip(labels).map(|(d, l)| Choice::new(d.id.clone(), l)).collect();
        let sizes = p.formats.iter().map(|f| Choice::new(format!("{}x{}", f.width, f.height), tf("settings.lens.size", &[("width", &f.width), ("height", &f.height)]))).collect();
        let fps: Vec<Choice> = p
            .rates
            .iter()
            .map(|r| {
                let label = if r.failed.is_some() { tf("settings.lens.fpsFailed", &[("rate", &r.label)]) } else { tf("settings.lens.fps", &[("rate", &r.label)]) };
                let c = Choice::new(num(r.fps), label);
                if risky(r) || r.failed.is_some() { c.warn() } else { c }
            })
            .collect();
        let size_value = match (cur, p.format) {
            (Some(c), Some(f)) if same_size(f, c.width, c.height) => format!("{}x{}", f.width, f.height),
            _ => String::new(),
        };
        let fps_custom = match cur {
            Some(c) => tf("settings.lens.fps", &[("rate", &num(round2(c.fps)))]),
            None => t("settings.notChosen"),
        };
        let device_id = p.device.id.clone();
        let rate = p.rate.cloned();
        let (no_formats, no_rates) = (p.formats.is_empty(), p.rates.is_empty());

        let cam = self.select("cap:camera", cameras, if cur.is_some() { &device_id } else { "" }, busy, Some(t("settings.notChosen")), cx);
        rows.push(out.row(Row::new(t("settings.lens.camera")).detail(t("settings.lens.cameraDetail")).control(cam)));
        let res = self.select("cap:size", sizes, &size_value, busy || no_formats, Some(t("settings.notChosen")), cx);
        rows.push(out.row(Row::new(t("settings.lens.resolution")).control(res)));
        let rate_value = rate.as_ref().map(|r| num(r.fps)).unwrap_or_default();
        let fr = self.select("cap:fps", fps, &rate_value, busy || no_rates, Some(fps_custom), cx);
        let mut fr_row = Row::new(t("settings.lens.frameRate")).control(fr);
        if rate.as_ref().is_some_and(risky) {
            fr_row = fr_row.label_extra(warn_icon("warn-fps", &out.ios));
        }
        rows.push(out.row(fr_row));
        if let Some(m) = &mirror {
            rows.push(self.row_control(out, m, data, window, cx));
        }
        let mut footer = t("settings.lens.footer").to_string();
        if !data.running {
            footer.push_str(&t("settings.lens.footerNotRunning"));
        }
        if let Some(reason) = rate.as_ref().and_then(|r| r.failed.clone()) {
            footer.push_str(&tf("settings.lens.footerFailed", &[("reason", &reason)]));
        }
        out.group(title, Some(list::foot(footer)), rows);
    }

    fn render_mic_picker(&mut self, out: &mut Out, data: &PhoneData, window: &mut Window, cx: &mut Context<Self>) {
        let p = mic_pick(data);
        let busy = self.busy;
        let mut rows = Vec::new();
        let auto = || Choice::new("", t("settings.automatic"));
        if let Some(inputs) = &data.inputs {
            let mut ports = vec![auto()];
            ports.extend(inputs.ports.iter().map(|x| Choice::new(x.id.clone(), x.name.clone())));
            let sel = self.select("mic:port", ports, p.port_id.as_deref().unwrap_or(""), busy, None, cx);
            rows.push(out.row(Row::new(t("settings.micPicker.microphone")).detail(t("settings.micPicker.microphoneDetail")).control(sel)));
            let sources = p.port.map(|x| x.data_sources.clone()).unwrap_or_default();
            if !sources.is_empty() {
                let mut ch = vec![auto()];
                ch.extend(sources.iter().map(|d| Choice::new(d.id.to_string(), source_label(&d.name, &d.location))));
                let value = p.source_id.map(|i| i.to_string()).unwrap_or_default();
                let sel = self.select("mic:source", ch, &value, busy, None, cx);
                rows.push(out.row(Row::new(t("settings.micPicker.position")).detail(t("settings.micPicker.positionDetail")).control(sel)));
            }
            if !p.patterns.is_empty() {
                let mut ch = vec![auto()];
                ch.extend(p.patterns.iter().map(|i| Choice::new(i.to_string(), polar_label(*i))));
                let value = p.pattern.map(|i| i.to_string()).unwrap_or_default();
                let sel = self.select("mic:pattern", ch, &value, busy, None, cx);
                rows.push(out.row(Row::new(t("settings.micPicker.pattern")).detail(t("settings.micPicker.patternDetail")).control(sel)));
            }
        } else {
            rows.push(out.row(Row::new(t("settings.micPicker.micPositionPattern")).detail(t("settings.updateApp"))));
        }
        for key in ["gain", "sampleRate"] {
            if let Some(r) = data.rows.iter().find(|r| r.key == key) {
                rows.push(self.row_control(out, r, data, window, cx));
            }
        }
        if data.values.is_some() {
            let max = 8u32.min(2u32.max(p.port.map(|x| x.channels).unwrap_or(2)).max(p.channels));
            let ch = (1..=max).map(|n| Choice::new(n.to_string(), channels_label(n))).collect();
            let sel = self.select("mic:channels", ch, &p.channels.to_string(), busy, None, cx);
            rows.push(out.row(Row::new(t("settings.micPicker.channels")).control(sel)));
            if self.dev {
                let ch = (0..4).map(|i| Choice::new(i.to_string(), sample_format_label(i))).collect();
                let sel = self.select("mic:format", ch, &p.sample_format.to_string(), busy, None, cx);
                rows.push(out.row(Row::new(t("settings.micPicker.sampleFormat")).control(sel)));
            }
        } else {
            let label = if self.dev { t("settings.micPicker.channelsAndFormat") } else { t("settings.micPicker.channels") };
            rows.push(out.row(Row::new(label).detail(t("settings.updateApp"))));
        }
        let mut footer = t("settings.micPicker.footer").to_string();
        if let Some(g) = data.inputs.as_ref().and_then(|i| i.granted.as_ref()) {
            let channels = channels_label(g.channels).to_lowercase();
            footer.push_str(&tf("settings.micPicker.footerGranted", &[("rate", &num(g.sample_rate / 1000.)), ("channels", &channels)]));
        }
        out.group(Some(t("settings.micPicker.title")), Some(list::foot(footer)), rows);
    }

    fn render_phone_rows(&mut self, out: &mut Out, data: &PhoneData, sections: &[&str], exclude: &[&str], window: &mut Window, cx: &mut Context<Self>) {
        let rows: Vec<&PhoneRow> = data.rows.iter().filter(|r| !NEVER.contains(&r.key.as_str()) && !exclude.contains(&r.key.as_str())).collect();
        for sec in sections {
            let list: Vec<&PhoneRow> = rows.iter().copied().filter(|r| r.section == *sec).collect();
            if list.is_empty() {
                continue;
            }
            let els = list.iter().map(|r| self.row_control(out, r, data, window, cx)).collect();
            out.group(Some(SharedString::from(sec.to_string())), section_footer(sec).map(list::foot), els);
        }
        let failed: Vec<(String, String)> = rows.iter().flat_map(|r| r.failed.iter().map(|f| (r.title.clone(), f.clone()))).collect();
        if !failed.is_empty() {
            let els = failed
                .into_iter()
                .enumerate()
                .map(|(i, (title, text))| {
                    let id = text.split(':').next().unwrap_or("").to_string();
                    let b = list::av_btn(("av-clear", i), t("settings.clear"), false, false, &out.ios, cx.listener(move |this, _, _, cx| this.send(json!({"op": "clearFailure", "id": id}), cx)));
                    out.row(Row::new(title).detail(text).control(b))
                })
                .collect();
            out.group(Some(t("settings.turnedOffAfterFailure")), None, els);
        }
    }

    fn setting_control(&mut self, s: &PhoneSetting, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let disabled = self.busy || s.read_only;
        let key = format!("set:{}", s.id);
        match s.kind.as_str() {
            "bool" => {
                let default = match &s.shipped {
                    Value::Null => t("settings.notSet"),
                    v if v.as_bool() == Some(true) => t("settings.defaultOn"),
                    _ => t("settings.defaultOff"),
                };
                let value = match &s.value {
                    Value::Null => "",
                    v if v.as_bool() == Some(true) => "1",
                    _ => "0",
                };
                let ch = vec![Choice::new("", default), Choice::new("1", t("settings.on")), Choice::new("0", t("settings.off"))];
                self.select(&key, ch, value, disabled, None, cx).into_any_element()
            }
            "choice" => {
                let mut ch = vec![Choice::new("", t("settings.notSet"))];
                ch.extend(s.choices.iter().flatten().enumerate().map(|(i, c)| Choice::new(i.to_string(), c.clone())));
                let value = if s.value.is_null() { String::new() } else { show_value(&s.value) };
                self.select(&key, ch, &value, disabled, None, cx).into_any_element()
            }
            "int" | "double" => {
                // the arrows step by 1 for both kinds
                let range = (s.min.unwrap_or(f64::MIN), s.max.unwrap_or(f64::MAX), 1.);
                self.field(&key, show_value(&s.value), Some(range), s.unit.clone().map(SharedString::from), false, disabled, window, cx).into_any_element()
            }
            _ => self.field(&key, show_value(&s.value), None, None, true, disabled, window, cx).into_any_element(),
        }
    }

    fn render_all_settings(&mut self, out: &mut Out, data: &PhoneData, window: &mut Window, cx: &mut Context<Self>) {
        let Some(all) = data.settings.as_ref() else { return };
        let ios = out.ios.clone();
        let cam = self.kind == AvKind::Camera;
        out.push(
            div()
                .mt(px(40.))
                .px(px(20.))
                .text_size(px(22.))
                .line_height(px(28.))
                .font_weight(FontWeight::BOLD)
                .child(if cam { t("camera.allSettings") } else { t("mic.allSettings") }),
        );
        // the placeholder carries the count: made again when it changes
        if self.search.as_ref().is_none_or(|(_, n)| *n != all.len()) {
            let count = all.len();
            let placeholder = if cam { tf("settings.searchCameraCount", &[("count", &count)]) } else { tf("settings.searchMicrophoneCount", &[("count", &count)]) };
            let label = if cam { t("settings.searchCamera") } else { t("settings.searchMicrophone") };
            let e = cx.new(|cx| SearchFieldState::new(placeholder, label, window, cx));
            self.ctl.subs.push(cx.subscribe(&e, |this: &mut Self, _, ev: &TextFieldEvent, cx| {
                if let TextFieldEvent::Change(v) = ev {
                    this.query = v.clone();
                    cx.notify();
                }
            }));
            self.search = Some((e, count));
            self.query = SharedString::default();
        }
        let search = self.search.as_ref().map(|(e, _)| e.clone());
        let changed = self.switch("changed", "av-changed-only", self.only_changed, false, cx);
        out.push(
            div()
                .mt(px(12.))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(16.))
                .gap_y(px(12.))
                .min_w_0()
                .child(div().flex_grow(1.).flex_basis(px(200.)).min_w_0().flex().children(search))
                .child(div().flex().items_center().gap(px(10.)).text_size(px(15.)).text_color(ios.label2).whitespace_nowrap().child(t("settings.changedOnly")).child(changed)),
        );
        let groups = filter_groups(all, &self.query, self.only_changed);
        if groups.is_empty() {
            out.push(list::note(t("settings.noMatch"), ios.label2, false));
            return;
        }
        let groups: Vec<(String, Vec<PhoneSetting>)> = groups.into_iter().map(|(g, l)| (g.to_string(), l.into_iter().cloned().collect())).collect();
        for (g, list) in groups {
            let mut rows = Vec::new();
            for s in &list {
                let control = self.setting_control(s, window, cx);
                let mut row = Row::new(s.title.clone()).control(control).detail_el(setting_detail(s, &ios));
                if s.risky {
                    row = row.label_extra(warn_icon(SharedString::from(format!("warn-{}", s.id)), &ios));
                }
                if s.explicit {
                    row = row.label_extra(changed_dot(SharedString::from(format!("dot-{}", s.id)), &ios));
                }
                rows.push(out.row(row));
            }
            out.group(Some(g.into()), None, rows);
        }
    }
}

/// `<code>{id}</code>, {scope}. {info}` with the status in red.
fn setting_detail(s: &PhoneSetting, ios: &IosColors) -> StyledText {
    let mut text = s.id.clone();
    let id_len = text.len();
    text.push_str(", ");
    text.push_str(&s.scope);
    if !s.info.is_empty() {
        text.push_str(". ");
        text.push_str(&s.info);
    }
    let plain_end = text.len();
    if let Some(st) = &s.status {
        text.push_str(". ");
        text.push_str(st);
    }
    let run = |len: usize, family: &'static str, color: Hsla| TextRun { len, font: font(family), color, background_color: None, underline: None, strikethrough: None };
    let mut runs = vec![run(id_len, fonts::MONO, ios.label2), run(plain_end - id_len, fonts::TEXT, ios.label2)];
    if text.len() > plain_end {
        runs.push(run(text.len() - plain_end, fonts::TEXT, ios.red));
    }
    StyledText::new(text).with_runs(runs)
}

impl Render for SettingsPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let th = theme::theme(cx);
        let ios = th.ios.clone();
        let dark = th.dark;
        let mut out = Out { items: Vec::new(), first: true, scale: window.scale_factor(), dark, ios: ios.clone() };
        let data = self.data.clone();
        let cam = self.kind == AvKind::Camera;
        let busy = self.busy;
        let (pc_settings, pc_error) = {
            let pc = self.pc.read(cx);
            (pc.settings.clone(), pc.error.clone())
        };

        if let Some(e) = pc_error {
            out.push(list::note(e, ios.red, true));
        }
        if let Some(e) = self.error.clone() {
            let b = list::av_btn("av-phone-retry", t("common.tryAgain"), false, busy, &ios, cx.listener(|this, _, _, cx| this.refresh(cx)));
            let row = out.row(Row::new(e).control(b));
            out.group(Some(t("settings.iphone")), None, vec![row]);
        }
        if data.is_none() && self.error.is_none() {
            out.push(list::note(if cam { t("camera.reading") } else { t("mic.reading") }, ios.label2, false));
        }
        if let Some(d) = &data {
            if cam {
                self.render_camera_picker(&mut out, d, window, cx);
                // Mirror sits with the lens and format; the rest of Video, and App, are developer settings
                let sections: &[&str] = if self.dev { &["Video", "Camera", "App"] } else { &["Camera"] };
                self.render_phone_rows(&mut out, d, sections, &[MIRROR_KEY], window, cx);
            } else {
                self.render_mic_picker(&mut out, d, window, cx);
                let sections: &[&str] = if self.dev { &["Audio", "Microphone", "App"] } else { &["Microphone"] };
                self.render_phone_rows(&mut out, d, sections, &["sampleRate", "gain"], window, cx);
            }
        }

        let dev_switch = self.switch("dev", "av-dev", self.dev, false, cx);
        let dev_row = out.row(Row::new(t("settings.developerMode")).control(dev_switch));
        out.group(None, Some(list::foot(if cam { t("camera.devFooter") } else { t("mic.devFooter") })), vec![dev_row]);

        if self.dev
            && let Some(s) = &pc_settings
        {
            let rows = self.render_pc_rows(&mut out, s, pc_rows(self.kind, false), window, cx);
            out.group(Some(t("settings.onThisPc")), Some(list::foot(if cam { t("camera.pcFooter") } else { t("mic.pcFooter") })), rows);
            let rows = self.render_pc_rows(&mut out, s, pc_rows(self.kind, true), window, cx);
            out.group(Some(t("settings.onThisPcDeveloper")), Some(list::foot(if cam { t("camera.devPcFooter") } else { t("mic.devPcFooter") })), rows);
        }

        if self.dev
            && let Some(d) = &data
            && d.settings.is_some()
        {
            self.render_all_settings(&mut out, d, window, cx);
        }

        if data.is_some() {
            let (label, title, message) = if cam {
                (t("camera.reset.label"), t("camera.reset.title"), t("camera.reset.message"))
            } else {
                (t("mic.reset.label"), t("mic.reset.title"), t("mic.reset.message"))
            };
            let row = action_row("av-reset", label, true, busy, &ios, cx.listener(move |this, _, _, cx| {
                this.open_ask(Ask { title: title.clone(), message: message.clone(), go: AskGo::Reset, action: t("settings.reset") });
                cx.notify();
            }));
            out.group(None, None, vec![row.into_any_element()]);
        }

        // the alert takes focus when it opens, so Escape reaches it
        if self.ask.is_some() && !self.ask_focused {
            self.ask_focused = true;
            window.focus(&self.ask_focus, cx);
        }
        let modal = self.ask.as_ref().map(|a| {
            Modal::new("av-ask", &self.ask_focus)
                .look(ModalLook::Alert)
                .title(a.title.clone())
                .body(a.message.clone())
                .action(Button::new("av-ask-cancel", t("common.cancel")).look(Look::Alert).full_width().on_click(cx.listener(|this, _, _, cx| this.close_ask(false, cx))))
                .action(Button::new("av-ask-go", a.action.clone()).look(Look::AlertDestructive).full_width().on_click(cx.listener(|this, _, _, cx| this.close_ask(true, cx))))
                .on_close(cx.listener(|this, _, _, cx| this.close_ask(false, cx)))
        });

        let narrow = self.narrow;
        // `.av-settings > *`: at most 640 wide, centred
        let content = div()
            .w_full()
            .max_w(px(640.))
            .mx_auto()
            .text_color(ios.label)
            .flex()
            .flex_col()
            .children(out.items);
        let body = if narrow {
            div().w_full().bg(ios.grouped_bg).pb(px(32.)).px(px(16.)).child(content).into_any_element()
        } else {
            let bg = ios.grouped_bg;
            // scrollbar-gutter: stable, chromium's classic bar drawn in it once the list overflows
            let over = css::overflows(&self.scroll, window);
            let list = div().w_full().bg(bg).pb(px(32.)).pl(px(16.)).pr(px(12. + css::GUTTER)).child(content);
            div()
                .relative()
                .size_full()
                .child(div().id("av-settings").size_full().overflow_y_scroll().track_scroll(&self.scroll).child(list))
                // iOS 26 scroll edge: a sticky strip of the window colour across the content box
                .child(div().absolute().top_0().left(px(16.)).right(px(12. + css::GUTTER)).h(px(14.)).bg(linear_gradient(180., linear_color_stop(bg, 0.), linear_color_stop(bg.opacity(0.), 1.))))
                .when(over, |d| d.child(css::scrollbar(&self.scroll, ios.label3)))
                .into_any_element()
        };
        super::preview::lcd(window, !narrow, div().size_full().child(body).children(modal))
    }
}

#[cfg(test)]
mod tests {
    use super::{CAMERA_DEV, CAMERA_PC, Ctl, MIC_DEV, MIC_PC};

    #[test]
    fn every_table_key_is_in_en_json() {
        for r in [CAMERA_PC, CAMERA_DEV, MIC_PC, MIC_DEV].into_iter().flatten() {
            assert!(crate::i18n::has(r.label), "{}", r.label);
            if let Some(d) = r.detail {
                assert!(crate::i18n::has(d), "{d}");
            }
            match &r.ctl {
                Ctl::Select(c) => c.iter().for_each(|(_, l)| assert!(crate::i18n::has(l), "{l}")),
                Ctl::Field { unit: Some(u), .. } => assert!(crate::i18n::has(u), "{u}"),
                _ => {}
            }
        }
    }
}
