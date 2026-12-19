//! State one side keeps during a probe: keys, pending PINGs, per-method results, the open
//! links that worked (reused for the measurement), and the measurement counters. The same
//! engine runs as the PC and, in tests, as the fake phone.

use crate::methods::{MethodId, Set};
use crate::wire;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Pc,
    Phone,
}

impl Role {
    pub fn me(self) -> &'static str {
        match self {
            Role::Pc => wire::PC,
            Role::Phone => wire::PHONE,
        }
    }

    pub fn peer(self) -> &'static str {
        match self {
            Role::Pc => wire::PHONE,
            Role::Phone => wire::PC,
        }
    }

    /// The coordination protocol's name of the side.
    pub fn side(self) -> &'static str {
        match self {
            Role::Pc => "pc",
            Role::Phone => "phone",
        }
    }
}

/// Outcome of one direction of one method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// Worked, but through a TURN relay: not peer to peer, never chosen.
    Relay,
    Fail,
    /// Not applicable from this side (the other side is the client, or a missing capability).
    Na,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DirResult {
    pub status: Status,
    pub detail: String,
    /// The interface that carried it, when known.
    #[serde(rename = "if", skip_serializing_if = "Option::is_none")]
    pub iface: Option<String>,
}

/// One method's results as this side saw them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MethodState {
    /// This side sent PING and got PONG.
    pub out: Option<DirResult>,
    /// The other side's PING arrived here and was answered.
    pub inbound: Option<String>,
}

impl MethodState {
    pub fn out_ok(&self) -> bool {
        matches!(self.out, Some(DirResult { status: Status::Ok, .. }))
    }
}

/// Measurement numbers, as in the `metrics` message.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    pub mbps: Option<f64>,
    pub loss: Option<f64>,
    pub rtt_ms_p50: Option<f64>,
    pub rtt_ms_p99: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub sent: Option<u64>,
    pub received: Option<u64>,
    pub reordered: Option<u64>,
    pub duplicated: Option<u64>,
    pub stall_ms: Option<f64>,
    /// Matched-load measurement, phone to PC (the camera and microphone direction).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext: Option<linkxfer::measured::Ext>,
    /// The same, PC to phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext_rev: Option<linkxfer::measured::Ext>,
    /// Length of the measurement window the legacy figures came from, s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_samples: Option<u64>,
}

impl Metrics {
    /// One summary from both sides' measurements: throughput is the slower direction, loss
    /// the worse one, RTT the PC's echoes (else the phone's), stall the longest gap either
    /// receiver saw.
    pub fn from_sides(pc: Option<&crate::measure::Measured>, phone: Option<&crate::measure::Measured>) -> Metrics {
        let outs: Vec<&crate::measure::OutGroup> = [pc, phone].into_iter().flatten().filter_map(|m| m.out.as_ref()).collect();
        let fmin = |v: Vec<f64>| v.into_iter().reduce(f64::min);
        let fmax = |v: Vec<f64>| v.into_iter().reduce(f64::max);
        let rtt = pc.and_then(|m| m.rtt.as_ref()).filter(|r| r.p50_ms.is_some()).or_else(|| phone.and_then(|m| m.rtt.as_ref()));
        let first = outs.first();
        let mut loss = fmax(outs.iter().filter_map(|o| o.loss_pct).map(|x| (x / 100.0).clamp(0.0, 1.0)).collect());
        if loss.is_none() {
            // ping-only methods: lost echoes
            loss = [pc, phone].into_iter().flatten().filter_map(|m| m.rtt.as_ref()?.loss).reduce(f64::max);
        }
        Metrics {
            mbps: fmin(outs.iter().filter_map(|o| o.throughput_mbps).collect()),
            loss,
            rtt_ms_p50: rtt.and_then(|r| r.p50_ms),
            rtt_ms_p99: rtt.and_then(|r| r.p99_ms),
            jitter_ms: rtt.and_then(|r| r.jitter_ms),
            sent: first.and_then(|o| o.sent),
            received: first.and_then(|o| o.received),
            reordered: first.and_then(|o| o.reordered),
            duplicated: first.and_then(|o| o.duplicated),
            stall_ms: fmax(outs.iter().filter_map(|o| o.peer_stall_max_ms).collect()),
            ext: None,
            ext_rev: None,
            window_s: [pc, phone].into_iter().flatten().map(|m| m.secs).filter(|s| *s > 0.0).reduce(f64::min),
            rtt_samples: rtt.and_then(|r| r.samples),
        }
    }
}

/// What the engine reports while it works.
#[derive(Clone, Debug)]
pub enum Event {
    /// A direction finished (out) or a PING arrived (in).
    Result { id: MethodId, dir: Dir, status: Status, detail: String, iface: Option<String> },
    /// A method's place in the testing queue changed (the PC only: [`Engine::queue`]).
    Attempt { id: MethodId, state: Attempt },
    Log(String),
}

/// How many availability tests the PC runs at once: every method in parallel (the owner's spec),
/// so a slow one (a hole punch, a multicast timeout) never holds up a fast one. More than the
/// registry has; the queue stays for its order and its progress events.
pub const TEST_SLOTS: usize = 64;

/// A method's place in the testing queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attempt {
    /// Waiting for one of the [`TEST_SLOTS`].
    Queued,
    /// Its availability test runs now.
    Testing,
    /// Its test ended (its result is the method's `Result`).
    Done,
}

/// The testing queue: at most `slots` tests in flight, the others waiting in the order they
/// asked (tokio's semaphore is fair). Counts what runs now and the most that ever ran at once.
pub struct Slots {
    sem: Arc<tokio::sync::Semaphore>,
    gauge: Arc<Mutex<(usize, usize)>>,
}

/// One slot of [`Slots`], given back when dropped.
pub struct Slot {
    _permit: tokio::sync::OwnedSemaphorePermit,
    gauge: Arc<Mutex<(usize, usize)>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.gauge.lock().unwrap_or_else(|e| e.into_inner()).0 -= 1;
    }
}

impl Slots {
    pub fn new(slots: usize) -> Slots {
        Slots { sem: Arc::new(tokio::sync::Semaphore::new(slots)), gauge: Arc::default() }
    }

    /// Waits for a slot, behind every caller that asked before.
    pub async fn take(&self) -> Slot {
        let permit = self.sem.clone().acquire_owned().await.expect("the semaphore is never closed");
        let mut g = self.gauge.lock().unwrap_or_else(|e| e.into_inner());
        g.0 += 1;
        g.1 = g.1.max(g.0);
        Slot { _permit: permit, gauge: self.gauge.clone() }
    }

    /// Tests in flight now.
    pub fn running(&self) -> usize {
        self.gauge.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    /// The most tests that were in flight at once.
    pub fn peak(&self) -> usize {
        self.gauge.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    Out,
    In,
}

/// How to send on an open link. Message framing (line, WebSocket frame, datagram) is the
/// writer's business; callers hand over one message at a time.
#[derive(Clone)]
pub enum LinkTx {
    /// A writer task: stream lines, WebSocket text frames.
    Chan(mpsc::Sender<String>),
    Udp(Arc<tokio::net::UdpSocket>, SocketAddr),
    /// A plain socket shared with something else (the QUIC endpoint's socket).
    UdpStd(Arc<std::net::UdpSocket>, SocketAddr),
    Rtc(Arc<webrtc::data_channel::RTCDataChannel>),
    QuicDg(quinn::Connection),
    Fn(Arc<dyn Fn(String) + Send + Sync>),
}

impl LinkTx {
    pub async fn send(&self, s: String) -> io::Result<()> {
        match self {
            LinkTx::Chan(tx) => tx.send(s).await.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "link closed")),
            LinkTx::Udp(sock, to) => sock.send_to(s.as_bytes(), to).await.map(|_| ()),
            LinkTx::UdpStd(sock, to) => match sock.send_to(s.as_bytes(), to) {
                Ok(_) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    sock.send_to(s.as_bytes(), to).map(|_| ())
                }
                Err(e) => Err(e),
            },
            LinkTx::Rtc(dc) => dc.send_text(s).await.map(|_| ()).map_err(|e| io::Error::other(e.to_string())),
            LinkTx::QuicDg(c) => c.send_datagram(bytes::Bytes::from(s)).map_err(|e| io::Error::other(e.to_string())),
            LinkTx::Fn(f) => {
                f(s);
                Ok(())
            }
        }
    }

    /// Fire and forget, for replies from a receive path.
    pub fn send_now(&self, s: String) {
        match self {
            LinkTx::Chan(tx) => {
                let _ = tx.try_send(s);
            }
            LinkTx::Udp(sock, to) => {
                let _ = sock.try_send_to(s.as_bytes(), *to);
            }
            LinkTx::UdpStd(sock, to) => {
                let _ = sock.send_to(s.as_bytes(), to);
            }
            LinkTx::Fn(f) => f(s),
            other => {
                let o = other.clone();
                tokio::spawn(async move {
                    let _ = o.send(s).await;
                });
            }
        }
    }
}

/// A link that carried PING/PONG, kept open for the measurement.
#[derive(Clone)]
pub struct Link {
    pub tx: LinkTx,
    /// The peer address it reached (`ip:port`, or a label).
    pub addr: String,
    pub iface: Option<String>,
}

/// One sweep step as the receiver defined it from the sender's marker.
struct StepDef {
    seq0: u64,
    count: u64,
}

#[derive(Default)]
struct SweepRx {
    steps: HashMap<u64, StepDef>,
    /// (seq, one-way delay ms, arrival ms, bytes)
    arr: Vec<(u64, f64, f64, usize)>,
}

#[derive(Default)]
struct RxStats {
    sweep: SweepRx,
    first: Option<Instant>,
    last: Option<Instant>,
    bytes: u64,
    seen: HashSet<u64>,
    max_seq: Option<u64>,
    reordered: u64,
    duplicated: u64,
    max_gap: Duration,
}

/// What reaches a measurement client on its channel.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientMsg {
    Echo(u64),
    Report { received: u64, reordered: u64, duplicated: u64, bytes: u64, stall_ms: f64 },
    Sweep { step: u64, g: crate::wire::SweepStats },
}

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Engine {
    pub role: Role,
    pub token: String,
    my_key: [u8; 32],
    peer_keys: Mutex<HashMap<Set, [u8; 32]>>,
    peer_tokens: Mutex<HashMap<Set, String>>,
    pending: Mutex<HashMap<String, oneshot::Sender<String>>>,
    results: Mutex<BTreeMap<MethodId, MethodState>>,
    links: Mutex<HashMap<MethodId, Link>>,
    rx: Mutex<HashMap<MethodId, RxStats>>,
    client: Mutex<HashMap<MethodId, mpsc::UnboundedSender<ClientMsg>>>,
    events: mpsc::UnboundedSender<Event>,
    epoch: Instant,
    pub cancel: CancellationToken,
    /// The PC's testing queue ([`Engine::queue`]).
    pub slots: Slots,
}

impl Engine {
    pub fn new(role: Role, token: Option<String>, events: mpsc::UnboundedSender<Event>, cancel: CancellationToken) -> Arc<Engine> {
        let token = token.unwrap_or_else(|| wire::rand_hex(16));
        Arc::new(Engine {
            role,
            my_key: wire::key_for(&token),
            token,
            peer_keys: Mutex::default(),
            peer_tokens: Mutex::default(),
            pending: Mutex::default(),
            results: Mutex::default(),
            links: Mutex::default(),
            rx: Mutex::default(),
            client: Mutex::default(),
            events,
            epoch: Instant::now(),
            cancel,
            slots: Slots::new(TEST_SLOTS),
        })
    }

    /// Runs `test`, the availability test of `id`, through the testing queue: on the PC it waits
    /// for one of the [`TEST_SLOTS`] behind every test queued before it (reported queued, then
    /// testing, then done); the phone's side runs at once, as the phone app does. Await the
    /// returned futures together in the order made (`join_all` polls them in order, and the
    /// queue is first come, first served).
    pub fn queue(self: &Arc<Self>, id: MethodId, test: crate::BoxFut<()>) -> crate::BoxFut<()> {
        let pc = self.role == Role::Pc;
        if pc {
            let _ = self.events.send(Event::Attempt { id: id.clone(), state: Attempt::Queued });
        }
        let me = self.clone();
        Box::pin(async move {
            let slot = if pc { Some(me.slots.take().await) } else { None };
            if pc {
                let _ = me.events.send(Event::Attempt { id: id.clone(), state: Attempt::Testing });
            }
            // one failing test never stops the others
            if let Err(e) = tokio::spawn(test).await {
                me.fail(&id, format!("internal error: {e}"));
            }
            drop(slot);
            if pc {
                let _ = me.events.send(Event::Attempt { id, state: Attempt::Done });
            }
        })
    }

    pub fn log(&self, s: impl Into<String>) {
        let _ = self.events.send(Event::Log(s.into()));
    }

    pub fn set_peer_token(&self, set: Set, token: &str) {
        self.peer_keys.lock().unwrap().insert(set, wire::key_for(token));
        self.peer_tokens.lock().unwrap().insert(set, token.to_string());
    }

    pub fn peer_token(&self, set: Set) -> Option<String> {
        self.peer_tokens.lock().unwrap().get(&set).cloned()
    }

    fn peer_key(&self, set: Set) -> Option<[u8; 32]> {
        self.peer_keys.lock().unwrap().get(&set).copied()
    }

    pub fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    // ---------------------------------------------------------------- results

    pub fn results(&self) -> BTreeMap<MethodId, MethodState> {
        self.results.lock().unwrap().clone()
    }

    pub fn state(&self, id: &MethodId) -> MethodState {
        self.results.lock().unwrap().get(id).cloned().unwrap_or_default()
    }

    pub fn clear_out(&self) {
        for s in self.results.lock().unwrap().values_mut() {
            s.out = None;
        }
    }

    fn set_out(&self, id: &MethodId, status: Status, detail: String, iface: Option<String>) {
        {
            let mut r = self.results.lock().unwrap();
            let st = r.entry(id.clone()).or_default();
            let cur = st.out.as_ref().map(|d| d.status);
            let take = match status {
                Status::Ok | Status::Relay => true,
                Status::Fail => !matches!(cur, Some(Status::Ok | Status::Relay)),
                Status::Na => cur.is_none(),
            };
            if !take {
                return;
            }
            st.out = Some(DirResult { status, detail: detail.clone(), iface: iface.clone() });
        }
        let _ = self.events.send(Event::Result { id: id.clone(), dir: Dir::Out, status, detail, iface });
    }

    pub fn ok(&self, id: &MethodId, detail: impl Into<String>, iface: Option<String>) {
        self.set_out(id, Status::Ok, detail.into(), iface)
    }

    pub fn relay(&self, id: &MethodId, detail: impl Into<String>) {
        self.set_out(id, Status::Relay, detail.into(), None)
    }

    pub fn fail(&self, id: &MethodId, detail: impl Into<String>) {
        let mut d: String = detail.into();
        if d.len() > 400 {
            let mut cut = 400;
            while !d.is_char_boundary(cut) {
                cut -= 1;
            }
            d.truncate(cut);
        }
        self.set_out(id, Status::Fail, d, None)
    }

    pub fn na(&self, id: &MethodId, detail: impl Into<String>) {
        self.set_out(id, Status::Na, detail.into(), None)
    }

    fn inbound(&self, id: &MethodId, via: &str) {
        {
            let mut r = self.results.lock().unwrap();
            let st = r.entry(id.clone()).or_default();
            if st.inbound.is_some() {
                return;
            }
            st.inbound = Some(via.to_string());
        }
        let _ = self.events.send(Event::Result {
            id: id.clone(),
            dir: Dir::In,
            status: Status::Ok,
            detail: via.to_string(),
            iface: None,
        });
    }

    // ---------------------------------------------------------------- links

    pub fn keep_link(&self, id: &MethodId, link: Link) {
        self.links.lock().unwrap().entry(id.clone()).or_insert(link);
    }

    pub fn link(&self, id: &MethodId) -> Option<Link> {
        self.links.lock().unwrap().get(id).cloned()
    }

    // ---------------------------------------------------------------- dispatch

    /// Handles every P2P1 and P2PM line in `text` received on a session of `set`.
    pub fn dispatch(&self, set: Set, text: &str, via: &str, reply: &dyn Fn(String)) {
        for line in text.split(['\n', '\r']) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(f) = wire::parse_frame(line) {
                self.on_frame(set, &f, reply);
                continue;
            }
            let Some(p) = wire::parse_p2p1(line) else { continue };
            if p.from != self.role.peer() {
                continue;
            }
            let id = MethodId::new(set, p.method);
            if p.kind == "PING" && wire::mac_eq(p.mac, &wire::mac(&self.my_key, p.base)) {
                self.inbound(&id, via);
                reply(wire::make_msg(p.method, self.role.me(), "PONG", p.nonce, &self.my_key));
            } else if p.kind == "PONG" {
                let Some(pk) = self.peer_key(set) else { continue };
                if wire::mac_eq(p.mac, &wire::mac(&pk, p.base)) {
                    if let Some(tx) = self.pending.lock().unwrap().remove(p.nonce) {
                        let _ = tx.send(via.to_string());
                    }
                }
            }
        }
    }

    /// Sends PING through `tx` every `interval` until a PONG arrives or `timeout` passes.
    /// Returns the PONG's `via`.
    pub async fn ping(&self, set: Set, method: &str, tx: &LinkTx, timeout: Duration, interval: Duration) -> Option<String> {
        let pk = self.peer_key(set)?;
        let nonce = wire::rand_hex(8);
        let (otx, mut orx) = oneshot::channel();
        self.pending.lock().unwrap().insert(nonce.clone(), otx);
        let msg = wire::make_msg(method, self.role.me(), "PING", &nonce, &pk);
        let end = Instant::now() + timeout;
        let mut got = None;
        while Instant::now() < end && !self.cancel.is_cancelled() {
            let _ = tx.send(msg.clone()).await;
            let wait = interval.min(end.saturating_duration_since(Instant::now()));
            tokio::select! {
                r = &mut orx => { got = r.ok(); break; }
                _ = tokio::time::sleep(wait) => {}
                _ = self.cancel.cancelled() => break,
            }
        }
        self.pending.lock().unwrap().remove(&nonce);
        got
    }

    /// Runs every candidate of one method at once; OK if any got a PONG.
    pub async fn multi(&self, id: &MethodId, items: crate::Attempts, iface: Option<String>) {
        if items.is_empty() {
            self.fail(id, "no candidate addresses");
            return;
        }
        let labels: Vec<String> = items.iter().map(|x| x.0.clone()).collect();
        let res = futures_util::future::join_all(items.into_iter().map(|x| x.1)).await;
        let (mut oks, mut bad) = (Vec::new(), Vec::new());
        for (label, r) in labels.into_iter().zip(res) {
            match r {
                Ok(Some(v)) => oks.push(format!("{label} <- {v}")),
                Ok(None) => bad.push(format!("{label}: no PONG")),
                Err(e) => bad.push(format!("{label}: {e}")),
            }
        }
        if oks.is_empty() {
            self.fail(id, bad.join("; "));
        } else {
            self.ok(id, oks.join("; "), iface);
        }
    }

    // ---------------------------------------------------------------- measurement

    /// Clears the receive counters of a method before a measurement.
    pub fn measure_reset(&self, id: &MethodId) {
        self.rx.lock().unwrap().insert(id.clone(), RxStats::default());
    }

    /// Registers this side as the measurement client; echo replies and the report arrive on
    /// the receiver.
    pub fn client_route(&self, id: &MethodId) -> mpsc::UnboundedReceiver<ClientMsg> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.client.lock().unwrap().insert(id.clone(), tx);
        rx
    }

    pub fn client_unroute(&self, id: &MethodId) {
        self.client.lock().unwrap().remove(id);
    }

    fn on_frame(&self, set: Set, f: &wire::Frame<'_>, reply: &dyn Fn(String)) {
        // the phone may name the cross-network data channels x-webrtc / x-webrtcu
        let name = f.method().strip_prefix("x-").unwrap_or(f.method());
        let id = MethodId::new(set, name);
        match *f {
            wire::Frame::Echo { method, seq, ms } => reply(wire::echo_reply(method, seq, ms)),
            wire::Frame::EchoReply { seq, .. } => {
                if let Some(tx) = self.client.lock().unwrap().get(&id) {
                    let _ = tx.send(ClientMsg::Echo(seq));
                }
            }
            wire::Frame::Report { received, reordered, duplicated, bytes, stall_ms, .. } => {
                if let Some(tx) = self.client.lock().unwrap().get(&id) {
                    let _ = tx.send(ClientMsg::Report { received, reordered, duplicated, bytes, stall_ms });
                }
            }
            wire::Frame::SweepStart { step, seq0, count, .. } => {
                let mut rx = self.rx.lock().unwrap();
                let st = rx.entry(id).or_default();
                if step == 0 {
                    // a new round starts: forget the previous round's steps and arrivals
                    st.sweep = SweepRx::default();
                } else {
                    st.sweep.steps.insert(step, StepDef { seq0, count });
                }
            }
            wire::Frame::SweepQuery { method, step } => {
                let g = self.sweep_stats(&id, step);
                reply(wire::sweep_report(method, step, &g));
            }
            wire::Frame::SweepReport { step, g, .. } => {
                if let Some(tx) = self.client.lock().unwrap().get(&id) {
                    let _ = tx.send(ClientMsg::Sweep { step, g });
                }
            }
            wire::Frame::Load { seq, len, ms, .. } => {
                let now = Instant::now();
                let mut rx = self.rx.lock().unwrap();
                let st = rx.entry(id).or_default();
                if !st.sweep.steps.is_empty() {
                    let arrive = crate::coord::unix_ms_f64();
                    st.sweep.arr.push((seq, arrive - ms, arrive, len));
                }
                if let Some(l) = st.last {
                    st.max_gap = st.max_gap.max(now - l);
                }
                st.first.get_or_insert(now);
                st.last = Some(now);
                st.bytes += len as u64;
                if !st.seen.insert(seq) {
                    st.duplicated += 1;
                } else if st.max_seq.is_some_and(|m| seq < m) {
                    st.reordered += 1;
                }
                st.max_seq = Some(st.max_seq.map_or(seq, |m| m.max(seq)));
            }
            wire::Frame::Summary { method, .. } => {
                let i = self.rx_in(&id);
                reply(wire::report(
                    method,
                    i.received.unwrap_or(0),
                    i.reordered.unwrap_or(0),
                    i.duplicated.unwrap_or(0),
                    i.bytes.unwrap_or(0),
                    i.stall_max_ms.unwrap_or(0.0),
                ));
            }
        }
    }

    /// What arrived for one sweep step (the receiver half of the rate sweep).
    pub fn sweep_stats(&self, id: &MethodId, step: u64) -> wire::SweepStats {
        let rx = self.rx.lock().unwrap();
        let Some(st) = rx.get(id) else { return wire::SweepStats::default() };
        let Some(def) = st.sweep.steps.get(&step) else { return wire::SweepStats::default() };
        let end = def.seq0.saturating_add(def.count);
        let open = def.count >= (1 << 40);
        let mut a: Vec<&(u64, f64, f64, usize)> = st.sweep.arr.iter().filter(|x| x.0 >= def.seq0 && x.0 < end).collect();
        let mut g = wire::SweepStats::default();
        if a.is_empty() {
            g.expected = if open { 0 } else { def.count };
            return g;
        }
        let mut seen = HashSet::new();
        let mut hi: Option<u64> = None;
        let mut depth = 0u64;
        for x in &a {
            if let Some(h) = hi {
                if x.0 < h {
                    depth = depth.max(h - x.0);
                }
            }
            hi = Some(hi.map_or(x.0, |h| h.max(x.0)));
            seen.insert(x.0);
        }
        let max_seq = hi.unwrap_or(def.seq0);
        g.expected = if open { max_seq - def.seq0 + 1 } else { def.count };
        g.received = seen.len() as u64;
        let mut seqs: Vec<u64> = seen.into_iter().collect();
        seqs.sort_unstable();
        let mut next = def.seq0;
        let mut runs = 0;
        for s in &seqs {
            if *s > next {
                runs += 1;
            }
            next = *s + 1;
        }
        if !open && next < end {
            runs += 1;
        }
        g.runs = runs;
        g.reorder = depth;
        let owd: Vec<f64> = a.iter().map(|x| x.1).collect();
        g.owd_p50 = linkxfer::stats::percentile(&owd, 0.5).unwrap_or(0.0);
        g.owd_p90 = linkxfer::stats::percentile(&owd, 0.9).unwrap_or(0.0);
        a.sort_by(|x, y| x.2.total_cmp(&y.2));
        g.gap_ms = a.windows(2).map(|w| w[1].2 - w[0].2).fold(0.0, f64::max);
        g.span_ms = a.last().map_or(0.0, |l| l.2) - a.first().map_or(0.0, |f| f.2);
        g.bytes = a.iter().map(|x| x.3 as u64).sum();
        g
    }

    /// What this side received as the measurement server so far.
    pub fn rx_in(&self, id: &MethodId) -> crate::measure::InGroup {
        let rx = self.rx.lock().unwrap();
        let Some(st) = rx.get(id) else { return crate::measure::InGroup::default() };
        crate::measure::InGroup {
            received: Some(st.seen.len() as u64),
            reordered: Some(st.reordered),
            duplicated: Some(st.duplicated),
            bytes: Some(st.bytes),
            stall_max_ms: Some(st.max_gap.as_secs_f64() * 1000.0),
        }
    }
}

/// Reads lines from a stream into the engine and writes what is sent on the returned channel.
/// The task ends when either side closes or the engine is cancelled.
pub fn spawn_lines<S>(eng: Arc<Engine>, set: Set, stream: S, via: String) -> mpsc::Sender<String>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<String>(256);
    let cancel = eng.cancel.clone();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        loop {
            let s = tokio::select! {
                s = rx.recv() => s,
                _ = c2.cancelled() => None,
            };
            let Some(mut s) = s else { break };
            s.push('\n');
            if wr.write_all(s.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    let reply_tx = tx.clone();
    tokio::spawn(async move {
        let mut r = BufReader::with_capacity(64 * 1024, rd);
        let mut buf = Vec::with_capacity(2048);
        loop {
            buf.clear();
            let n = tokio::select! {
                n = r.read_until(b'\n', &mut buf) => n,
                _ = cancel.cancelled() => break,
            };
            match n {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    let tx = reply_tx.clone();
                    eng.dispatch(set, &line, &via, &move |s| {
                        let _ = tx.try_send(s);
                    });
                }
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Arc<Engine>, Arc<Engine>, mpsc::UnboundedReceiver<Event>, mpsc::UnboundedReceiver<Event>) {
        let (t1, r1) = mpsc::unbounded_channel();
        let (t2, r2) = mpsc::unbounded_channel();
        let pc = Engine::new(Role::Pc, None, t1, CancellationToken::new());
        let ph = Engine::new(Role::Phone, None, t2, CancellationToken::new());
        pc.set_peer_token(Set::Same, &ph.token);
        ph.set_peer_token(Set::Same, &pc.token);
        (pc, ph, r1, r2)
    }

    #[tokio::test]
    async fn ping_pong_both_ways_and_bad_mac() {
        let (pc, ph, _r1, _r2) = pair();
        let ph2 = ph.clone();
        let pc2 = pc.clone();
        // the phone answers whatever the PC sends and hands the PONG back to the PC
        let tx = LinkTx::Fn(Arc::new(move |m: String| {
            let pc3 = pc2.clone();
            ph2.dispatch(Set::Same, &m, "fake", &move |r| pc3.dispatch(Set::Same, &r, "fake-phone", &|_| {}));
        }));
        let v = pc.ping(Set::Same, "tcp", &tx, Duration::from_secs(2), Duration::from_millis(100)).await;
        assert_eq!(v.as_deref(), Some("fake-phone"));
        assert!(ph.state(&MethodId::new(Set::Same, "tcp")).inbound.is_some());
        let msg = wire::make_msg("tcp", wire::PHONE, "PING", "00", &wire::key_for("wrong"));
        let got = Mutex::new(Vec::new());
        pc.dispatch(Set::Same, &msg, "x", &|s| got.lock().unwrap().push(s));
        assert!(got.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fail_does_not_override_ok() {
        let (pc, _ph, _r1, _r2) = pair();
        let id = MethodId::new(Set::Diff, "udp-host");
        pc.ok(&id, "a", None);
        pc.fail(&id, "b");
        pc.na(&id, "c");
        assert!(pc.state(&id).out_ok());
    }

    #[test]
    fn rx_counts_and_reports() {
        let (t, _r) = mpsc::unbounded_channel();
        let e = Engine::new(Role::Pc, None, t, CancellationToken::new());
        let id = MethodId::new(Set::Same, "udp");
        e.measure_reset(&id);
        for s in [0u64, 1, 3, 2, 3, 5] {
            e.dispatch(Set::Same, &wire::load("udp", s, 0), "x", &|_| {});
        }
        let got = Mutex::new(Vec::new());
        e.dispatch(Set::Same, &wire::summary("udp", 10, 12000), "x", &|s| got.lock().unwrap().push(s));
        e.dispatch(Set::Same, "P2PE|udp|4|1700000000123", "x", &|s| got.lock().unwrap().push(s));
        let got = got.into_inner().unwrap();
        assert!(got[0].starts_with("P2PR|udp|5|1|1|7200|"), "{}", got[0]);
        assert_eq!(got[1], "P2PF|udp|4|1700000000123");
        let mut r = e.client_route(&MethodId::new(Set::Diff, "webrtc"));
        e.dispatch(Set::Diff, "P2PF|x-webrtc|9|1", "x", &|_| {});
        assert_eq!(r.try_recv().unwrap(), ClientMsg::Echo(9));
    }
}
