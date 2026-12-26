//! The live Wi-Fi link probe and what the
//! probe panel shows from it, kept pure so tests drive it.

use std::collections::HashMap;

use gpui_kit::SharedString;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::core::types::{DataLinkStatus, LinkKind, TransportId, TransportInfo};
use crate::i18n::{has, t, tf, tk};

// ---- events (datalink::ProbeProgress, linkprobe progress) ----

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Goodput {
    pub goodput_mbps: Option<f64>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Metrics {
    pub mbps: Option<f64>,
    pub ext: Option<Goodput>,
    pub ext_rev: Option<Goodput>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Linkprobe {
    Phase {
        #[serde(default)]
        phase: String,
        #[serde(default)]
        message: String,
    },
    Transport {
        #[serde(default)]
        via: String,
    },
    Method {
        #[serde(default)]
        set: String,
        #[serde(default)]
        method: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        detail: Value,
    },
    Metrics {
        #[serde(default)]
        set: String,
        #[serde(default)]
        method: String,
        #[serde(default)]
        metrics: Metrics,
    },
    Attempt {
        #[serde(default)]
        set: String,
        #[serde(default)]
        method: String,
        #[serde(default)]
        state: String,
    },
    Works {
        #[serde(default)]
        set: String,
        #[serde(default)]
        method: String,
    },
    Finished {
        #[serde(default)]
        message: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum ProbeProgress {
    Started {
        #[serde(default)]
        via: String,
        #[serde(default)]
        methods: Option<u32>,
    },
    Linkprobe {
        progress: Linkprobe,
    },
    Finished {
        #[serde(default)]
        outcome: String,
        #[serde(default)]
        message: String,
        #[serde(default)]
        wifi: Vec<TransportId>,
    },
    Skipped {
        #[serde(default)]
        reason: String,
    },
    Resumed {
        #[serde(default)]
        via: String,
        #[serde(default)]
        attempt: u32,
    },
    Cached {
        #[serde(default)]
        methods: u32,
        #[serde(default)]
        worked: u32,
    },
    Waiting {
        #[serde(default)]
        via: String,
        #[serde(default)]
        reason: String,
    },
    #[serde(other)]
    Other,
}

/// A part that does not parse reads as none (one odd event never drops its batch).
fn lenient<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<Option<T>, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(serde_json::from_value(v).ok())
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct LinkEvent {
    pub kind: String,
    #[serde(deserialize_with = "lenient")]
    pub progress: Option<ProbeProgress>,
}

/// `datalink://batch`, read for its probe events (the status comes through the store).
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ProbeBatch {
    pub events: Vec<LinkEvent>,
}

// ---- the live probe ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    Queued,
    Testing,
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MethodSeen {
    pub id: String,
    pub set: String,
    pub method: String,
    pub ok: bool,
    pub tried: u32,
    /// results that say it cannot run here (no address of its kind, an iOS entitlement)
    pub na: u32,
    pub mbps: Option<f64>,
    pub attempt: Option<Attempt>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub outcome: String,
    pub message: String,
    pub wifi: Vec<TransportId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveProbe {
    pub via: Option<String>,
    pub phase: Option<String>,
    pub message: String,
    /// in the order first seen
    pub methods: Vec<MethodSeen>,
    index: HashMap<String, usize>,
    /// the run's start: what it runs over
    pub started: Option<String>,
    pub result: Option<Outcome>,
    pub skipped: Option<String>,
    /// times the run went on over another carrier after its own dropped
    pub resumed: u32,
    /// saved methods ranked by their earlier speeds: (methods, worked)
    pub cached: Option<(u32, u32)>,
    /// it waits for the iPhone to answer over this link: (via, reason)
    pub waiting: Option<(String, String)>,
    /// the run's session ended; its last phase is stale
    pub idle: bool,
}

/// A result that says the method has nothing to try on this network or device, not a failure.
fn cannot_run(detail: &Value) -> bool {
    let Some(d) = detail.as_str() else { return false };
    let d = d.to_ascii_lowercase();
    ["not available", "no candidate", "offered no candidate", "has no public", "needs entitlement", "not port-sequential", "neither nat is symmetric"]
        .iter()
        .any(|p| d.contains(p))
}

// the slower direction's goodput, else the legacy figure
fn speed_of(m: &Metrics) -> Option<f64> {
    let g: Vec<f64> = [m.ext.as_ref().and_then(|e| e.goodput_mbps), m.ext_rev.as_ref().and_then(|e| e.goodput_mbps)].into_iter().flatten().collect();
    if g.is_empty() { m.mbps } else { Some(g.into_iter().fold(f64::INFINITY, f64::min)) }
}

impl LiveProbe {
    fn method(&mut self, set: &str, method: &str, fresh: impl FnOnce(String) -> MethodSeen) -> &mut MethodSeen {
        let id = format!("{set}:{method}");
        let i = match self.index.get(&id) {
            Some(i) => *i,
            None => {
                self.methods.push(fresh(id.clone()));
                self.index.insert(id, self.methods.len() - 1);
                self.methods.len() - 1
            }
        };
        &mut self.methods[i]
    }

    fn seen(set: &str, method: &str, ok: bool, tried: u32) -> impl FnOnce(String) -> MethodSeen {
        let (set, method) = (set.to_string(), method.to_string());
        move |id| MethodSeen { id, set, method, ok, tried, na: 0, mbps: None, attempt: None }
    }

    fn on_linkprobe(&mut self, p: Linkprobe) {
        match p {
            // "data_link" is a channel on the link in use: the run's own via already names it
            Linkprobe::Transport { via } => {
                if via != "data_link" {
                    self.via = Some(via);
                }
            }
            Linkprobe::Phase { phase, message } => {
                self.phase = Some(phase);
                self.message = message;
                self.idle = false;
            }
            Linkprobe::Finished { message } => {
                self.phase = None;
                self.message = message;
                self.idle = true;
            }
            Linkprobe::Attempt { set, method, state } => {
                let a = match state.as_str() {
                    "queued" => Some(Attempt::Queued),
                    "testing" => Some(Attempt::Testing),
                    "done" => Some(Attempt::Done),
                    _ => None,
                };
                self.method(&set, &method, Self::seen(&set, &method, false, 0)).attempt = a;
            }
            Linkprobe::Works { set, method } => {
                self.method(&set, &method, Self::seen(&set, &method, true, 1)).ok = true;
            }
            Linkprobe::Method { set, method, status, detail } => {
                let na = status == "na" || (status != "ok" && cannot_run(&detail));
                let m = self.method(&set, &method, Self::seen(&set, &method, false, 0));
                m.ok = m.ok || status == "ok";
                m.tried += 1;
                m.na += na as u32;
            }
            Linkprobe::Metrics { set, method, metrics } => {
                let m = self.method(&set, &method, Self::seen(&set, &method, true, 0));
                if let Some(s) = speed_of(&metrics) {
                    m.mbps = Some(s);
                }
            }
            Linkprobe::Other => {}
        }
    }

    /// One probe event.
    pub fn on_probe(&mut self, p: ProbeProgress) {
        match p {
            ProbeProgress::Started { via, .. } => {
                *self = LiveProbe { started: Some(via), ..Default::default() };
            }
            ProbeProgress::Linkprobe { progress } => self.on_linkprobe(progress),
            ProbeProgress::Resumed { via, attempt } => {
                // the same run goes on over another carrier: what it saw stays on screen
                self.via = Some(via.clone());
                self.phase = None;
                self.resumed = attempt;
                if self.started.is_none() {
                    self.started = Some(via);
                }
            }
            ProbeProgress::Cached { methods, worked } => self.cached = Some((methods, worked)),
            ProbeProgress::Waiting { via, reason } => {
                self.waiting = Some((via, reason));
                self.phase = None;
                self.idle = true;
            }
            // a finish without its start (the window opened late) still shows
            ProbeProgress::Finished { outcome, message, wifi } => self.result = Some(Outcome { outcome, message, wifi }),
            ProbeProgress::Skipped { reason } => {
                // a run's end that did not finish stays as its result; a skip with no run going
                // never replaces a shown result
                if self.started.is_some() && self.result.is_none() {
                    self.result = Some(Outcome { outcome: "failed".into(), message: reason.clone(), wifi: Vec::new() });
                }
                self.skipped = Some(reason);
            }
            ProbeProgress::Other => {}
        }
    }
}

// ---- names ----

/// `wired`, `cable`, ... as the facts say it.
pub fn via(v: &str) -> SharedString {
    match v {
        "wired" | "cable" => t("probe.via.cable"),
        "bluetooth" => t("probe.via.bluetooth"),
        "wifi" => t("probe.via.wifi"),
        "data_link" => t("probe.via.dataLink"),
        _ => v.to_string().into(),
    }
}

// `udp-host` is `probe.method.udpHost`
fn method_label(method: &str) -> SharedString {
    let mut key = String::from("probe.method.");
    let mut up = false;
    for ch in method.chars() {
        if ch == '-' {
            up = true;
        } else if up {
            key.extend(ch.to_uppercase());
            up = false;
        } else {
            key.push(ch);
        }
    }
    if has(&key) { tk(&key) } else { method.to_string().into() }
}

/// "Wi-Fi (same network, Bonjour)".
pub fn wifi_method_name(set: &str, method: &str) -> SharedString {
    let where_: SharedString = match set {
        "diff" => t("probe.where.diff"),
        "same" => t("probe.where.same"),
        other => other.to_string().into(),
    };
    let how = method_label(method);
    if where_.is_empty() { tf("probe.wifiMethodBare", &[("how", &how)]) } else { tf("probe.wifiMethod", &[("where", &where_), ("how", &how)]) }
}

pub fn link_name(id: Option<&TransportId>) -> SharedString {
    let Some(id) = id else { return t("probe.link.none") };
    match id.kind {
        LinkKind::Wired => t("probe.link.cable"),
        LinkKind::Bluetooth => t("probe.link.bluetooth"),
        LinkKind::Wifi => match id.name.as_deref() {
            None | Some("") => t("probe.link.wifi"),
            // a Wi-Fi link is named by its probe method, "same:bonjour"
            Some(n) => match n.find(':') {
                Some(i) if i > 0 => wifi_method_name(&n[..i], &n[i + 1..]),
                _ => wifi_method_name("", n),
            },
        },
    }
}

/// "312 Mbps", "8.4 Mbps".
pub fn mbps_short(v: f64) -> SharedString {
    let n = if v >= 100. { format!("{}", v.round() as i64) } else { format!("{v:.1}") };
    tf("common.mbps", &[("n", &n)])
}

// ---- what the panel shows ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    // in the panel's order
    Measured,
    Speed,
    Works,
    Testing,
    Queued,
    Failed,
    Off,
}

impl Stage {
    const ORDER: [Stage; 7] = [Stage::Measured, Stage::Speed, Stage::Works, Stage::Testing, Stage::Queued, Stage::Failed, Stage::Off];

    pub fn text(self) -> SharedString {
        match self {
            Stage::Queued => t("probe.stage.queued"),
            Stage::Testing => t("probe.stage.testing"),
            Stage::Works => t("probe.stage.works"),
            Stage::Speed => t("probe.stage.speed"),
            Stage::Measured => SharedString::default(),
            Stage::Failed => t("probe.stage.failed"),
            Stage::Off => t("probe.stage.off"),
        }
    }

    fn count_text(self) -> SharedString {
        match self {
            Stage::Queued => t("probe.count.queued"),
            Stage::Testing => t("probe.count.testing"),
            Stage::Works => t("probe.count.works"),
            Stage::Speed => t("probe.count.speed"),
            Stage::Measured => t("probe.count.measured"),
            Stage::Failed => t("probe.count.failed"),
            Stage::Off => t("probe.count.off"),
        }
    }

    fn tip(self) -> SharedString {
        match self {
            Stage::Queued => t("probe.stageTip.queued"),
            Stage::Testing => t("probe.stageTip.testing"),
            Stage::Works => t("probe.stageTip.works"),
            Stage::Speed => t("probe.stageTip.speed"),
            Stage::Measured => t("probe.stageTip.measured"),
            Stage::Failed => t("probe.stageTip.failed"),
            Stage::Off => t("probe.stageTip.off"),
        }
    }

    fn dot(self) -> Dot {
        match self {
            Stage::Queued => Dot::Up,
            Stage::Testing | Stage::Speed => Dot::Run,
            Stage::Works | Stage::Measured => Dot::Ok,
            Stage::Failed => Dot::Bad,
            Stage::Off => Dot::Off,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dot {
    Ok,
    Bad,
    Run,
    Up,
    Off,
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
        if let Some(v) = mbps
            && (info.is_some_and(|i| i.measured || i.cached == Some(true)) || m.mbps.is_some())
        {
            return (Stage::Measured, Some(v));
        }
        return (Stage::Works, None);
    }
    match m.attempt {
        Some(Attempt::Testing) => (Stage::Testing, None),
        Some(Attempt::Queued) => (Stage::Queued, None),
        // every answer said it has nothing to try here
        _ if m.tried > 0 && m.na >= m.tried => (Stage::Off, None),
        _ => (Stage::Failed, None),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ItemRow {
    pub key: SharedString,
    pub dot: Dot,
    pub name: SharedString,
    pub speed: SharedString,
    pub tip: SharedString,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxLook {
    Ok,
    Bad,
    Saved,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResultBox {
    pub look: BoxLook,
    pub head: SharedString,
    /// the chosen link and its speed (`.probe-result-link`)
    pub link: Option<(SharedString, SharedString)>,
    pub messages: Vec<SharedString>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    pub over: SharedString,
    pub resumed: bool,
    /// the phase (and its tooltip) while running
    pub phase: Option<(SharedString, SharedString)>,
    pub methods: SharedString,
    /// the counts after "N in all", each with its look
    pub counts: Vec<(SharedString, Option<bool>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Facts(Facts),
    Method(ItemRow),
    LinksTitle,
    Link(ItemRow),
    Result(ResultBox),
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Model {
    /// nothing to show: the panel takes no room
    pub hidden: bool,
    pub running: bool,
    pub rows: Vec<Row>,
}

/// What the rail reads: whether there is a probe to show and whether it runs.
pub fn rail(live: &LiveProbe, status: Option<&DataLinkStatus>, last: Option<&ProbeProgress>) -> Option<bool> {
    let started = live.started.is_some();
    let ended = live.result.is_some();
    let running = status.is_some_and(|s| s.probe_running) && !ended;
    let waiting = status.is_some_and(|s| s.probe_waiting == Some(true)) && live.waiting.is_some();
    let earlier = match last {
        Some(ProbeProgress::Finished { .. }) => true,
        Some(ProbeProgress::Skipped { .. }) => status.is_some_and(|s| s.probe_done == Some(true)),
        _ => false,
    };
    (started || earlier || waiting).then_some(running)
}

/// The details (ProbeDetails): facts, methods by stage, links fastest first, the result.
pub fn build(live: &LiveProbe, status: Option<&DataLinkStatus>, last: Option<&ProbeProgress>) -> Model {
    // a run's end from before this window opened still shows, a cut short one too
    let earlier = if live.started.is_some() {
        None
    } else {
        match last {
            Some(ProbeProgress::Finished { outcome, message, wifi }) => Some(Outcome { outcome: outcome.clone(), message: message.clone(), wifi: wifi.clone() }),
            Some(ProbeProgress::Skipped { reason }) if status.is_some_and(|s| s.probe_done == Some(true)) => {
                Some(Outcome { outcome: "failed".into(), message: reason.clone(), wifi: Vec::new() })
            }
            _ => None,
        }
    };
    let waiting = if status.is_some_and(|s| s.probe_waiting == Some(true)) { live.waiting.clone() } else { None };
    if live.started.is_none() && earlier.is_none() && waiting.is_none() {
        return Model { hidden: true, ..Default::default() };
    }

    let running = status.is_some_and(|s| s.probe_running) && live.result.is_none();
    let infos: &[TransportInfo] = status.map(|s| s.transports.as_slice()).unwrap_or(&[]);
    let wifi_info = |m: &MethodSeen| infos.iter().find(|x| x.transport.as_ref().is_some_and(|t| t.kind == LinkKind::Wifi && t.name.as_deref() == Some(m.id.as_str())));
    let mut methods: Vec<(&MethodSeen, Option<&TransportInfo>, Stage, Option<f64>)> = live
        .methods
        .iter()
        .map(|m| {
            let info = wifi_info(m);
            let (st, v) = stage_of(m, info);
            (m, info, st, v)
        })
        .collect();
    methods.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| b.3.unwrap_or(-1.).partial_cmp(&a.3.unwrap_or(-1.)).unwrap_or(std::cmp::Ordering::Equal)));

    let result = live.result.clone().or(earlier);
    let over = live.via.clone().or(live.started.clone()).or(waiting.as_ref().map(|w| w.0.clone()));
    let order: &[TransportId] = status.and_then(|s| s.links.as_deref()).unwrap_or(&[]);
    let chosen = order.iter().find(|x| x.kind == LinkKind::Wifi).cloned().or_else(|| result.as_ref().and_then(|r| r.wifi.first().cloned()));
    let info_of = |link: &TransportId| infos.iter().find(|x| x.transport.as_ref().is_some_and(|t| t.key() == link.key()));
    // the run did not finish and saved links stand in: said plainly, not as a failure
    let saved_in_use = live.cached.is_some() || (live.started.is_none() && infos.iter().any(|x| x.transport.as_ref().is_some_and(|t| t.kind == LinkKind::Wifi) && x.cached == Some(true)));
    let saved = result.as_ref().is_some_and(|r| saved_in_use && r.outcome != "link_chosen" && r.outcome != "network_unavailable");

    let mut rows = Vec::new();
    if live.started.is_some() || waiting.is_some() {
        let mut counts = Vec::new();
        for st in Stage::ORDER {
            let n = methods.iter().filter(|x| x.2 == st).count();
            if n > 0 {
                let look = match st {
                    Stage::Failed => Some(false),
                    Stage::Measured | Stage::Works => Some(true),
                    _ => None,
                };
                counts.push((tf("probe.count.item", &[("n", &n), ("stage", &st.count_text())]), look));
            }
        }
        let methods_text = match live.cached {
            Some((n, _)) if methods.is_empty() => tf("probe.methodsSaved", &[("n", &n)]),
            _ => tf("probe.methodsAll", &[("n", &methods.len())]),
        };
        let phase = running.then(|| {
            let text = if live.idle {
                t("probe.waitingTitle")
            } else {
                match live.phase.as_deref() {
                    Some(p @ ("preparing" | "connecting" | "exchanging" | "probing" | "measuring" | "choosing")) => tk(&format!("probe.phase.{p}")),
                    Some(p) => p.to_string().into(),
                    None => t("probe.phase.starting"),
                }
            };
            let tip: SharedString = if live.message.is_empty() { t("probe.phase.starting") } else { live.message.clone().into() };
            (text, tip)
        });
        rows.push(Row::Facts(Facts { over: over.as_deref().map(via).unwrap_or_default(), resumed: live.resumed > 0, phase, methods: methods_text, counts }));
    }

    for (m, info, st, v) in &methods {
        let tip = if *st == Stage::Failed && m.ok {
            t("probe.stageTip.speedFailed")
        } else if *st == Stage::Measured && info.is_some_and(|i| i.cached == Some(true) && !i.measured) {
            t("probe.stageTip.cached")
        } else {
            st.tip()
        };
        let speed = match (st, v) {
            (Stage::Measured, Some(v)) => mbps_short(*v),
            _ => st.text(),
        };
        rows.push(Row::Method(ItemRow { key: m.id.clone().into(), dot: st.dot(), name: wifi_method_name(&m.set, &m.method), speed, tip, active: false }));
    }

    // the list of links in order (the cable and Wi-Fi by speed, Bluetooth last), then Wi-Fi links out of it
    let ranked = order.iter().filter_map(info_of);
    let outside = infos.iter().filter(|x| x.transport.as_ref().is_some_and(|t| t.kind == LinkKind::Wifi && !order.iter().any(|o| o.key() == t.key())));
    let tested: Vec<&TransportInfo> = ranked.chain(outside).collect();
    if !tested.is_empty() {
        rows.push(Row::LinksTitle);
        for x in tested {
            let Some(tr) = x.transport.as_ref() else { continue };
            let listed = x.listed != Some(false);
            // Bluetooth is never speed tested: always last, no figure
            let bt = tr.kind == LinkKind::Bluetooth;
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
            } else if tr.kind == LinkKind::Wired {
                t("probe.source.wired")
            } else {
                t("probe.source.waits")
            };
            let tip: SharedString = format!("{}{}", if x.active { t("probe.source.inUse") } else { SharedString::default() }, if listed { source } else { t("probe.source.speedFailed") }).into();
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
            let dot = if x.testing {
                Dot::Run
            } else if !listed {
                Dot::Bad
            } else if x.active {
                Dot::Ok
            } else {
                Dot::Up
            };
            rows.push(Row::Link(ItemRow { key: tr.key().into(), dot, name: link_name(Some(tr)), speed, tip, active: x.active }));
        }
    }

    if let Some((w, _)) = waiting.as_ref().filter(|_| !running) {
        rows.push(Row::Result(ResultBox { look: BoxLook::Saved, head: t("probe.waitingTitle"), link: None, messages: vec![tf("probe.waitingMsg", &[("via", &via(w))])] }));
    }
    if let Some(r) = result {
        if saved {
            let msg = match live.cached {
                Some((methods, worked)) => tf("probe.savedCame", &[("worked", &worked), ("methods", &methods)]),
                None => t("probe.savedUnfinished"),
            };
            rows.push(Row::Result(ResultBox { look: BoxLook::Saved, head: t("probe.savedTitle"), link: None, messages: vec![msg] }));
        } else {
            let head = match r.outcome.as_str() {
                "link_chosen" => t("probe.outcome.linkChosen"),
                "network_unavailable" => t("probe.outcome.networkUnavailable"),
                "methods_listed" => t("probe.outcome.methodsListed"),
                "failed" => t("probe.outcome.failed"),
                "cancelled" => t("probe.outcome.cancelled"),
                other => other.to_string().into(),
            };
            let mut b = ResultBox { look: if r.outcome == "link_chosen" { BoxLook::Ok } else { BoxLook::Bad }, head, link: None, messages: Vec::new() };
            match chosen.as_ref().filter(|_| r.outcome == "link_chosen") {
                Some(link) => {
                    let info = info_of(link);
                    let speed = match info {
                        Some(i) if i.testing => t("probe.chosenTesting"),
                        Some(i) => i.mbps.map(|v| SharedString::from(format!(" {}", mbps_short(v)))).unwrap_or_default(),
                        None => SharedString::default(),
                    };
                    b.link = Some((link_name(Some(link)), speed));
                }
                None => {
                    if !r.message.is_empty() {
                        b.messages.push(r.message.clone().into());
                    }
                }
            }
            if r.outcome == "network_unavailable" {
                b.messages.push(t("probe.stillWork"));
            }
            rows.push(Row::Result(b));
        }
    }

    Model { hidden: false, running, rows }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(json: &str) -> ProbeProgress {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_run_from_start_to_link() {
        let mut l = LiveProbe::default();
        l.on_probe(ev(r#"{"step":"started","via":"wired","methods":3}"#));
        l.on_probe(ev(r#"{"step":"linkprobe","progress":{"kind":"phase","phase":"probing","message":"Trying"}}"#));
        l.on_probe(ev(r#"{"step":"linkprobe","progress":{"kind":"attempt","set":"same","method":"bonjour","state":"testing"}}"#));
        l.on_probe(ev(r#"{"step":"linkprobe","progress":{"kind":"method","side":"pc","set":"same","method":"tcp","dir":"out","status":"fail","detail":"no candidate here","if":null}}"#));
        l.on_probe(ev(r#"{"step":"linkprobe","progress":{"kind":"works","set":"same","method":"udp-host","peer_addr":"x"}}"#));
        l.on_probe(ev(r#"{"step":"linkprobe","progress":{"kind":"metrics","set":"same","method":"udp-host","metrics":{"mbps":90,"ext":{"goodput_mbps":120.4},"ext_rev":{"goodput_mbps":80.4}}}}"#));
        assert_eq!(l.methods.len(), 3);
        assert_eq!(l.methods[2].mbps, Some(80.4));
        let status = DataLinkStatus { probe_running: true, ..Default::default() };
        let m = build(&l, Some(&status), None);
        assert!(!m.hidden && m.running);
        let names: Vec<_> = m.rows.iter().filter_map(|r| if let Row::Method(i) = r { Some((i.name.to_string(), i.speed.to_string(), i.dot)) } else { None }).collect();
        assert_eq!(names[0], ("Wi-Fi (same network, UDP to its address)".into(), "80.4 Mbps".into(), Dot::Ok));
        assert_eq!(names[1].2, Dot::Run);
        // every answer said it cannot run: off, not failed
        assert_eq!(names[2], ("Wi-Fi (same network, TCP)".into(), "Off".into(), Dot::Off));
        let Row::Facts(f) = &m.rows[0] else { panic!() };
        assert_eq!(f.over.as_ref(), "the cable");
        assert_eq!(f.phase.as_ref().unwrap().0.as_ref(), "Trying methods");
        assert_eq!(f.methods.as_ref(), "3 in all");
        l.on_probe(ev(r#"{"step":"finished","outcome":"link_chosen","message":"","wifi":[{"kind":"wifi","name":"same:udp-host"}]}"#));
        let m = build(&l, Some(&status), None);
        assert!(!m.running);
        let Some(Row::Result(b)) = m.rows.last() else { panic!() };
        assert_eq!(b.look, BoxLook::Ok);
        assert_eq!(b.link.as_ref().unwrap().0.as_ref(), "Wi-Fi (same network, UDP to its address)");
    }

    #[test]
    fn nothing_shows_without_a_probe_and_an_earlier_end_shows() {
        let l = LiveProbe::default();
        assert!(build(&l, None, None).hidden);
        assert_eq!(rail(&l, None, None), None);
        let last = ev(r#"{"step":"finished","outcome":"network_unavailable","message":"no luck","wifi":[]}"#);
        let m = build(&l, None, Some(&last));
        let Some(Row::Result(b)) = m.rows.last() else { panic!() };
        assert_eq!(b.look, BoxLook::Bad);
        assert_eq!(b.messages.len(), 2);
        assert_eq!(rail(&l, None, Some(&last)), Some(false));
    }

    #[test]
    fn skip_keeps_a_shown_result_and_batches_survive_odd_events() {
        let mut l = LiveProbe::default();
        l.on_probe(ev(r#"{"step":"skipped","reason":"waits"}"#));
        assert!(l.result.is_none());
        l.on_probe(ev(r#"{"step":"started","via":"bluetooth"}"#));
        l.on_probe(ev(r#"{"step":"skipped","reason":"link dropped"}"#));
        assert_eq!(l.result.as_ref().unwrap().message, "link dropped");
        let b: ProbeBatch = serde_json::from_str(r#"{"events":[{"kind":"probe","progress":{"step":"started","via":7}},{"kind":"up","transport":{"kind":"wired"}},{"kind":"probe","progress":{"step":"cached","methods":4,"worked":2}}]}"#).unwrap();
        assert_eq!(b.events.len(), 3);
        assert!(b.events[0].progress.is_none());
        assert_eq!(b.events[2].progress, Some(ProbeProgress::Cached { methods: 4, worked: 2 }));
    }

    #[test]
    fn names() {
        assert_eq!(link_name(None).as_ref(), "None");
        assert_eq!(link_name(Some(&TransportId { kind: LinkKind::Wifi, name: Some("diff:quic-punch".into()) })).as_ref(), "Wi-Fi (across networks, QUIC hole punch)");
        assert_eq!(wifi_method_name("", "made-up").as_ref(), "Wi-Fi (made-up)");
        assert_eq!(mbps_short(312.4).as_ref(), "312 Mbps");
    }
}
