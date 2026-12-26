//! The PC's side of a probe: coordination over the USB link, both method sets at once, the
//! measurements, the choice and the stored link.

use crate::ble::Stream;
use crate::coord::{unix_ms, Conn, Msg};
use crate::diff::Diff;
use crate::engine::{Dir, Engine, Event, Metrics, Role, Status};
use crate::measure::{Agg, Measured, RoundCfg};
use crate::MeasureMode;
use crate::methods::{consts, MethodId, Set, METHODS};
use crate::netinfo::{self, Adapter};
use crate::same::Same;
use crate::select::{self, Candidate, Selection};
use crate::side::SideOpts;
use crate::profiles::Profile;
use crate::store::{self, MediaLink, StoredLink};
use crate::tls::Cert;
use crate::{MethodReport, Outcome, Phase, PhoneDir, ProbeOpts, ProbeReport, Progress, ProgressFn, Transport, TransportChoice, UsedTransport};
use base64::Engine as _;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

/// What arrives from the phone at any time.
#[derive(Default)]
struct PhoneState {
    results: BTreeMap<MethodId, (Option<PhoneDir>, Option<PhoneDir>)>,
    metrics: HashMap<MethodId, Measured>,
    /// How many `done` messages the phone sent (one per run).
    done: usize,
}

struct Shared {
    phone: Mutex<PhoneState>,
    notify: Notify,
}

/// Why the coordination channel could not be opened; each case has its own advice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectError {
    /// No phone on the cable, or Apple's service is not answering.
    NoPhone(String),
    /// The phone is there but the Tetherly app is not open (nothing listens on the port).
    AppClosed(String),
    /// Apple Mobile Device Service (Apple Devices) is not installed or not running.
    ServiceMissing(String),
    /// The phone is on the cable but locked.
    PhoneLocked(String),
    /// The phone is on the cable but has not trusted this PC (no "Trust" tap yet).
    NotTrusted(String),
}

impl ConnectError {
    pub fn message(&self) -> &str {
        match self {
            ConnectError::NoPhone(m)
            | ConnectError::AppClosed(m)
            | ConnectError::ServiceMissing(m)
            | ConnectError::PhoneLocked(m)
            | ConnectError::NotTrusted(m) => m,
        }
    }
}

/// What lockdownd says about the phone without any pairing: two keys it answers to every client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CableState {
    Ready,
    Locked,
    NotTrusted,
    Unknown,
}

async fn lockdown_request(s: &mut tokio::net::TcpStream, xml: &str) -> Option<usb::plist::Node> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut m = Vec::with_capacity(4 + xml.len());
    m.extend_from_slice(&(xml.len() as u32).to_be_bytes());
    m.extend_from_slice(xml.as_bytes());
    s.write_all(&m).await.ok()?;
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await.ok()?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > 1 << 20 {
        return None;
    }
    let mut body = vec![0u8; n];
    s.read_exact(&mut body).await.ok()?;
    usb::plist::parse(&body)
}

/// Asks lockdownd (phone port 62078 through usbmux) `QueryType`, then `GetValue` of
/// `PasswordProtected` and `TrustedHostAttached`. Both are answered before any pairing, so this
/// never uses, reads or prints the pair record; only the reply values are looked at.
pub async fn phone_state(c: &usb::usbmux::aio::UsbmuxClient, device_id: i64) -> CableState {
    use usb::plist::{Node, Writer};
    let Ok((0, Some(mut s))) = c.connect(device_id, usb::lockdown::PORT).await else { return CableState::Unknown };
    let work = async {
        let q = Writer::default().kv("Label", "Tetherly").kv("Request", "QueryType").finish();
        lockdown_request(&mut s, &q).await?;
        let get = |key: &str| Writer::default().kv("Label", "Tetherly").kv("Key", key).kv("Request", "GetValue").finish();
        let locked = lockdown_request(&mut s, &get("PasswordProtected")).await?;
        let trusted = lockdown_request(&mut s, &get("TrustedHostAttached")).await?;
        let flag = |n: &Node| match n.get("Value") {
            Some(Node::Bool(b)) => Some(*b),
            Some(Node::Int(i)) => Some(*i != 0),
            _ => None,
        };
        Some(match (flag(&locked), flag(&trusted)) {
            (Some(true), _) => CableState::Locked,
            (_, Some(false)) => CableState::NotTrusted,
            (Some(false), Some(true)) => CableState::Ready,
            _ => CableState::Unknown,
        })
    };
    tokio::time::timeout(Duration::from_secs(4), work).await.ok().flatten().unwrap_or(CableState::Unknown)
}

/// The phone's `DeviceName` (the user-assigned name) and `UniqueDeviceID`, from lockdownd's
/// unpaired answers like [`phone_state`]: no pair record, no session. One short connection, for
/// naming the phone before the cable is otherwise used. `None` when it did not answer.
pub async fn phone_name(c: &usb::usbmux::aio::UsbmuxClient, device_id: i64) -> Option<(Option<String>, String)> {
    use usb::plist::Writer;
    let Ok((0, Some(mut s))) = c.connect(device_id, usb::lockdown::PORT).await else { return None };
    let work = async {
        let get = |key: &str| Writer::default().kv("Label", "Tetherly").kv("Key", key).kv("Request", "GetValue").finish();
        let name = value_text(&lockdown_request(&mut s, &get("DeviceName")).await?)?;
        let udid = lockdown_request(&mut s, &get("UniqueDeviceID")).await.as_ref().and_then(value_text);
        Some((udid, name))
    };
    tokio::time::timeout(Duration::from_secs(4), work).await.ok().flatten()
}

/// A `GetValue` reply's string `Value`, trimmed; `None` when empty or not a string.
fn value_text(reply: &usb::plist::Node) -> Option<String> {
    reply.get_string("Value").map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
}

pub async fn connect_typed(t: &Transport) -> Result<tokio::net::TcpStream, ConnectError> {
    match t {
        Transport::Tcp { addr } => {
            tokio::net::TcpStream::connect(addr.as_str()).await.map_err(|e| ConnectError::AppClosed(format!("cannot reach the phone at {addr}: {e}")))
        }
        Transport::Usbmux { device_id } => {
            use usb::plist::Layout;
            use usb::usbmux::aio::{ident, UsbmuxClient};
            use usb::usbmux::KeyOrder;
            let c = UsbmuxClient::new(None, ident("Tetherly", KeyOrder::TypeFirst, Layout::Compact), Duration::from_secs(5));
            let devs = c.list_devices().await.map_err(|e| match &e {
                // nothing answers on csmuxd's port: no phone on Tetherly's driver yet
                usb::usbmux::aio::UsbmuxError::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
                    ConnectError::ServiceMissing("The cable service (csmuxd) is not running: plug the iPhone in and accept the driver prompt".into())
                }
                _ => ConnectError::NoPhone(format!("csmuxd: {e}")),
            })?;
            let dev = match device_id {
                Some(id) => devs.iter().find(|d| d.device_id == *id),
                None => devs.iter().find(|d| d.is_usb()),
            }
            .ok_or_else(|| ConnectError::NoPhone("no phone connected by USB".into()))?;
            match c.connect(dev.device_id, consts::COORD_PORT).await.map_err(|e| ConnectError::NoPhone(e.to_string()))? {
                (0, Some(s)) => Ok(s),
                (2, _) => Err(ConnectError::NoPhone("the phone is not attached any more".into())),
                (n, _) => {
                    // the phone is on the cable: is it locked, or does it not trust this PC yet?
                    match phone_state(&c, dev.device_id).await {
                        CableState::Locked => Err(ConnectError::PhoneLocked("the iPhone is locked: unlock it".into())),
                        CableState::NotTrusted => Err(ConnectError::NotTrusted("the iPhone does not trust this PC yet: unlock it and tap Trust".into())),
                        _ => Err(ConnectError::AppClosed(format!(
                            "the Tetherly app is not listening on the phone (usbmux answered {n} for port {}); open the app",
                            consts::COORD_PORT
                        ))),
                    }
                }
            }
        }
    }
}

/// Why the control channel could not be opened over the allowed transports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// Wired only, and no phone on the cable.
    NoCable(String),
    /// The phone is on the cable but the app is not open.
    AppClosed(String),
    /// Bluetooth only (or no cable allowed), and the phone does not answer over Bluetooth.
    NoBluetooth(String),
    /// Auto: neither worked.
    Neither { cable: String, bluetooth: String },
    /// Apple Mobile Device Service is missing (wired only).
    ServiceMissing(String),
    /// The phone is on the cable but locked.
    PhoneLocked(String),
    /// The phone is on the cable but does not trust this PC.
    NotTrusted(String),
    /// The supplied coordination stream ([`ProbeOpts::coord`]) could not be opened.
    NoLink(String),
}

impl OpenError {
    pub fn message(&self) -> String {
        match self {
            OpenError::NoCable(m)
            | OpenError::AppClosed(m)
            | OpenError::NoBluetooth(m)
            | OpenError::ServiceMissing(m)
            | OpenError::PhoneLocked(m)
            | OpenError::NotTrusted(m)
            | OpenError::NoLink(m) => m.clone(),
            OpenError::Neither { cable, bluetooth } => format!("no cable and Bluetooth not reachable (cable: {cable}; Bluetooth: {bluetooth})"),
        }
    }
}

async fn open_cable(t: &Transport) -> Result<Stream, ConnectError> {
    let s = connect_typed(t).await?;
    let _ = s.set_nodelay(true);
    Ok(Box::new(s))
}

async fn open_ble(opts: &ProbeOpts) -> Result<Stream, String> {
    let ble = opts.ble.as_ref().ok_or("Bluetooth is not available in this build")?;
    let link = tokio::time::timeout(Duration::from_secs(25), ble.connect()).await.map_err(|_| "the phone did not answer over Bluetooth".to_string())??;
    Ok(crate::ble::bridge(link))
}

/// Opens the control channel on the transport `opts.choice` allows. Auto tries Bluetooth first
/// (when a connector is set) and falls back to the cable.
pub async fn open(opts: &ProbeOpts) -> Result<(Stream, UsedTransport), OpenError> {
    if let Some(c) = &opts.coord {
        return c.open().await.map(|s| (s, UsedTransport::DataLink)).map_err(OpenError::NoLink);
    }
    match opts.choice {
        TransportChoice::Wired => open_cable(&opts.transport).await.map(|s| (s, UsedTransport::Cable)).map_err(wired_err),
        TransportChoice::Bluetooth => open_ble(opts).await.map(|s| (s, UsedTransport::Bluetooth)).map_err(OpenError::NoBluetooth),
        TransportChoice::Auto => {
            let ble_err = if opts.ble.is_some() {
                match open_ble(opts).await {
                    Ok(s) => return Ok((s, UsedTransport::Bluetooth)),
                    Err(e) => e,
                }
            } else {
                "Bluetooth is not available in this build".to_string()
            };
            match open_cable(&opts.transport).await {
                Ok(s) => Ok((s, UsedTransport::Cable)),
                // a phone that answers on the cable (locked, untrusted, app closed) is actionable
                Err(ConnectError::AppClosed(m)) => Err(OpenError::AppClosed(m)),
                Err(ConnectError::PhoneLocked(m)) => Err(OpenError::PhoneLocked(m)),
                Err(ConnectError::NotTrusted(m)) => Err(OpenError::NotTrusted(m)),
                // no cable at all, or no Apple service: with Bluetooth allowed the cable is simply not an option
                Err(ConnectError::ServiceMissing(m)) if opts.ble.is_none() => Err(OpenError::ServiceMissing(m)),
                Err(ConnectError::NoPhone(m)) if opts.ble.is_none() => Err(OpenError::NoCable(m)),
                Err(ConnectError::NoPhone(m) | ConnectError::ServiceMissing(m)) => Err(OpenError::Neither { cable: m, bluetooth: ble_err }),
            }
        }
    }
}

fn wired_err(e: ConnectError) -> OpenError {
    match e {
        ConnectError::NoPhone(m) => OpenError::NoCable(m),
        ConnectError::AppClosed(m) => OpenError::AppClosed(m),
        ConnectError::ServiceMissing(m) => OpenError::ServiceMissing(m),
        ConnectError::PhoneLocked(m) => OpenError::PhoneLocked(m),
        ConnectError::NotTrusted(m) => OpenError::NotTrusted(m),
    }
}

pub async fn connect(t: &Transport) -> Result<tokio::net::TcpStream, String> {
    connect_typed(t).await.map_err(|e| e.message().to_string())
}

fn emit(p: &ProgressFn, x: Progress) {
    p(x);
}

fn phase(p: &ProgressFn, ph: Phase, msg: impl Into<String>) {
    emit(p, Progress::Phase { phase: ph, message: msg.into() });
}

/// Every engine event: to the phone as `result`, to the UI as progress, server metrics kept.
/// Each method the PC's own test reached the phone with goes to `works` the moment it does.
fn spawn_pump<S>(mut rx: mpsc::UnboundedReceiver<Event>, conn: Arc<Conn<S>>, progress: ProgressFn, side: &'static str, log: Arc<Mutex<Vec<String>>>, works: mpsc::UnboundedSender<MethodId>)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                Event::Result { id, dir, status, detail, iface } => {
                    if status == Status::Na && detail.is_empty() {
                        continue;
                    }
                    let ok = matches!(status, Status::Ok | Status::Relay);
                    let m = Msg::Result {
                        method: id.name.clone(),
                        set: id.set.as_str().into(),
                        dir: if dir == Dir::Out { "out" } else { "in" }.into(),
                        ok,
                        detail: detail.clone(),
                        iface: iface.clone(),
                        status: Some(status_word(status).into()),
                        relay: (status == Status::Relay).then_some(true),
                    };
                    let _ = conn.send(&m).await;
                    // either direction: a method the phone reached the PC with is tried too
                    if status == Status::Ok {
                        let _ = works.send(id.clone());
                    }
                    emit(&progress, Progress::Method { side: side.into(), set: id.set, method: id.name, dir, status, detail, iface });
                }
                Event::Attempt { id, state } => emit(&progress, Progress::Attempt { set: id.set, method: id.name, state }),
                Event::Log(s) => {
                    log.lock().unwrap().push(s.clone());
                    emit(&progress, Progress::Log { line: s });
                }
            }
        }
    });
}

fn phone_dir(ok: bool, relay: Option<bool>, detail: String, iface: Option<String>) -> PhoneDir {
    PhoneDir { ok, relay: relay.unwrap_or(false), detail, iface }
}

/// What the coordination runs over, for messages ("the phone closed {this}").
fn carrier_text(via: UsedTransport) -> &'static str {
    match via {
        UsedTransport::Cable => "the USB link",
        UsedTransport::Bluetooth => "the Bluetooth link",
        UsedTransport::DataLink => "the probe channel",
    }
}

/// Reads the phone's messages: results and metrics land in `shared`, blobs and WebRTC offers in
/// the second channel (they come any time during the run, and a wait for an ack must not eat
/// them), the rest in the first.
fn spawn_reader<S>(conn: Arc<Conn<S>>, shared: Arc<Shared>, progress: ProgressFn, via: UsedTransport) -> (mpsc::UnboundedReceiver<Msg>, mpsc::UnboundedReceiver<Msg>)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    let (xtx, xrx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let m = match conn.recv().await {
                Ok(Some(m)) => m,
                _ => {
                    let _ = tx.send(Msg::Error { msg: format!("the phone closed {}", carrier_text(via)) });
                    shared.notify.notify_waiters();
                    break;
                }
            };
            match m {
                Msg::Result { method, set, dir, ok, detail, iface, status, relay } => {
                    let relay = relay.or_else(|| status.as_deref().map(|s| s.eq_ignore_ascii_case("relay")));
                    let method = method.strip_prefix("x-").unwrap_or(&method).to_string();
                    let Some(set) = Set::parse(&set).or_else(|| guess_set(&method)) else { continue };
                    let id = MethodId::new(set, &method);
                    let d = phone_dir(ok, relay, detail.clone(), iface.clone());
                    {
                        let mut p = shared.phone.lock().unwrap();
                        let e = p.results.entry(id.clone()).or_default();
                        let slot = if dir == "in" { &mut e.1 } else { &mut e.0 };
                        // an OK is never overwritten by a later failure
                        if !slot.as_ref().is_some_and(|x| x.ok) {
                            *slot = Some(d);
                        }
                    }
                    let status = if !ok {
                        Status::Fail
                    } else if relay == Some(true) {
                        Status::Relay
                    } else {
                        Status::Ok
                    };
                    let dir = if dir == "in" { Dir::In } else { Dir::Out };
                    emit(&progress, Progress::Method { side: "phone".into(), set, method, dir, status, detail, iface });
                }
                Msg::Metrics { method, set, m, .. } => {
                    let set = Set::parse(&set).or_else(|| method.starts_with("x-").then_some(Set::Diff)).or_else(|| guess_set(&method));
                    if let Some(set) = set {
                        let method = method.strip_prefix("x-").unwrap_or(&method).to_string();
                        shared.phone.lock().unwrap().metrics.insert(MethodId::new(set, &method), m);
                        shared.notify.notify_waiters();
                    }
                }
                Msg::Done { .. } => {
                    shared.phone.lock().unwrap().done += 1;
                    shared.notify.notify_waiters();
                }
                m @ (Msg::Blob { .. } | Msg::Rtc { .. }) => {
                    let _ = xtx.send(m);
                }
                other => {
                    let _ = tx.send(other);
                }
            }
        }
    });
    (rx, xrx)
}

/// Older phone builds may leave out `set`: a name that exists in one set only is unambiguous;
/// webrtc and webrtcu without a set count as same-network.
fn guess_set(name: &str) -> Option<Set> {
    if crate::methods::find(Set::Same, name).is_some() {
        Some(Set::Same)
    } else if crate::methods::find(Set::Diff, name).is_some() {
        Some(Set::Diff)
    } else {
        None
    }
}

async fn wait_msg<F: Fn(&Msg) -> bool>(rx: &mut mpsc::UnboundedReceiver<Msg>, t: Duration, f: F) -> Result<Msg, String> {
    let end = tokio::time::Instant::now() + t;
    loop {
        match tokio::time::timeout_at(end, rx.recv()).await {
            Err(_) => return Err("the phone did not answer in time".into()),
            Ok(None) => return Err("the coordination channel closed".into()),
            Ok(Some(Msg::Error { msg })) => return Err(msg),
            Ok(Some(m)) if f(&m) => return Ok(m),
            Ok(Some(_)) => {}
        }
    }
}

struct PcSide {
    same: Option<Arc<Same>>,
    diff: Arc<Diff>,
}

/// The whole PC flow on an open coordination stream.
pub async fn run<S>(opts: ProbeOpts, stream: S, via: UsedTransport, progress: ProgressFn, cancel: CancellationToken) -> ProbeReport
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let started = unix_ms();
    let conn = Arc::new(Conn::new(stream));
    let shared = Arc::new(Shared { phone: Mutex::default(), notify: Notify::new() });
    let (etx, erx) = mpsc::unbounded_channel();
    let eng_cancel = cancel.child_token();
    // a run dropped mid-way (superseded by a newer one) still stops its listeners and mDNS
    // advertisement: left running they answered the next run's tests with this run's token
    let _stop = eng_cancel.clone().drop_guard();
    let eng = Engine::new(Role::Pc, None, etx, eng_cancel.clone());
    let log = Arc::new(Mutex::new(Vec::new()));
    let (wtx, wrx) = mpsc::unbounded_channel();
    spawn_pump(erx, conn.clone(), progress.clone(), "pc", log.clone(), wtx);
    let (msgs, xmsgs) = spawn_reader(conn.clone(), shared.clone(), progress.clone(), via);
    let mut side: Option<PcSide> = None;
    let flow = flow(&opts, &conn, &shared, &eng, msgs, xmsgs, wrx, &progress, &mut side);
    let res = tokio::select! {
        r = flow => r,
        _ = cancel.cancelled() => Err(FlowEnd::Cancelled),
    };
    let report = build_report(&opts, res, &eng, &shared, side.as_ref(), started, &log);
    let _ = conn.send(&Msg::Bye).await;
    eng_cancel.cancel();
    emit(&progress, Progress::Finished { outcome: report.outcome, message: report.message.clone() });
    report
}

enum FlowEnd {
    Cancelled,
    Failed(String),
}

type FlowOk = (Selection, BTreeMap<MethodId, Metrics>, Option<StoredLink>, Option<Profile>);

#[allow(clippy::too_many_arguments)]
async fn flow<S>(
    opts: &ProbeOpts,
    conn: &Arc<Conn<S>>,
    shared: &Arc<Shared>,
    eng: &Arc<Engine>,
    mut msgs: mpsc::UnboundedReceiver<Msg>,
    mut xmsgs: mpsc::UnboundedReceiver<Msg>,
    mut works: mpsc::UnboundedReceiver<MethodId>,
    progress: &ProgressFn,
    side_out: &mut Option<PcSide>,
) -> Result<FlowOk, FlowEnd>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let fail = |e: String| FlowEnd::Failed(e);
    phase(progress, Phase::Preparing, "reading adapters, certificate, cross-network setup");
    let so = Arc::new(opts.side.clone());
    let table = so.adapters.clone().unwrap_or_else(netinfo::adapters);
    let cert = Cert::generate("win").map_err(fail)?;
    let diff = Diff::start(eng.clone(), so.clone(), Some(cert.clone()), &table).await;
    let d2 = diff.clone();
    let diff_setup = tokio::spawn(async move { d2.setup().await });

    phase(progress, Phase::Connecting, "hello over the coordination link");
    let listing = opts.mode == Some(MeasureMode::UltraQuick);
    // "list" tells the phone no choice follows (older phones ignore it and report a missing choice)
    let mode = listing.then(|| "list".to_string());
    conn.send(&Msg::Hello { v: crate::coord::VERSION, role: "pc".into(), profiles: Some(crate::coord::PROFILES_VERSION), mode })
        .await
        .map_err(|e| fail(e.to_string()))?;
    let phone_profiles = match wait_msg(&mut msgs, opts.hello_timeout, |m| matches!(m, Msg::Hello { .. })).await.map_err(fail)? {
        Msg::Hello { v, role, profiles, .. } if v == crate::coord::VERSION && role == "phone" => profiles.unwrap_or(0) >= 1,
        Msg::Hello { v, role, .. } => return Err(fail(format!("unexpected hello from the phone (v {v}, role {role})"))),
        _ => unreachable!(),
    };

    phase(progress, Phase::Exchanging, "exchanging connection details");
    // the phone sends each set's details the moment that set is ready: the same-network ones
    // within a second or two, the cross-network ones after its STUN and port mapping, WebRTC
    // offers on their own. Each set starts testing as soon as both sides' details for it are in.
    let first = match tokio::time::timeout(opts.blob_timeout, xmsgs.recv()).await {
        Ok(Some(Msg::Blob { side, data })) if side == "phone" => data,
        Ok(Some(_)) | Err(_) => {
            diff_setup.abort();
            return Err(fail("the phone sent no connection details".into()));
        }
        Ok(None) => {
            diff_setup.abort();
            // the reader's reason (the carrier closed) is the useful one
            let why = match msgs.try_recv() {
                Ok(Msg::Error { msg }) => msg,
                _ => "the coordination channel closed".to_string(),
            };
            return Err(fail(why));
        }
    };
    let secs = opts.secs;
    let window = Duration::from_secs(secs.saturating_sub(10).clamp(15, 90));
    // the testing queue runs the PC's tests a few at a time, so the whole takes longer than one
    // window: bounded well past it (a test that waits its turn still ends on its own timeouts)
    let bound = Duration::from_secs(secs * 3 + 30);
    let mut ex = Exchange {
        conn: conn.clone(),
        eng: eng.clone(),
        so: so.clone(),
        cert: cert.clone(),
        table: table.clone(),
        diff: diff.clone(),
        diff_setup: Some(diff_setup),
        same: None,
        same_seen: false,
        diff_seen: false,
        runs: tokio::task::JoinSet::new(),
        sent: 0,
        secs,
        window,
        bound,
    };
    phase(progress, Phase::Probing, "trying every method");
    ex.blob(first).await.map_err(fail)?;
    let t0 = unix_ms();
    let _ = conn.send(&Msg::Clock { pc_ms: t0, phone_ms: None }).await;
    // each method that works is announced the moment its test passes, while the others are
    // still tested: the app speed tests it now, not after the whole availability phase
    let mut found = Found { early: None, announced: Default::default(), want_early: !listing && phone_profiles && opts.profile.is_some(), first_same: None, first_ok: None };
    let started = tokio::time::Instant::now();
    // the phone's cross-network details are waited for this long at most
    let diff_by = started + window;
    let mut cut_early = false;
    loop {
        // the early end: a method that carries data works (either set), the rest get a grace
        let cut = opts.early_end.zip(found.first_ok).map(|(g, at)| at + g);
        if cut.is_some_and(|c| tokio::time::Instant::now() >= c) {
            cut_early = !ex.runs.is_empty() || !ex.diff_seen;
            break;
        }
        let waiting_diff = !ex.diff_seen && tokio::time::Instant::now() < diff_by;
        if ex.runs.is_empty() && !waiting_diff {
            break;
        }
        let next = [cut, waiting_diff.then_some(diff_by), Some(started + bound)].into_iter().flatten().min().unwrap_or(started + bound);
        if tokio::time::Instant::now() >= started + bound {
            break;
        }
        let ctx = WorksCtx { opts, conn, shared, eng, same: ex.same.as_ref(), diff: &diff, cert: &cert, table: &table, progress };
        tokio::select! {
            Some(_) = ex.runs.join_next(), if !ex.runs.is_empty() => {}
            Some(id) = works.recv() => on_works(&ctx, id, &mut found, &mut msgs).await?,
            m = xmsgs.recv() => match m {
                Some(Msg::Blob { side, data }) if side == "phone" => ex.blob(data).await.map_err(fail)?,
                Some(Msg::Rtc { set, sdp }) => ex.rtc(&set, sdp).await,
                Some(_) => {}
                None => {
                    let why = match msgs.try_recv() {
                        Ok(Msg::Error { msg }) => msg,
                        _ => "the coordination channel closed".to_string(),
                    };
                    return Err(fail(why));
                }
            },
            _ = tokio::time::sleep_until(next) => {}
        }
    }
    if cut_early {
        eng.log(format!("a method that carries data works: the probing phase ends early ({} s after it)", opts.early_end.unwrap_or_default().as_secs()));
    } else if !ex.diff_seen {
        eng.log("the phone sent no cross-network details in time".to_string());
    }
    // tests still going stop here; the phone ends its own when its window ends
    ex.runs.abort_all();
    while ex.runs.join_next().await.is_some() {}
    let same = ex.same.clone();
    *side_out = Some(PcSide { same: same.clone(), diff: diff.clone() });
    if same.is_none() {
        for m in METHODS.iter().filter(|m| m.set == Set::Same) {
            if so.wants(&MethodId::new(Set::Same, m.name)) {
                eng.fail(&MethodId::new(Set::Same, m.name), "no shared network with the phone");
            }
        }
    }
    let ctx = WorksCtx { opts, conn, shared, eng, same: same.as_ref(), diff: &diff, cert: &cert, table: &table, progress };
    conn.send(&Msg::Done { id: 1 }).await.map_err(|e| fail(e.to_string()))?;
    // late PINGs and the phone's own results; cut short, only a moment (its window runs on)
    let wait = if cut_early { Duration::from_secs(1) } else { opts.done_timeout };
    let end = tokio::time::Instant::now() + wait;
    while shared.phone.lock().unwrap().done < ex.sent && tokio::time::Instant::now() < end {
        tokio::select! {
            _ = tokio::time::timeout_at(end, shared.notify.notified()) => {}
            Some(id) = works.recv() => on_works(&ctx, id, &mut found, &mut msgs).await?,
        }
    }
    tokio::time::sleep(Duration::from_millis(if cut_early { 100 } else { 500 })).await;
    while let Ok(id) = works.try_recv() {
        on_works(&ctx, id, &mut found, &mut msgs).await?;
    }
    if listing {
        let empty = Selection { kind: select::SelectionKind::NetworkUnavailable, chosen: None, media: None, ranking: vec![], plan: None };
        return Ok((empty, BTreeMap::new(), None, None));
    }

    let cands = candidates(eng, shared, &so);
    // the phone gets this run's profile (its token) before the measurement, so each method can
    // carry data links as soon as its first figure is in; the final profile replaces it. Sent
    // already when a method worked mid-run.
    let mut early: Option<String> = found.early.take();
    if let (Some(d), true, true, None) = (&opts.profile, phone_profiles, opts.measure_secs > 0, &early) {
        let first = cands.iter().find(|c| select::usable(c) && dialed(eng, &c.id).is_some());
        if let Some(c) = first {
            let link = stored_link(eng, shared, same.as_ref(), &diff, &cert, &table, &c.id, None, None, None);
            let p = crate::profiles::build_profile(d, Some(link)).await;
            conn.send(&Msg::Profile(p.wire(true))).await.map_err(|e| fail(e.to_string()))?;
            match wait_msg(&mut msgs, Duration::from_secs(5), |m| matches!(m, Msg::ProfileAck { id, .. } if *id == p.id)).await {
                Ok(Msg::ProfileAck { ok: true, .. }) => {
                    early = Some(d.id.clone());
                    emit(progress, Progress::Profile { profile: p });
                }
                Ok(Msg::ProfileAck { detail, .. }) => eng.log(format!("the phone did not store the early profile: {detail}")),
                Ok(_) => {}
                Err(e) => eng.log(format!("the phone did not acknowledge the early profile: {e}")),
            }
        }
    }
    phase(progress, Phase::Measuring, "measuring the methods that worked");
    let t_measure = std::time::Instant::now();
    let mut metrics = BTreeMap::new();
    if opts.measure_secs > 0 {
        let mode = opts.mode.unwrap_or(if opts.measure_secs <= 2 { MeasureMode::Quick } else { MeasureMode::Standard });
        metrics = measure_all(conn, shared, eng, same.as_ref(), &cands, mode, opts.measure_secs, progress, early.as_deref()).await;
    }
    let measure_s = t_measure.elapsed().as_secs_f64();
    let cands: Vec<Candidate> = cands.into_iter().map(|mut c| {
        c.metrics = metrics.get(&c.id).cloned();
        c
    }).collect();

    phase(progress, Phase::Choosing, "choosing the link");
    let mut sel = select::select_with(&cands, None, measure_s);
    // nothing measured: every path models alike, so the first same-network method that worked
    // is the choice (a direct path on the shared network beats a punched one)
    if metrics.is_empty() {
        if let Some((first, _)) = &found.first_same {
            if sel.chosen.as_ref().is_some_and(|c| c.set != Set::Same) {
                sel.chosen = Some(first.clone());
                sel.media = None;
            }
        }
    }
    let link = sel.chosen.as_ref().map(|id| stored_link(eng, shared, same.as_ref(), &diff, &cert, &table, id, sel.media.as_ref(), metrics.get(id), sel.plan.clone()));
    let choose = Msg::Choose {
        method: Some(sel.chosen.as_ref().map(|x| x.name.clone()).unwrap_or_else(|| "none".into())),
        set: sel.chosen.as_ref().map(|x| x.set.as_str().to_string()),
        addr: link.as_ref().and_then(|l| l.peer_addr.clone().or_else(|| l.local_ip.clone())),
        media: sel.media.as_ref().map(|x| x.name.clone()),
        link: link.as_ref().map(|l| l.public()),
    };
    conn.send(&choose).await.map_err(|e| fail(e.to_string()))?;
    if wait_msg(&mut msgs, Duration::from_secs(5), |m| matches!(m, Msg::Ack { of, .. } if of == "choose")).await.is_err() {
        eng.log("the phone did not acknowledge the choice".to_string());
    }
    // the profile this run makes goes to the phone right after the choice, so the phone can
    // match the network later without the cable
    let mut profile = None;
    if let Some(d) = &opts.profile {
        let p = crate::profiles::build_profile(d, link.clone()).await;
        if phone_profiles {
            conn.send(&Msg::Profile(p.wire(true))).await.map_err(|e| fail(e.to_string()))?;
            match wait_msg(&mut msgs, Duration::from_secs(5), |m| matches!(m, Msg::ProfileAck { id, .. } if *id == p.id)).await {
                Ok(Msg::ProfileAck { ok: false, detail, .. }) => eng.log(format!("the phone did not store the profile: {detail}")),
                Ok(_) => {}
                Err(e) => eng.log(format!("the phone did not acknowledge the profile: {e}")),
            }
        } else {
            eng.log("the phone app does not know profiles yet: update it".to_string());
        }
        profile = Some(p);
    }
    Ok((sel, metrics, link, profile))
}

/// What the run announced of the methods that worked so far.
struct Found {
    /// This run's profile id once the phone holds it (its token opens data links).
    early: Option<String>,
    announced: std::collections::HashSet<MethodId>,
    /// A full run whose phone stores profiles: the first method that works sends the profile.
    want_early: bool,
    /// The first same-network method that can carry data the PC reached, and when: it starts the
    /// early end, and is the choice when nothing was measured.
    first_same: Option<(MethodId, tokio::time::Instant)>,
    /// When the first method that can carry data worked, in either set: it starts the early end.
    first_ok: Option<tokio::time::Instant>,
}

/// The exchange as it goes on during the run: each set starts the moment both sides' details for
/// it are in (the PC's blob for that set, then its `run`), WebRTC offers are answered as they come.
struct Exchange<S> {
    conn: Arc<Conn<S>>,
    eng: Arc<Engine>,
    so: Arc<SideOpts>,
    cert: Cert,
    table: Vec<Adapter>,
    diff: Arc<Diff>,
    diff_setup: Option<tokio::task::JoinHandle<()>>,
    same: Option<Arc<Same>>,
    same_seen: bool,
    diff_seen: bool,
    /// The PC's own tests of each set started (they end on their own timeouts).
    runs: tokio::task::JoinSet<()>,
    /// `run` messages sent (the phone answers each with `done`).
    sent: usize,
    secs: u64,
    window: Duration,
    bound: Duration,
}

impl<S> Exchange<S>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// A blob from the phone: `{"same": ..}`, `{"diff": ..}`, both, or a flat info object (both).
    async fn blob(&mut self, data: serde_json::Value) -> Result<(), String> {
        let flat = data.get("t").is_some();
        let same_info = if flat { data.clone() } else { data["same"].clone() };
        let diff_info = if flat { data.clone() } else { data["diff"].clone() };
        if same_info.is_object() && !self.same_seen {
            self.same_seen = true;
            self.start_same(same_info.clone()).await?;
        }
        if diff_info.is_object() && !self.diff_seen {
            self.diff_seen = true;
            self.start_diff(diff_info.clone());
        }
        // an offer inside a blob is answered like one sent on its own
        for (set, info) in [("same", &same_info), ("diff", &diff_info)] {
            if let Some(off) = info["rtc_offer"].as_str().filter(|s| !s.is_empty()) {
                self.rtc(set, off.to_string()).await;
            }
        }
        Ok(())
    }

    async fn start_same(&mut self, info: serde_json::Value) -> Result<(), String> {
        let (eng, so, table) = (&self.eng, &self.so, &self.table);
        let ips: Vec<std::net::Ipv4Addr> = info["ips4"].as_array().into_iter().flatten().filter_map(|x| x["a"].as_str()?.parse().ok()).collect();
        let ips6: Vec<std::net::Ipv6Addr> = info["ips6"].as_array().into_iter().flatten().filter_map(|x| x["a"].as_str()?.parse().ok()).collect();
        // the phone has Wi-Fi addresses in its blob: it is on a network the PC can also be on
        let phone_on_wifi = !ips.is_empty() || !ips6.is_empty();
        // no adapter seen sharing the phone's network: every method is still tested for real,
        // over the PC's primary adapter (a routed or misreported network may still carry them)
        let pick = netinfo::pick_shared_any(table, &ips, &ips6, phone_on_wifi).map(|(a, h)| (a.clone(), Some(h))).or_else(|| {
            let p = netinfo::primary_adapter(table).or_else(|| table.iter().find(|a| a.ip.is_ipv4()).cloned())?;
            eng.log(format!("no adapter on this PC shares a network with the phone (IPv4 {ips:?}, IPv6 {ips6:?}): testing over {} anyway", p.tag()));
            Some((p, None))
        });
        let blob = match pick {
            Some((sh, how)) => {
                if let Some(how) = how {
                    eng.log(format!("shared network: {}/{} (index {}), {}", sh.tag(), sh.prefix, sh.index, how.text()));
                }
                let s = Same::start(eng.clone(), so.clone(), Some(self.cert.clone()), sh, table).await;
                s.set_peer(info);
                let b = s.blob(None);
                self.same = Some(s);
                b
            }
            None => {
                eng.log(format!("no adapter on this PC shares a network with the phone (IPv4 {ips:?}, IPv6 {ips6:?})"));
                if let Some(t) = info["token"].as_str() {
                    eng.set_peer_token(Set::Same, t);
                }
                serde_json::json!({"t": "info", "from": "win", "token": eng.token, "host": so.host, "ips4": [], "ips6": [],
                    "ports": so.same_ports.to_json(false), "cert": self.cert.pin, "rtc_answer": null})
            }
        };
        self.conn.send(&Msg::Blob { side: "pc".into(), data: serde_json::json!({ "same": blob }) }).await.map_err(|e| e.to_string())?;
        let at = unix_ms();
        self.conn.send(&Msg::Run { id: 1, set: "same".into(), secs: self.secs, at_ms: Some(at) }).await.map_err(|e| e.to_string())?;
        self.sent += 1;
        eng.log(format!("same-network run started at {at} (unix ms)"));
        if let Some(s) = self.same.clone() {
            let bound = self.bound;
            self.runs.spawn(async move {
                let _ = tokio::time::timeout(bound, s.run_out()).await;
            });
        }
        Ok(())
    }

    /// The cross-network set starts once the PC's own STUN and port mapping are done too; the
    /// same-network tests go on meanwhile.
    fn start_diff(&mut self, info: serde_json::Value) {
        let (conn, diff, eng) = (self.conn.clone(), self.diff.clone(), self.eng.clone());
        let setup = self.diff_setup.take();
        let (secs, window, bound) = (self.secs, self.window, self.bound);
        self.sent += 1;
        self.runs.spawn(async move {
            if let Some(h) = setup {
                let _ = h.await;
            }
            diff.set_peer(info);
            if conn.send(&Msg::Blob { side: "pc".into(), data: serde_json::json!({ "diff": diff.blob(None) }) }).await.is_err() {
                return;
            }
            let at = unix_ms();
            if conn.send(&Msg::Run { id: 2, set: "diff".into(), secs, at_ms: Some(at) }).await.is_err() {
                return;
            }
            eng.log(format!("cross-network run started at {at} (unix ms)"));
            let _ = tokio::time::timeout(bound, diff.run_out(window)).await;
        });
    }

    /// The phone's WebRTC offer for `set`: answered off the run's path (gathering takes seconds),
    /// the answer sent as soon as it is ready.
    async fn rtc(&mut self, set: &str, offer: String) {
        let Some(set) = Set::parse(set) else { return };
        let (opts, same) = match set {
            Set::Same => match &self.same {
                Some(s) => (s.rtc_opts(), Some(s.clone())),
                None => return,
            },
            Set::Diff => (self.diff.rtc_opts(), None),
        };
        let (conn, eng, diff) = (self.conn.clone(), self.eng.clone(), self.diff.clone());
        tokio::spawn(async move {
            match crate::rtc::answer(eng.clone(), set, &offer, &opts).await {
                Ok((r, sdp)) => {
                    match &same {
                        Some(s) => *s.rtc.lock().await = Some(r),
                        None => *diff.rtc.lock().await = Some(r),
                    }
                    let _ = conn.send(&Msg::Rtc { set: set.as_str().into(), sdp }).await;
                }
                Err(e) => eng.log(format!("[webrtc {}] answer failed: {e}", set.as_str())),
            }
        });
    }
}

struct WorksCtx<'a, S> {
    opts: &'a ProbeOpts,
    conn: &'a Arc<Conn<S>>,
    shared: &'a Arc<Shared>,
    eng: &'a Arc<Engine>,
    same: Option<&'a Arc<Same>>,
    diff: &'a Arc<Diff>,
    cert: &'a Cert,
    table: &'a [Adapter],
    progress: &'a ProgressFn,
}

/// `id` passed its availability test on the PC: [`Progress::Works`] with where it reached the
/// phone, at once. The first reliable one of a full run sends the phone this run's profile;
/// from then on each one is [`Progress::Usable`] too (no figure yet), so the app brings it up
/// and queues its speed test while the other methods are still tested.
async fn on_works<S>(c: &WorksCtx<'_, S>, id: MethodId, f: &mut Found, _msgs: &mut mpsc::UnboundedReceiver<Msg>) -> Result<(), FlowEnd>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    if f.announced.contains(&id) {
        return Ok(());
    }
    // the link is kept right around the OK; a moment for it
    let mut peer = reached(c.eng, &id);
    for _ in 0..10 {
        if peer.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        peer = reached(c.eng, &id);
    }
    let Some(peer_addr) = peer else { return Ok(()) };
    f.announced.insert(id.clone());
    emit(c.progress, Progress::Works { set: id.set, method: id.name.clone(), peer_addr });
    let reliable = id.info().is_some_and(|i| i.reliable);
    if f.first_ok.is_none() && reliable {
        f.first_ok = Some(tokio::time::Instant::now());
    }
    if f.first_same.is_none() && reliable && id.set == Set::Same {
        f.first_same = Some((id.clone(), tokio::time::Instant::now()));
    }
    if f.early.is_none() && f.want_early && reliable {
        f.want_early = false;
        let d = c.opts.profile.as_ref().expect("want_early needs a profile");
        let link = stored_link(c.eng, c.shared, c.same, c.diff, c.cert, c.table, &id, None, None, None);
        let p = crate::profiles::build_profile(d, Some(link)).await;
        // not waited for: over a busy Bluetooth link the ack took seconds behind the results.
        // The phone accepts this run's token for data links from the blob already, so the
        // method is usable now; the ack (or a refusal) comes on its own and changes nothing
        c.conn.send(&Msg::Profile(p.wire(true))).await.map_err(|e| FlowEnd::Failed(e.to_string()))?;
        f.early = Some(d.id.clone());
        emit(c.progress, Progress::Profile { profile: p });
        // every method announced before is usable now too
        for m in f.announced.iter().filter(|m| **m != id) {
            usable(c.progress, c.eng, m, f.early.as_deref(), &Metrics::default());
        }
    }
    usable(c.progress, c.eng, &id, f.early.as_deref(), &Metrics::default());
    Ok(())
}

/// Where the PC reached the phone with `id` in this run (the PC dialed and the phone answered).
fn dialed(eng: &Arc<Engine>, id: &MethodId) -> Option<String> {
    eng.link(id).filter(|_| eng.state(id).out_ok()).map(|l| l.addr)
}

/// Where the phone came from when it reached the PC with `id` (its PING arrived here): the PC
/// dials that address back (the data link's own port), so a method that only worked inbound is
/// tried too instead of dropped.
fn inbound_peer(eng: &Arc<Engine>, id: &MethodId) -> Option<String> {
    let via = eng.state(id).inbound?;
    via.split(|c: char| c.is_whitespace() || c == ',').find_map(|w| {
        let w = w.trim_matches(|c| c == '(' || c == ')');
        w.parse::<std::net::SocketAddr>().ok().or_else(|| w.parse::<std::net::IpAddr>().ok().map(|ip| std::net::SocketAddr::new(ip, 0)))
    })
    .map(|a| a.to_string())
}

/// Where the PC can reach the phone with `id`: where it dialed it, else where the phone came from.
fn reached(eng: &Arc<Engine>, id: &MethodId) -> Option<String> {
    dialed(eng, id).or_else(|| inbound_peer(eng, id))
}

/// [`Progress::Usable`] for `id` once the phone holds this run's profile (`early`).
fn usable(progress: &ProgressFn, eng: &Arc<Engine>, id: &MethodId, early: Option<&str>, m: &Metrics) {
    let (Some(profile), true) = (early, id.info().is_some_and(|i| i.reliable)) else { return };
    let Some(peer_addr) = reached(eng, id) else { return };
    emit(progress, Progress::Usable { set: id.set, method: id.name.clone(), peer_addr, pc_token: eng.token.clone(), profile: profile.into(), metrics: m.clone() });
}

fn candidates(eng: &Arc<Engine>, shared: &Arc<Shared>, so: &SideOpts) -> Vec<Candidate> {
    let mine = eng.results();
    let phone = shared.phone.lock().unwrap();
    METHODS
        .iter()
        .map(|m| MethodId::new(m.set, m.name))
        .filter(|id| so.wants(id))
        .map(|id| {
            let st = mine.get(&id).cloned().unwrap_or_default();
            let (pout, pin) = phone.results.get(&id).cloned().unwrap_or_default();
            let pc_relay = matches!(st.out.as_ref().map(|d| d.status), Some(Status::Relay));
            let ph_relay = pout.as_ref().is_some_and(|d| d.relay);
            Candidate {
                pc_out: st.out_ok() || pin.as_ref().is_some_and(|d| d.ok),
                phone_out: pout.as_ref().is_some_and(|d| d.ok && !d.relay) || st.inbound.is_some(),
                relay: (pc_relay || ph_relay) && !st.out_ok(),
                metrics: None,
                id,
            }
        })
        .collect()
}


struct Acc {
    phone: Agg,
    pc: Agg,
    /// None until the first round says; false: an older phone that blasts instead of running rounds.
    phone_v2: Option<bool>,
    phone_legacy: Option<Measured>,
}

fn interim_metrics(id: &MethodId, a: &Acc) -> Metrics {
    let reliable = id.info().is_some_and(|i| i.reliable);
    let pc_ext = a.pc.ext(reliable);
    let up_ext = a.phone.ext(reliable);
    let mine = pc_ext.as_ref().map(|e| a.pc.legacy(reliable, e));
    let phone_m = match (&up_ext, &a.phone_legacy) {
        (Some(e), _) => Some(a.phone.legacy(reliable, e)),
        (None, l) => l.clone(),
    };
    let mut m = Metrics::from_sides(mine.as_ref().filter(|m| m.ok), phone_m.as_ref().filter(|m| m.ok));
    m.ext = up_ext.clone().or_else(|| pc_ext.clone());
    m.ext_rev = up_ext.and(pc_ext);
    m
}

/// Rounds of the matched-load measurement, interleaved across methods (so time-varying Wi-Fi
/// conditions touch every method alike), the clearly dominated methods dropped after the first
/// rounds, request/response methods measured by repeating their probe.
#[allow(clippy::too_many_arguments)]
async fn measure_all<S>(
    conn: &Arc<Conn<S>>,
    shared: &Arc<Shared>,
    eng: &Arc<Engine>,
    same: Option<&Arc<Same>>,
    cands: &[Candidate],
    mode: MeasureMode,
    secs: u64,
    progress: &ProgressFn,
    early: Option<&str>,
) -> BTreeMap<MethodId, Metrics>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (rounds, prune_after, msg_secs) = mode.rounds();
    let cfg = RoundCfg::standard().scaled(msg_secs);
    let mut out: BTreeMap<MethodId, Metrics> = BTreeMap::new();
    let mut acc: BTreeMap<MethodId, Acc> = BTreeMap::new();
    let mut alive: Vec<MethodId> = Vec::new();
    for c in cands.iter().filter(|c| select::usable(c) || (c.id.name == "icmp" && c.pc_out)) {
        if eng.cancel.is_cancelled() {
            break;
        }
        if crate::measure::ping_only(&c.id) || c.id.name == "icmp" {
            let m = measure_one(conn, shared, eng, same, &c.id, secs).await;
            emit(progress, Progress::Metrics { set: c.id.set, method: c.id.name.clone(), metrics: m.clone() });
            usable(progress, eng, &c.id, early, &m);
            out.insert(c.id.clone(), m);
        } else {
            acc.insert(c.id.clone(), Acc { phone: Agg::default(), pc: Agg::default(), phone_v2: None, phone_legacy: None });
            alive.push(c.id.clone());
        }
    }
    for round in 0..rounds {
        for id in alive.clone() {
            if eng.cancel.is_cancelled() {
                break;
            }
            let reliable = id.info().is_some_and(|i| i.reliable);
            let a = acc.get_mut(&id).expect("registered");
            // the phone sends first (its direction carries the camera and the microphone)
            if a.phone_v2 != Some(false) && (shared.phone.lock().unwrap().results.contains_key(&id) || eng.link(&id).is_some()) {
                eng.measure_reset(&id);
                shared.phone.lock().unwrap().metrics.remove(&id);
                let wait = if a.phone_v2.is_none() { secs + 10 } else { msg_secs + 12 };
                let _ = conn.send(&Msg::Measure { method: id.name.clone(), set: id.set.as_str().into(), secs: msg_secs, client: "phone".into(), round: Some(round) }).await;
                let end = tokio::time::Instant::now() + Duration::from_secs(wait);
                while !shared.phone.lock().unwrap().metrics.contains_key(&id) && tokio::time::Instant::now() < end && !eng.cancel.is_cancelled() {
                    let _ = tokio::time::timeout(Duration::from_millis(250), shared.notify.notified()).await;
                }
                let got = shared.phone.lock().unwrap().metrics.get(&id).cloned();
                match got {
                    Some(mut m) if m.round.is_some() => {
                        a.phone_v2 = Some(true);
                        if let Some(r) = m.round.take() {
                            a.phone.add(r);
                        }
                    }
                    Some(m) => {
                        // an older phone ran the single blast: keep it, ask no more rounds
                        a.phone_v2 = Some(false);
                        a.phone_legacy = Some(m);
                    }
                    None => {
                        if a.phone_v2.is_none() {
                            a.phone_v2 = Some(false);
                        }
                    }
                }
            }
            if let Some(link) = eng.link(&id) {
                let d = crate::measure::run_round(eng, &id, &link, reliable, &cfg).await;
                a.pc.add(d);
            }
            let m = interim_metrics(&id, a);
            emit(progress, Progress::Metrics { set: id.set, method: id.name.clone(), metrics: m.clone() });
            usable(progress, eng, &id, early, &m);
            out.insert(id.clone(), m);
        }
        if round + 1 == prune_after && round + 1 < rounds && alive.len() > 3 {
            // drop the methods that cannot win or come close in any class
            let cs: Vec<Candidate> = cands
                .iter()
                .cloned()
                .map(|mut c| {
                    c.metrics = out.get(&c.id).cloned();
                    c
                })
                .collect();
            let plan = select::plan_for(&cs, None, 0.0);
            let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
            for p in &plan.picks {
                keep.insert(p.primary.clone());
                let top = p.score;
                keep.extend(p.alternates.iter().filter(|a| a.score >= top - 0.12).map(|a| a.key.clone()));
            }
            let before = alive.len();
            alive.retain(|id| keep.contains(&id.to_string()));
            if alive.len() < before {
                eng.log(format!("measurement: {} of {before} methods are clearly behind in every class and get no more rounds", before - alive.len()));
            }
        }
    }
    out
}

/// The phone measures first (it opens the method again and sends; the PC answers), then the PC
/// does the same on its own link. Both replies go into one summary.
async fn measure_one<S>(conn: &Arc<Conn<S>>, shared: &Arc<Shared>, eng: &Arc<Engine>, same: Option<&Arc<Same>>, id: &MethodId, secs: u64) -> Metrics
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    eng.measure_reset(id);
    shared.phone.lock().unwrap().metrics.remove(id);
    let _ = conn.send(&Msg::Measure { method: id.name.clone(), set: id.set.as_str().into(), secs, client: "phone".into(), round: None }).await;
    let end = tokio::time::Instant::now() + Duration::from_secs(secs + 8);
    while !shared.phone.lock().unwrap().metrics.contains_key(id) && tokio::time::Instant::now() < end && !eng.cancel.is_cancelled() {
        let _ = tokio::time::timeout(Duration::from_millis(250), shared.notify.notified()).await;
    }
    let phone = shared.phone.lock().unwrap().metrics.get(id).cloned();
    let received = eng.rx_in(id);
    let icmp_src = same.and_then(|s| match s.shared.ip {
        std::net::IpAddr::V4(a) => Some(a),
        _ => None,
    });
    let mut mine = crate::measure::run_side(eng, id, eng.link(id), secs, icmp_src).await;
    mine.in_ = Some(received);
    let _ = conn.send(&Msg::Metrics { method: id.name.clone(), set: id.set.as_str().into(), side: "pc".into(), m: mine.clone() }).await;
    Metrics::from_sides(Some(&mine).filter(|m| m.ok), phone.as_ref().filter(|m| m.ok))
}

pub fn status_word(s: Status) -> &'static str {
    match s {
        Status::Ok => "OK",
        Status::Fail => "FAIL",
        Status::Na => "n/a",
        Status::Relay => "RELAY",
    }
}

#[allow(clippy::too_many_arguments)]
fn stored_link(
    eng: &Arc<Engine>,
    shared: &Arc<Shared>,
    same: Option<&Arc<Same>>,
    diff: &Arc<Diff>,
    cert: &Cert,
    table: &[Adapter],
    id: &MethodId,
    media: Option<&MethodId>,
    metrics: Option<&Metrics>,
    plan: Option<linkxfer::plan::LinkPlan>,
) -> StoredLink {
    let link = eng.link(id);
    let pc_client = link.is_some() && eng.state(id).out_ok();
    let phone_detail = shared.phone.lock().unwrap().results.get(id).and_then(|r| r.0.as_ref().map(|d| d.detail.clone()));
    let (local, net_id, ports) = match (id.set, same) {
        (Set::Same, Some(s)) => (Some(s.shared.clone()), netinfo::identity_of(&s.shared), s.ports.to_json(false)),
        _ => {
            let p = netinfo::primary_adapter(table).or_else(|| table.first().cloned());
            let ident = p.as_ref().map(netinfo::identity_of).unwrap_or_default();
            let dp = diff.ports();
            (p, ident, serde_json::json!({"udp": dp.udp, "tcp": dp.tcp, "quic": dp.quic}))
        }
    };
    let b = base64::engine::general_purpose::STANDARD;
    StoredLink {
        version: store::FILE_VERSION,
        chosen_at_ms: unix_ms(),
        method: id.clone(),
        reliable: id.info().is_some_and(|i| i.reliable),
        client: if pc_client { "pc" } else { "phone" }.into(),
        peer_addr: link.as_ref().filter(|_| pc_client).map(|l| l.addr.clone()),
        phone_detail,
        local_ip: local.as_ref().map(|a| a.ip.to_string()),
        if_index: local.as_ref().map(|a| a.index),
        iface: local.as_ref().map(|a| a.tag()),
        ports,
        pc_token: eng.token.clone(),
        phone_token: eng.peer_token(id.set).unwrap_or_default(),
        cert_pin: Some(cert.pin.clone()),
        cert_der: Some(b.encode(&cert.der)),
        cert_key: Some(b.encode(&cert.key_pkcs8)),
        network: net_id,
        media: media.map(|m| MediaLink { method: m.clone(), peer_addr: eng.link(m).map(|l| l.addr) }),
        metrics: metrics.cloned(),
        plan,
    }
}

fn build_report(
    opts: &ProbeOpts,
    res: Result<FlowOk, FlowEnd>,
    eng: &Arc<Engine>,
    shared: &Arc<Shared>,
    side: Option<&PcSide>,
    started: u64,
    log: &Arc<Mutex<Vec<String>>>,
) -> ProbeReport {
    let mine = eng.results();
    let phone = shared.phone.lock().unwrap();
    let (outcome, message, selection, metrics, link, profile) = match res {
        Ok((sel, metrics, link, profile)) => {
            let (o, msg) = match (&sel.chosen, sel.kind) {
                (None, _) => (Outcome::NetworkUnavailable, "no method worked: only Bluetooth and wired will work".to_string()),
                (Some(c), k) => (Outcome::LinkChosen, format!("{} ({})", c, if k == select::SelectionKind::Single { "the only method that worked" } else { "best measured" })),
            };
            (o, msg, Some(sel), metrics, link, profile)
        }
        Err(FlowEnd::Cancelled) => (Outcome::Cancelled, "cancelled".to_string(), None, BTreeMap::new(), None, None),
        Err(FlowEnd::Failed(e)) => (Outcome::Failed, e, None, BTreeMap::new(), None, None),
    };
    let methods: Vec<MethodReport> = METHODS
        .iter()
        .map(|m| MethodId::new(m.set, m.name))
        .filter(|id| opts.side.wants(id))
        .map(|id| {
            let st = mine.get(&id).cloned().unwrap_or_default();
            let (pout, pin) = phone.results.get(&id).cloned().unwrap_or_default();
            let info = id.info().expect("registry id");
            let worked = st.out_ok() || st.inbound.is_some() || pout.as_ref().is_some_and(|d| d.ok && !d.relay) || pin.as_ref().is_some_and(|d| d.ok);
            MethodReport {
                set: id.set,
                method: id.name.clone(),
                desc: info.desc.into(),
                reliable: info.reliable,
                worked,
                pc_out: st.out.clone(),
                pc_in: st.inbound.clone(),
                phone_out: pout,
                phone_in: pin,
                metrics: metrics.get(&id).cloned(),
                peer_addr: reached(eng, &id),
            }
        })
        .collect();
    let (outcome, message, selection) = match outcome {
        Outcome::LinkChosen | Outcome::NetworkUnavailable if opts.mode == Some(MeasureMode::UltraQuick) => {
            let n = methods.iter().filter(|m| m.worked).count();
            if n == 0 {
                (Outcome::NetworkUnavailable, "no method worked: only Bluetooth and wired will work".to_string(), None)
            } else {
                (Outcome::MethodsListed, format!("{n} of {} methods work", methods.len()), None)
            }
        }
        o => (o, message, selection),
    };
    let mut notes = Vec::new();
    if let Some(s) = side {
        if let Some(sm) = &s.same {
            notes.extend(sm.notes.lock().unwrap().iter().map(|x| format!("same: {x}")));
        }
        notes.extend(s.diff.setup_notes.lock().unwrap().iter().map(|(k, v)| format!("diff {k}: {v}")));
    }
    ProbeReport {
        outcome,
        message,
        methods,
        selection,
        link,
        profile,
        notes,
        log: log.lock().unwrap().clone(),
        started_ms: started,
        finished_ms: unix_ms(),
    }
}

#[cfg(test)]
mod name_tests {
    use super::value_text;

    fn reply(value: &str) -> usb::plist::Node {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Key</key><string>DeviceName</string><key>Request</key><string>GetValue</string><key>Value</key>{value}</dict></plist>"#
        );
        usb::plist::parse(xml.as_bytes()).expect("plist")
    }

    #[test]
    fn a_get_value_reply_gives_its_string() {
        assert_eq!(value_text(&reply("<string> iPhone-sim </string>")).as_deref(), Some("iPhone-sim"));
        assert_eq!(value_text(&reply("<string></string>")), None);
        assert_eq!(value_text(&reply("<true/>")), None);
    }
}
