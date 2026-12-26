//! The data link's background Wi-Fi probe as a collapsible side strip with
//! the probe's live reducer. Its own entity: a probe step redraws
//! this strip only. Collapsed at every launch; opening it lasts until the window closes.

use std::collections::HashMap;

use gpui_kit::prelude::*;
use gpui_kit::*;
use serde_json::Value;

use crate::core::bus::{self, Sub};
use crate::core::store::{self, Store};
use crate::core::types::{DataLinkBatch, DataLinkStatus, LinkKind, TransportId, TransportInfo};
use crate::fonts;
use crate::i18n::{has, t, tf, tk};
use crate::theme::{self, metrics};
use crate::ui::css::{self, Css};
use crate::ui::tooltip::Tip;
use crate::ui::motion;

/// The strip's nominal width changed (0 hidden, 40 collapsed, 248 open; 208 under 760 wide).
pub struct WidthChanged(pub f32);

#[derive(Clone, Debug, Default, PartialEq)]
struct MethodSeen {
    id: String,
    set: String,
    method: String,
    ok: bool,
    tried: u32,
    na: u32,
    mbps: Option<f64>,
    /// queued, testing, done
    attempt: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    outcome: String,
    message: String,
    wifi: Vec<TransportId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct LiveProbe {
    via: Option<String>,
    phase: Option<String>,
    message: String,
    methods: HashMap<String, MethodSeen>,
    order: Vec<String>,
    started: Option<String>,
    result: Option<Outcome>,
    resumed: u64,
    cached: Option<(u64, u64)>,
    waiting: Option<String>,
    idle: bool,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn transports(v: &Value) -> Vec<TransportId> {
    v.get("wifi").cloned().and_then(|w| serde_json::from_value(w).ok()).unwrap_or_default()
}

/// A result that says the method has nothing to try here, not that it failed.
fn cannot_run(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    ["not available", "no candidate", "offered no candidate", "has no public", "needs entitlement", "not port-sequential", "neither nat is symmetric"].iter().any(|p| d.contains(p))
}

impl LiveProbe {
    fn method(&mut self, set: &str, method: &str, ok: bool, tried: u32) -> &mut MethodSeen {
        let id = format!("{set}:{method}");
        if !self.methods.contains_key(&id) {
            self.order.push(id.clone());
            self.methods.insert(id.clone(), MethodSeen { id: id.clone(), set: set.into(), method: method.into(), ok, tried, ..Default::default() });
        }
        self.methods.get_mut(&id).expect("inserted")
    }

    fn on_linkprobe(&mut self, p: &Value) {
        match s(p, "kind").as_str() {
            // "data_link" is a channel on the link in use: the run's own via names that link
            "transport" => {
                let via = s(p, "via");
                if via != "data_link" {
                    self.via = Some(via);
                }
            }
            "phase" => {
                self.phase = Some(s(p, "phase"));
                self.message = s(p, "message");
                self.idle = false;
            }
            // the session with the iPhone ended: its last phase no longer says what the run does
            "finished" => {
                self.phase = None;
                self.message = s(p, "message");
                self.idle = true;
            }
            "attempt" => {
                let st = s(p, "state");
                self.method(&s(p, "set"), &s(p, "method"), false, 0).attempt = Some(st);
            }
            "works" => self.method(&s(p, "set"), &s(p, "method"), true, 1).ok = true,
            "method" => {
                let status = s(p, "status");
                let na = status == "na" || (status != "ok" && p.get("detail").and_then(Value::as_str).is_some_and(cannot_run));
                let m = self.method(&s(p, "set"), &s(p, "method"), false, 0);
                m.ok |= status == "ok";
                m.tried += 1;
                m.na += na as u32;
            }
            "metrics" => {
                let met = p.get("metrics").cloned().unwrap_or(Value::Null);
                // the slower direction's goodput, else the legacy figure
                let g: Vec<f64> = ["ext", "ext_rev"].iter().filter_map(|k| met.get(k).and_then(|e| e.get("goodput_mbps")).and_then(Value::as_f64)).collect();
                let speed = if g.is_empty() { met.get("mbps").and_then(Value::as_f64) } else { g.into_iter().reduce(f64::min) };
                let m = self.method(&s(p, "set"), &s(p, "method"), true, 0);
                if speed.is_some() {
                    m.mbps = speed;
                }
            }
            _ => {}
        }
    }

    fn on_probe(&mut self, p: &Value) {
        match s(p, "step").as_str() {
            "started" => {
                *self = LiveProbe { started: Some(s(p, "via")), ..Default::default() };
            }
            "linkprobe" => {
                if let Some(lp) = p.get("progress") {
                    self.on_linkprobe(lp);
                }
            }
            // the same run goes on over another carrier: what it saw stays on screen
            "resumed" => {
                let via = s(p, "via");
                self.via = Some(via.clone());
                self.phase = None;
                self.resumed = p.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                if self.started.is_none() {
                    self.started = Some(via);
                }
            }
            "cached" => self.cached = Some((p.get("methods").and_then(Value::as_u64).unwrap_or(0), p.get("worked").and_then(Value::as_u64).unwrap_or(0))),
            "waiting" => {
                self.waiting = Some(s(p, "via"));
                self.phase = None;
                self.idle = true;
            }
            // a finish without its start (the window opened late) still shows
            "finished" => self.result = Some(Outcome { outcome: s(p, "outcome"), message: s(p, "message"), wifi: transports(p) }),
            // a run's end that did not finish stays as its result; a skip with no run going never
            // replaces a shown result
            "skipped" => {
                if self.started.is_some() && self.result.is_none() {
                    self.result = Some(Outcome { outcome: "failed".into(), message: s(p, "reason"), wifi: Vec::new() });
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Measured,
    Speed,
    Works,
    Testing,
    Queued,
    Failed,
    Off,
}

impl Stage {
    fn key(self) -> &'static str {
        match self {
            Stage::Measured => "measured",
            Stage::Speed => "speed",
            Stage::Works => "works",
            Stage::Testing => "testing",
            Stage::Queued => "queued",
            Stage::Failed => "failed",
            Stage::Off => "off",
        }
    }

    const ORDER: [Stage; 7] = [Stage::Measured, Stage::Speed, Stage::Works, Stage::Testing, Stage::Queued, Stage::Failed, Stage::Off];
}

fn stage_of(m: &MethodSeen, info: Option<&TransportInfo>) -> (Stage, Option<f64>) {
    if m.ok {
        if info.is_some_and(|i| i.testing) {
            return (Stage::Speed, None);
        }
        if info.is_some_and(|i| i.listed == Some(false)) {
            return (Stage::Failed, None);
        }
        let mbps = info.and_then(|i| i.mbps).or(m.mbps);
        if mbps.is_some() && (info.is_some_and(|i| i.measured || i.cached == Some(true)) || m.mbps.is_some()) {
            return (Stage::Measured, mbps);
        }
        return (Stage::Works, None);
    }
    match m.attempt.as_deref() {
        Some("testing") => (Stage::Testing, None),
        Some("queued") => (Stage::Queued, None),
        // every answer said it has nothing to try here
        _ if m.tried > 0 && m.na >= m.tried => (Stage::Off, None),
        _ => (Stage::Failed, None),
    }
}

fn mbps_short(v: f64) -> SharedString {
    let n = if v >= 100. { format!("{}", v.round() as i64) } else { format!("{v:.1}") };
    tf("common.mbps", &[("n", &n)])
}

fn method_label(method: &str) -> SharedString {
    // linkprobe ids are kebab case, en.json keys camel case
    let mut camel = String::new();
    let mut up = false;
    for c in method.chars() {
        if c == '-' {
            up = true;
        } else if up {
            camel.extend(c.to_uppercase());
            up = false;
        } else {
            camel.push(c);
        }
    }
    let k = format!("probe.method.{camel}");
    if has(&k) { tk(&k) } else { SharedString::from(method.to_string()) }
}

/// "Wi-Fi (same network, Bonjour)".
fn wifi_method_name(set: &str, method: &str) -> SharedString {
    let where_ = match set {
        "diff" => t("probe.where.diff"),
        "same" => t("probe.where.same"),
        other => SharedString::from(other.to_string()),
    };
    let how = method_label(method);
    if where_.is_empty() { tf("probe.wifiMethodBare", &[("how", &how)]) } else { tf("probe.wifiMethod", &[("where", &where_), ("how", &how)]) }
}

fn link_name(id: Option<&TransportId>) -> SharedString {
    let Some(id) = id else { return t("probe.link.none") };
    match id.kind {
        LinkKind::Wired => t("probe.link.cable"),
        LinkKind::Bluetooth => t("probe.link.bluetooth"),
        LinkKind::Wifi => match id.name.as_deref() {
            None | Some("") => t("probe.link.wifi"),
            Some(n) => match n.split_once(':') {
                Some((set, m)) if !set.is_empty() => wifi_method_name(set, m),
                _ => wifi_method_name("", n),
            },
        },
    }
}

fn via_text(v: &str) -> SharedString {
    match v {
        "wired" | "cable" => t("probe.via.cable"),
        "bluetooth" => t("probe.via.bluetooth"),
        "wifi" => t("probe.via.wifi"),
        "data_link" => t("probe.via.dataLink"),
        other => SharedString::from(other.to_string()),
    }
}

pub struct ProbePanel {
    collapsed: bool,
    live: LiveProbe,
    width: f32,
    rail_key: (bool, bool),
    /// the turned label, normal and hovered, and its height; rebuilt when the text or theme changes
    rail_label: Option<(SharedString, Hsla, std::sync::Arc<Image>, std::sync::Arc<Image>, f32)>,
    _subs: Vec<Sub>,
    _obs: Subscription,
}

impl EventEmitter<WidthChanged> for ProbePanel {}

impl ProbePanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let e = cx.entity();
        let subs = vec![bus::on_entity(&e, "datalink://batch", |this: &mut Self, b: DataLinkBatch, cx| {
            let before = this.live.clone();
            for ev in &b.events {
                if ev.get("kind").and_then(Value::as_str) == Some("probe")
                    && let Some(p) = ev.get("progress")
                {
                    this.live.on_probe(p);
                }
            }
            if this.live != before {
                this.changed(cx);
            }
        })];
        let obs = cx.observe(&store::get(cx), |this: &mut Self, _, cx| this.changed(cx));
        ProbePanel { collapsed: true, live: LiveProbe::default(), width: 0., rail_key: (false, false), rail_label: None, _subs: subs, _obs: obs }
    }

    /// A run from before this window opened, finished or cut short.
    fn earlier(&self, status: Option<&DataLinkStatus>) -> Option<Outcome> {
        if self.live.started.is_some() {
            return None;
        }
        let st = status?;
        let last = st.last_probe.as_ref()?;
        match s(last, "step").as_str() {
            "finished" => Some(Outcome { outcome: s(last, "outcome"), message: s(last, "message"), wifi: transports(last) }),
            "skipped" if st.probe_done == Some(true) => Some(Outcome { outcome: "failed".into(), message: s(last, "reason"), wifi: Vec::new() }),
            _ => None,
        }
    }

    fn waiting(&self, status: Option<&DataLinkStatus>) -> Option<String> {
        if status.is_some_and(|s| s.probe_waiting == Some(true)) { self.live.waiting.clone() } else { None }
    }

    fn shows(&self, status: Option<&DataLinkStatus>) -> bool {
        self.live.started.is_some() || self.earlier(status).is_some() || self.waiting(status).is_some()
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        let st = store::get(cx);
        let link = st.read(cx).link.as_ref();
        let shows = self.shows(link);
        let running = link.is_some_and(|s| s.probe_running) && self.live.result.is_none();
        let w = if !shows { 0. } else if self.collapsed { 40. } else { 248. };
        if w != self.width {
            self.width = w;
            cx.emit(WidthChanged(w));
        }
        // the collapsed rail reads two flags; only the open panel reads everything
        let rail = (shows, running);
        if !self.collapsed || rail != self.rail_key {
            self.rail_key = rail;
            cx.notify();
        }
    }

    /// Opens the panel (screenshots).
    pub fn open(&mut self, cx: &mut Context<Self>) {
        self.collapsed = false;
        self.changed(cx);
        cx.notify();
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        self.collapsed = !self.collapsed;
        self.changed(cx);
        cx.notify();
    }

    fn rail(&mut self, running: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let a = theme::theme(cx).app.clone();
        let title = if running { t("probe.titleRunning") } else { t("probe.title") };
        let (fg, hover_fg, hover_bg) = (a.muted, a.fg, a.hover);
        let label = t("probe.rail");
        if self.rail_label.as_ref().is_none_or(|(l, c, ..)| *l != label || *c != fg) {
            let (normal, h) = turned_label(&label, fg, window);
            let (hovered, _) = turned_label(&label, hover_fg, window);
            self.rail_label = Some((label.clone(), fg, normal, hovered, h));
        }
        let (_, _, normal, hovered, h) = self.rail_label.clone().unwrap();
        // collapsing swaps the panel for the rail: its content fades in
        let fade = motion::appear(window, cx, "probe-rail-in", motion::dur::swap());
        div()
            .w(px(40.))
            .h_full()
            .flex_shrink_0()
            .py(px(12.))
            .flex()
            .flex_col()
            .items_center()
            .border_l_1()
            .border_color(a.line)
            .bg(a.surface)
            .child(
                div()
                    .id("probe-rail")
                    .group("probe-rail")
                    .opacity(fade)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .px(px(6.))
                    .py(px(8.))
                    .rounded(metrics::R_SM)
                    .text_color(fg)
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(cx)))
                    .child(pulse(running, &a))
                    // `writing-mode: vertical-rl` turned half round: the line box is 12 * 1.45 wide
                    .child(
                        div()
                            .relative()
                            .w(px(12. * 1.45))
                            .h(px(h))
                            .child(img(ImageSource::Image(normal)).absolute().top_0().left_0().w(px(LABEL_W)).h(px(h.ceil())).group_hover("probe-rail", |s| s.opacity(0.)))
                            .child(img(ImageSource::Image(hovered)).absolute().top_0().left_0().w(px(LABEL_W)).h(px(h.ceil())).opacity(0.).group_hover("probe-rail", |s| s.opacity(1.))),
                    )
                    .tip(tf("probe.showDetails", &[("title", &title)])),
            )
            .into_any_element()
    }
}

/// The turned label's image width; its baseline sits [`LABEL_BASE`] in from the left.
const LABEL_W: f32 = 17.;
const LABEL_BASE: f32 = 12.3;

/// `.probe-rail-label` (12 px 600, reading bottom to top) as an svg of SF Pro's glyph outlines,
/// placed by GPUI's own shaping; GPUI draws text level only. A hairline stroke stands in for the
/// hinting that fattens chromium's turned text. Returns the image and the text's length.
fn turned_label(text: &SharedString, color: Hsla, window: &Window) -> (std::sync::Arc<Image>, f32) {
    let size = 12.;
    let font = Font { weight: FontWeight::SEMIBOLD, ..gpui_kit::font(fonts::TEXT) };
    let run = TextRun { len: text.len(), font, color, background_color: None, underline: None, strikethrough: None };
    let line = window.text_system().shape_line(text.clone(), px(size), &[run], None);
    let adv = f32::from(line.width);
    let mut path = String::new();
    if let Some(face) = crate::assets::Assets::get("fonts/SF-Pro-Text-Semibold.otf").and_then(|b| ttf_parser::Face::parse(b, 0).ok()) {
        let k = size / face.units_per_em() as f32;
        for g in line.runs.iter().flat_map(|r| r.glyphs.iter()) {
            // turned a quarter: the baseline runs up the image, the glyph tops face left
            let mut o = Turned { out: &mut path, k, x0: LABEL_BASE, y0: adv - f32::from(g.position.x) };
            face.outline_glyph(ttf_parser::GlyphId(g.id.0 as u16), &mut o);
        }
    }
    let rgba: Rgba = color.into();
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}"><path d="{path}" fill="rgb({r},{g},{b})" fill-opacity="{a}" stroke="rgb({r},{g},{b})" stroke-opacity="{a}" stroke-width="0.35"/></svg>"#,
        w = LABEL_W,
        h = adv.ceil(),
        r = (rgba.r * 255.).round(),
        g = (rgba.g * 255.).round(),
        b = (rgba.b * 255.).round(),
        a = rgba.a,
    );
    (std::sync::Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())), adv)
}

/// Writes outline commands turned -90 degrees: font (x, y up) to image (x0 - y, y0 - x).
struct Turned<'a> {
    out: &'a mut String,
    k: f32,
    x0: f32,
    y0: f32,
}

impl Turned<'_> {
    fn p(&self, x: f32, y: f32) -> (f32, f32) {
        (self.x0 - y * self.k, self.y0 - x * self.k)
    }
}

impl ttf_parser::OutlineBuilder for Turned<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.p(x, y);
        self.out.push_str(&format!("M{a:.3} {b:.3}"));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.p(x, y);
        self.out.push_str(&format!("L{a:.3} {b:.3}"));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let ((a, b), (c, d)) = (self.p(x1, y1), self.p(x, y));
        self.out.push_str(&format!("Q{a:.3} {b:.3} {c:.3} {d:.3}"));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let ((a, b), (c, d), (e, f)) = (self.p(x1, y1), self.p(x2, y2), self.p(x, y));
        self.out.push_str(&format!("C{a:.3} {b:.3} {c:.3} {d:.3} {e:.3} {f:.3}"));
    }
    fn close(&mut self) {
        self.out.push('Z');
    }
}

fn pulse(on: bool, a: &theme::AppColors) -> Div {
    div().size(px(8.)).flex_shrink_0().rounded_full().bg(if on { a.tether_fill } else { a.muted.opacity(0.45) })
}

/// A method or link row (`.probe-method`): dot, name, speed; hover tile.
fn row(id: SharedString, dot: Div, name: SharedString, speed: SharedString, active: bool, tip: SharedString, a: &theme::AppColors) -> AnyElement {
    let hover = a.hover;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.))
        .w_full()
        .min_h(px(28.))
        .px(px(8.))
        .py(px(4.))
        .rounded(metrics::R_SM)
        .when(active, |d| d.bg(a.tile).shadow(vec![theme::inset(0., 0., 0., 1., a.tile_line)]))
        .hover(move |s| s.bg(hover))
        .child(dot)
        .child(css::block(12., 12. * 1.35, name).flex_1().min_w_0().text_color(a.fg).when(active, |d| d.font_weight(FontWeight::SEMIBOLD)))
        .child(css::line(12., 12. * 1.45, speed).flex_shrink_0().whitespace_nowrap().text_color(a.muted))
        .tip(tip)
        .into_any_element()
}

fn dot(kind: &str, a: &theme::AppColors) -> Div {
    let d = div().size(px(7.)).flex_shrink_0().rounded_full();
    match kind {
        "ok" => d.bg(a.live),
        "bad" => d.bg(a.red.opacity(0.8)),
        "run" => d.bg(a.tether_fill),
        "off" => d.shadow(vec![theme::inset(0., 0., 0., 1., a.muted)]),
        _ => d.bg(a.muted.opacity(0.6)),
    }
}

impl Render for ProbePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        let st = store::get(cx);
        let s_: &Store = st.read(cx);
        let status = s_.link.clone();
        let status = status.as_ref();
        let earlier = self.earlier(status);
        let waiting = self.waiting(status);
        let live = &self.live;
        if live.started.is_none() && earlier.is_none() && waiting.is_none() {
            return div().into_any_element();
        }
        let running = status.is_some_and(|s| s.probe_running) && live.result.is_none();
        if self.collapsed {
            return self.rail(running, window, cx);
        }

        let infos: Vec<TransportInfo> = status.map(|s| s.transports.clone()).unwrap_or_default();
        let wifi_info = |m: &MethodSeen| infos.iter().find(|x| x.transport.as_ref().is_some_and(|t| t.kind == LinkKind::Wifi && t.name.as_deref() == Some(m.id.as_str())));
        let mut methods: Vec<(&MethodSeen, Option<&TransportInfo>, Stage, Option<f64>)> = live
            .order
            .iter()
            .filter_map(|id| live.methods.get(id))
            .map(|m| {
                let info = wifi_info(m);
                let (stage, mbps) = stage_of(m, info);
                (m, info, stage, mbps)
            })
            .collect();
        let idx = |st: Stage| Stage::ORDER.iter().position(|x| *x == st).unwrap_or(0);
        methods.sort_by(|a, b| idx(a.2).cmp(&idx(b.2)).then(b.3.unwrap_or(-1.).partial_cmp(&a.3.unwrap_or(-1.)).unwrap_or(std::cmp::Ordering::Equal)));
        let counts: Vec<(Stage, usize)> = Stage::ORDER.iter().map(|st| (*st, methods.iter().filter(|m| m.2 == *st).count())).filter(|(_, n)| *n > 0).collect();
        let result = live.result.clone().or(earlier.clone());
        let over = live.via.clone().or(live.started.clone()).or(waiting.clone());
        let order: Vec<TransportId> = status.and_then(|s| s.links.clone()).unwrap_or_default();
        let chosen = order.iter().find(|x| x.kind == LinkKind::Wifi).cloned().or_else(|| result.as_ref().and_then(|r| r.wifi.first().cloned()));
        let info_of = |link: &TransportId| infos.iter().find(|x| x.transport.as_ref().is_some_and(|t| t.key() == link.key()));
        let chosen_speed = chosen.as_ref().map(|c| info_of(c).map(|i| (i.mbps, i.testing)).unwrap_or((None, false)));
        let saved_in_use = live.cached.is_some() || (live.started.is_none() && infos.iter().any(|x| x.transport.as_ref().is_some_and(|t| t.kind == LinkKind::Wifi) && x.cached == Some(true)));
        let saved = result.as_ref().is_some_and(|r| saved_in_use && r.outcome != "link_chosen" && r.outcome != "network_unavailable");
        let mut tested: Vec<TransportInfo> = order.iter().filter_map(|l| info_of(l).cloned()).collect();
        tested.extend(infos.iter().filter(|x| x.transport.as_ref().is_some_and(|t| t.kind == LinkKind::Wifi && !order.iter().any(|o| o.key() == t.key()))).cloned());
        let title = if running { t("probe.titleRunning") } else { t("probe.title") };
        let width = if f32::from(window.viewport_size().width) <= 760. { 208. } else { 248. };

        let hover_bg = a.hover;
        let hover_fg = a.fg;
        let head = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .pb(px(8.))
            .border_b_1()
            .border_color(a.line)
            .child(pulse(running, &a))
            // the title's room: the panel's content less the pulse, the hide button and the gaps
            .child(css::para(window, 14., 14. * 1.45, FontWeight::SEMIBOLD, title, width - 31. - 8. - 8. - 26. - 8.).flex_1().min_w_0().text_color(a.fg))
            .child(
                div()
                    .id("probe-hide")
                    .group("probe-hide")
                    .size(px(26.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(metrics::R_SM)
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(cx)))
                    .child(svg().path("icons/main/chevron_hide.svg").size(px(14.)).text_color(a.muted).group_hover("probe-hide", move |s| s.text_color(hover_fg)))
                    .tip(t("probe.hide")),
            );

        let fade = motion::appear(window, cx, "probe-side-in", motion::dur::swap());
        let mut panel = div()
            .id("probe-side")
            .opacity(fade)
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(12.))
            .pt(px(16.))
            .pr(px(14.))
            .pb(px(16.))
            .pl(px(16.))
            .border_l_1()
            .border_color(a.line)
            .bg(a.surface)
            .overflow_y_scroll()
            .text_size(px(12.))
            .line_height(px(12. * 1.45))
            .child(head);

        if live.started.is_some() || waiting.is_some() {
            // the facts' label column is as wide as its widest label (`grid-template-columns: auto 1fr`)
            let labels = [t("probe.over"), t("probe.phaseLabel"), t("probe.methods")];
            let fnt = font(fonts::TEXT);
            let dt_w = labels
                .iter()
                .map(|l| {
                    let run = TextRun { len: l.len(), font: fnt.clone(), color: a.muted, background_color: None, underline: None, strikethrough: None };
                    f32::from(window.text_system().shape_line(l.clone(), px(12.), &[run], None).width)
                })
                .fold(0., f32::max);
            // the label column at the widest label's exact width, as the grid's auto track
            let fact = |label: SharedString, value: AnyElement| {
                div()
                    .flex()
                    .gap(px(12.))
                    .child(div().relative().flex().flex_shrink_0().child(css::hstrut(dt_w)).child(css::line(12., 12. * 1.45, label).absolute().top_0().left_0().whitespace_nowrap().text_color(a.muted)))
                    .child(div().flex().flex_1().min_w_0().child(css::strut(12. * 1.45)).child(div().flex_1().min_w_0().css_text(12., 12. * 1.45).text_color(a.fg).font_weight(FontWeight::MEDIUM).child(value)))
            };
            let mut facts = div().flex().flex_col().gap(px(6.));
            let over_text = over.as_deref().map(via_text).unwrap_or_default();
            facts = facts.child(fact(
                t("probe.over"),
                div().child(over_text).when(live.resumed > 0, |d| d.child(div().text_color(a.muted).font_weight(FontWeight::NORMAL).child(t("probe.resumed")))).into_any_element(),
            ));
            if running {
                let phase = if live.idle {
                    t("probe.waitingTitle")
                } else {
                    match live.phase.as_deref() {
                        Some(p) if has(&format!("probe.phase.{p}")) => tk(&format!("probe.phase.{p}")),
                        Some(p) => SharedString::from(p.to_string()),
                        None => t("probe.phase.starting"),
                    }
                };
                let tip: SharedString = if live.message.is_empty() { t("probe.phase.starting") } else { live.message.clone().into() };
                facts = facts.child(fact(t("probe.phaseLabel"), div().id("probe-phase").child(phase).tip(tip).into_any_element()));
            }
            let total = if methods.is_empty() && let Some((n, _)) = live.cached {
                tf("probe.methodsSaved", &[("n", &n)])
            } else {
                tf("probe.methodsAll", &[("n", &methods.len())])
            };
            let mut runs = vec![(total.to_string(), None)];
            for (i, (st, n)) in counts.iter().enumerate() {
                let text = format!("{}{}", if i == 0 { " " } else { ", " }, tf("probe.count.item", &[("n", n), ("stage", &tk(&format!("probe.count.{}", st.key())))]));
                let color = match st {
                    Stage::Failed => a.red,
                    Stage::Measured | Stage::Works => a.live,
                    _ => a.muted,
                };
                runs.push((text, Some(color)));
            }
            let full: String = runs.iter().map(|r| r.0.as_str()).collect();
            let mut highlights = Vec::new();
            let mut at = 0;
            for (text, color) in &runs {
                if let Some(c) = color {
                    highlights.push((at..at + text.len(), HighlightStyle { color: Some(*c), font_weight: Some(FontWeight::NORMAL), ..Default::default() }));
                }
                at += text.len();
            }
            facts = facts.child(fact(t("probe.methods"), StyledText::new(full).with_highlights(highlights).into_any_element()));
            panel = panel.child(facts);
        }

        if !methods.is_empty() {
            panel = panel.child(div().flex().flex_col().gap(px(2.)).children(methods.iter().map(|(m, info, stage, mbps)| {
                let tip = if *stage == Stage::Failed && m.ok {
                    t("probe.stageTip.speedFailed")
                } else if *stage == Stage::Measured && info.is_some_and(|i| i.cached == Some(true) && !i.measured) {
                    t("probe.stageTip.cached")
                } else {
                    tk(&format!("probe.stageTip.{}", stage.key()))
                };
                let dk = match stage {
                    Stage::Queued => "up",
                    Stage::Testing | Stage::Speed => "run",
                    Stage::Works | Stage::Measured => "ok",
                    Stage::Failed => "bad",
                    Stage::Off => "off",
                };
                let speed = match (stage, mbps) {
                    (Stage::Measured, Some(v)) => mbps_short(*v),
                    (Stage::Measured, None) => SharedString::default(),
                    _ => tk(&format!("probe.stage.{}", stage.key())),
                };
                row(SharedString::from(format!("pm-{}", m.id)), dot(dk, &a), wifi_method_name(&m.set, &m.method), speed, false, tip, &a)
            })));
        }

        if !tested.is_empty() {
            panel = panel.child(css::line(12., 12. * 1.45, t("probe.linksTitle")).mt(px(4.)).font_weight(FontWeight::SEMIBOLD).text_color(a.muted));
            panel = panel.child(div().flex().flex_col().gap(px(2.)).children(tested.iter().map(|x| {
                let listed = x.listed != Some(false);
                let kind = x.transport.as_ref().map(|t| t.kind);
                // Bluetooth is never speed tested: always last, no figure
                let bt = kind == Some(LinkKind::Bluetooth);
                let source = if bt {
                    t("probe.source.bluetooth")
                } else if x.testing {
                    t("probe.source.testing")
                } else if x.speed_deferred == Some(true) {
                    t("probe.source.deferred")
                } else if x.measured {
                    t("probe.source.measured")
                } else if x.cached == Some(true) {
                    t("probe.source.cached")
                } else if x.mbps.is_some() {
                    t("probe.source.fromProbe")
                } else if kind == Some(LinkKind::Wired) {
                    t("probe.source.wired")
                } else {
                    t("probe.source.waits")
                };
                let tip = SharedString::from(format!("{}{}", if x.active { t("probe.source.inUse") } else { SharedString::default() }, if listed { source } else { t("probe.source.speedFailed") }));
                let speed = if bt {
                    SharedString::default()
                } else if x.testing {
                    t("probe.speedTesting")
                } else if let Some(v) = x.mbps {
                    mbps_short(v)
                } else if listed {
                    SharedString::default()
                } else {
                    t("probe.speedFailed")
                };
                let dk = if x.testing {
                    "run"
                } else if !listed {
                    "bad"
                } else if x.active {
                    "ok"
                } else {
                    "up"
                };
                let key = x.transport.as_ref().map(|t| t.key()).unwrap_or_default();
                row(SharedString::from(format!("pl-{key}")), dot(dk, &a), link_name(x.transport.as_ref()), speed, x.active, tip, &a)
            })));
        }

        let result_box = |kind: &str| {
            let base = div().mt(px(2.)).px(px(12.)).py(px(10.)).rounded(metrics::R_MD).border_1();
            match kind {
                "ok" => base.border_color(a.live.opacity(0.45)).bg(a.green_soft),
                "bad" => base.border_color(a.red.opacity(0.35)).bg(a.bg),
                _ => base.border_color(a.line).bg(a.bg),
            }
        };
        // a result box's text column: the panel's content less the box's border and padding
        let inner = width - 31. - 26.;
        let head_el = |text: SharedString| css::para(window, 12., 12. * 1.45, FontWeight::SEMIBOLD, text, inner).text_color(a.fg);
        let msg_el = |text: SharedString| css::para(window, 12., 12. * 1.45, FontWeight::NORMAL, text, inner).mt(px(4.)).text_color(a.muted);
        if let Some(w) = waiting.as_ref().filter(|_| !running) {
            panel = panel.child(result_box("saved").child(head_el(t("probe.waitingTitle"))).child(msg_el(tf("probe.waitingMsg", &[("via", &via_text(w))]))));
        }
        if let Some(r) = result.as_ref() {
            if saved {
                let msg = match live.cached {
                    Some((methods, worked)) => tf("probe.savedCame", &[("worked", &worked), ("methods", &methods)]),
                    None => t("probe.savedUnfinished"),
                };
                panel = panel.child(result_box("saved").child(head_el(t("probe.savedTitle"))).child(msg_el(msg)));
            } else {
                let key = match r.outcome.as_str() {
                    "link_chosen" => Some("probe.outcome.linkChosen"),
                    "network_unavailable" => Some("probe.outcome.networkUnavailable"),
                    "methods_listed" => Some("probe.outcome.methodsListed"),
                    "failed" => Some("probe.outcome.failed"),
                    "cancelled" => Some("probe.outcome.cancelled"),
                    _ => None,
                };
                let head = key.map(t).unwrap_or_else(|| SharedString::from(r.outcome.clone()));
                let mut b = result_box(if r.outcome == "link_chosen" { "ok" } else { "bad" }).child(head_el(head));
                if r.outcome == "link_chosen"
                    && let Some(c) = chosen.as_ref()
                {
                    let (mbps, testing) = chosen_speed.unwrap_or((None, false));
                    b = b.child(
                        div()
                            .mt(px(4.))
                            .flex()
                            .flex_wrap()
                            .text_color(a.fg)
                            .child(link_name(Some(c)))
                            .when_some(mbps, |d, v| d.child(div().text_color(a.muted).child(SharedString::from(format!(" {}", mbps_short(v))))))
                            .when(testing, |d| d.child(div().text_color(a.muted).child(t("probe.chosenTesting")))),
                    );
                } else if !r.message.is_empty() {
                    b = b.child(msg_el(r.message.clone().into()));
                }
                if r.outcome == "network_unavailable" {
                    b = b.child(msg_el(t("probe.stillWork")));
                }
                panel = panel.child(b);
            }
        }
        panel.into_any_element()
    }
}
