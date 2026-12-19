//! The link probe as the Wi-Fi workflow runs it ([`crate::link`]), and the manual run. The probe
//! tests which wifi methods reach the phone now, five at a time ([`linkprobe::TEST_SLOTS`]); each
//! one that works is offered the moment its test passes (`works` on a partial run, `usable` once
//! a full run's profile is on the phone): the ones with a speed cached for this network are
//! ranked by it at once, the rest go to the speed queue while the probe goes on.
//!
//! The coordination runs over the link in use: the cable (usbmux to the phone's port 47130), a
//! Wi-Fi link's or Bluetooth's data link session through a `_probe` channel
//! ([`wire::PROBE_SERVICE`]), which is how the probe runs with only Wi-Fi up: the phone's port
//! 47130 listens on loopback only, so the PC cannot reach it over Wi-Fi, but the phone hands every
//! `_probe` channel to the same probe host. While a realtime channel is open on wifi the probe
//! waits for it to close (its measurements share the radio) and the workflow uses the cache.

use crate::detect::{Candidate, NetScope, ProbeDone, ProbeRequest, Via};
use crate::link::{Event, Link, ProbeProgress, Workflow};
use crate::session::Session;
use crate::transport::{carriage, WifiTarget};
use crate::wire::{Priority, DATA_PORT, PROBE_SERVICE};
use crate::store;
use linkprobe::methods::MethodId;
use linkprobe::profiles::{ProfileDraft, ProfileStore};
use linkprobe::{Outcome, ProbeOpts, ProbeReport, StoredLink, TransportChoice};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// What the app supplies: probe options with its Bluetooth connector, and its profile job lock so
/// the probe never collides with a profile create or reconnect (and `profile_cancel` stops it).
#[derive(Clone)]
pub struct Hooks {
    pub probe_opts: Arc<dyn Fn() -> ProbeOpts + Send + Sync>,
    /// None: another job holds the phone's coordination port.
    pub job_lock: Arc<dyn Fn() -> Option<(Box<dyn Send>, CancellationToken)> + Send + Sync>,
    /// False while something else is connecting to the phone's coordination port (the app's
    /// watcher): the phone keeps one coordination session and a new connection replaces the
    /// probe's, which then fails with "connection aborted" (os error 10053).
    pub coord_free: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks { probe_opts: Arc::new(ProbeOpts::default), job_lock: Arc::new(|| Some((Box::new(()) as Box<dyn Send>, CancellationToken::new()))), coord_free: Arc::new(|| true) }
    }
}

static HOOKS: Mutex<Option<Hooks>> = Mutex::new(None);

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
}

fn hooks() -> Hooks {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// The slower direction's goodput the probe measured, else its legacy throughput.
pub(crate) fn goodput(m: Option<&linkprobe::Metrics>) -> Option<f64> {
    let m = m?;
    let g = [m.ext.as_ref(), m.ext_rev.as_ref()].into_iter().flatten().filter_map(|e| e.goodput_mbps).reduce(f64::min);
    g.or(m.mbps)
}

pub(crate) fn target(id: MethodId, peer: &str, link: Option<&StoredLink>, mbps: Option<f64>) -> Option<WifiTarget> {
    carriage(&id)?;
    let mut addr: SocketAddr = peer.parse().ok()?;
    addr.set_port(DATA_PORT);
    let same = link.filter(|l| l.method == id);
    Some(WifiTarget {
        method: id,
        addr,
        local_ip: same.and_then(|l| l.local_ip.as_deref()).and_then(|s| s.parse().ok()),
        if_index: same.and_then(|l| l.if_index),
        probe_mbps: mbps,
    })
}

/// Every working method that can carry data, fastest first, one per phone address (several
/// methods reach the same address, and their carriers would be the same TCP connection).
pub fn targets_from_report(r: &ProbeReport) -> Vec<WifiTarget> {
    let mut v: Vec<WifiTarget> = r
        .methods
        .iter()
        .filter(|m| m.worked && m.reliable)
        .filter_map(|m| target(MethodId::new(m.set, &m.method), m.peer_addr.as_deref()?, r.link.as_ref(), goodput(m.metrics.as_ref())))
        .collect();
    v.sort_by(|a, b| b.probe_mbps.unwrap_or(0.0).total_cmp(&a.probe_mbps.unwrap_or(0.0)));
    let mut seen = std::collections::HashSet::new();
    v.retain(|t| seen.insert(t.addr));
    v
}

/// Every wifi method that can carry data (method id text): what the cache must cover.
pub fn carrying_methods() -> Vec<String> {
    linkprobe::methods::all_ids().into_iter().filter(|m| carriage(m).is_some()).map(|m| m.to_string()).collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

static HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The app's setup hold: while on, the Wi-Fi workflow brings up cached targets but never probes.
/// Off by default. The app releases it once a Bluetooth setup run has its bond (the probe then
/// runs in the background while the rest of setup goes on) or once setup is complete, and puts
/// it back when that run ends without completing. A release runs the Wi-Fi workflow, which
/// probes when this pair of networks has nothing cached and no run yet.
pub fn set_hold(on: bool) {
    let was = HOLD.swap(on, std::sync::atomic::Ordering::SeqCst);
    if was && !on {
        if let Some(l) = Link::get() {
            let _g = l.runtime().enter();
            l.kick(Workflow::Wifi, false);
        }
    }
}

pub fn held() -> bool {
    HOLD.load(std::sync::atomic::Ordering::SeqCst)
}

/// The manual run: the Wi-Fi workflow with every method probed and every speed tested again,
/// whatever is cached.
pub fn run(link: &'static Link, force: bool) -> Result<(), String> {
    if held() {
        return Err("finish setup first".into());
    }
    if link.status().transports.is_empty() {
        return Err("connect the phone first (cable, Bluetooth or Wi-Fi)".into());
    }
    // one run at a time: asking again while one runs changes nothing
    if link.st().probe_running {
        return Ok(());
    }
    link.kick(Workflow::Wifi, force);
    Ok(())
}

/// A probe step: emitted, and kept as the status's last probe when it is a run's own (started,
/// resumed, finished, ended short), so a finished state stays shown; notes beside a run (cached
/// methods ranked, a wait for a stream) are only emitted.
pub(crate) fn report(link: &Link, p: ProbeProgress) {
    if matches!(p, ProbeProgress::Cached { .. } | ProbeProgress::Revalidated { .. } | ProbeProgress::Waiting { .. }) {
        link.emit(Event::Probe { progress: p });
        return;
    }
    let same = {
        let mut st = link.st();
        let same = st.last_probe.as_ref() == Some(&p);
        st.last_probe = Some(p.clone());
        same
    };
    if !same {
        link.emit(Event::Probe { progress: p });
    }
}

/// Saves what a completed probe found for each method under the pair of networks
/// ([`store::pair_key`]), methods that did not work included (the next run for this pair skips
/// them), with the phone's Wi-Fi network then. Nothing else writes a pair's probe results.
pub(crate) async fn save_probed(link: &Link, net: &str, results: &[(String, bool)], phone: Option<String>) {
    let at = now_ms();
    link.note_probed(net, results, at);
    let (net, results) = (net.to_string(), results.to_vec());
    let _ = tokio::task::spawn_blocking(move || {
        store::update(|f| {
            let e = f.nets.entry(net).or_default();
            for (m, worked) in results {
                e.probed.insert(m, store::Probed { worked, at_ms: at });
            }
            if phone.is_some() {
                e.phone_net = phone;
            }
        })
    })
    .await;
}

static BEAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The probe made progress now (any probe event).
pub(crate) fn beat() {
    BEAT.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
}

fn quiet_for() -> std::time::Duration {
    std::time::Duration::from_millis(now_ms().saturating_sub(BEAT.load(std::sync::atomic::Ordering::Relaxed)))
}

/// Waits for `fut` while it makes progress: None once no probe event came for `idle`.
pub(crate) async fn until_stalled<F: std::future::Future>(idle: std::time::Duration, fut: F) -> Option<F::Output> {
    tokio::pin!(fut);
    loop {
        let wait = idle.saturating_sub(quiet_for());
        if wait.is_zero() {
            return None;
        }
        tokio::select! {
            r = &mut fut => return Some(r),
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// [`linkprobe::probe`] bounded by stalls: once it makes no progress for `limit` it is cancelled
/// (it ends its session with the phone and reports `cancelled`); one that does not end within a
/// few seconds more is dropped. Always returns a report.
pub(crate) async fn bounded_probe(opts: ProbeOpts, progress: linkprobe::ProgressFn, cancel: CancellationToken, limit: std::time::Duration) -> ProbeReport {
    let mine = cancel.child_token();
    let fut = linkprobe::probe(opts, progress, mine.clone());
    tokio::pin!(fut);
    let late = |why: &str| {
        let now = now_ms();
        ProbeReport { outcome: Outcome::Cancelled, message: why.to_string(), methods: vec![], selection: None, link: None, profile: None, notes: vec![], log: vec![], started_ms: now, finished_ms: now }
    };
    beat();
    match until_stalled(limit, &mut fut).await {
        Some(r) => r,
        None => {
            mine.cancel();
            let why = format!("the probe made no progress for {} s", limit.as_secs());
            match tokio::time::timeout(std::time::Duration::from_secs(5), fut).await {
                Ok(mut r) => {
                    r.message = why;
                    r
                }
                Err(_) => late(&why),
            }
        }
    }
}

type Opening = tokio::task::JoinHandle<Result<linkprobe::ble::Stream, String>>;

/// The coordination stream as a `_probe` channel of a data link session; the first open is
/// started early ([`LinkCoord::opening`]) and taken by the probe, a later one opens anew.
struct LinkCoord {
    s: Arc<Session>,
    early: std::sync::Mutex<Option<Opening>>,
}

impl LinkCoord {
    fn opening(s: Arc<Session>) -> LinkCoord {
        let s2 = s.clone();
        let h = tokio::spawn(async move { open_probe(&s2).await });
        LinkCoord { s, early: std::sync::Mutex::new(Some(h)) }
    }
}

async fn open_probe(s: &Arc<Session>) -> Result<linkprobe::ble::Stream, String> {
    let (ch, _) = s.open(PROBE_SERVICE, Priority::Interactive, false).await.map_err(|e| format!("the probe channel over {}: {e}", s.tid))?;
    Ok(Box::new(ch) as linkprobe::ble::Stream)
}

impl Drop for LinkCoord {
    fn drop(&mut self) {
        // an early open never taken (the job lock was busy) is not left to finish on its own
        if let Some(h) = self.early.lock().unwrap_or_else(|e| e.into_inner()).take() {
            h.abort();
        }
    }
}

impl std::fmt::Debug for LinkCoord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LinkCoord({})", self.s.tid)
    }
}

impl linkprobe::CoordOpener for LinkCoord {
    fn open(&self) -> linkprobe::BoxFut<Result<linkprobe::ble::Stream, String>> {
        let early = self.early.lock().unwrap_or_else(|e| e.into_inner()).take();
        let s = self.s.clone();
        Box::pin(async move {
            match early {
                Some(h) => h.await.map_err(|e| e.to_string())?,
                None => open_probe(&s).await,
            }
        })
    }
}

/// [`crate::detect::Detect::network`] of the real thing: the PC's network identity (gateway MAC
/// and subnet), this network's profile, and every method that can carry data.
pub(crate) async fn system_network(link: &'static Link) -> Option<NetScope> {
    let (existing, id) = tokio::task::spawn_blocking(|| (ProfileStore::system().for_current_network(), linkprobe::netkey::current_identity(None))).await.ok()?;
    if let Some((p, _)) = &existing {
        link.use_profile(&p.id);
    }
    Some(NetScope { id: id?, profile: existing.map(|(p, _)| p.id), methods: carrying_methods() })
}

/// [`crate::detect::Detect::discover`] of the real thing: `linkprobe` over the cable, Bluetooth or
/// a data link channel. A full run makes or renews this network's profile (its link chosen again);
/// a partial one probes `req.methods` with the profile's saved link token. Returns the working
/// methods as wifi candidates (not brought up) and saves them as the profile's targets.
pub(crate) async fn system_discover(link: &'static Link, req: ProbeRequest) -> ProbeDone {
    let h = hooks();
    // the coordination channel over a data link session (Bluetooth or Wi-Fi) opens now, beside
    // the profile store reads: its open is a round trip over the link (over a second on
    // Bluetooth), the slowest step before the hello
    let session = match &req.via {
        Via::Wired => None,
        Via::Bluetooth => link.st().sessions.get(&crate::transport::TransportId::of(crate::transport::Kind::Bluetooth)).cloned(),
        Via::Link(s) => Some(s.clone()),
    };
    let coord = session.map(LinkCoord::opening);
    let Some((guard, cancel)) = (h.job_lock)() else {
        return ProbeDone { message: "another profile job is running".into(), busy: true, ..Default::default() };
    };
    // the cable only: with the job lock held nothing new connects to the phone's port 47130;
    // one connect under way finishes (and lets go, seeing the job) before the probe connects
    if matches!(req.via, Via::Wired) {
        for _ in 0..200 {
            if (h.coord_free)() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    let store = ProfileStore::system();
    let s2 = store.clone();
    let Ok((net, existing)) = tokio::task::spawn_blocking(move || (s2.current_network(), s2.for_current_network())).await else {
        return ProbeDone { message: "the profile store did not answer".into(), ..Default::default() };
    };
    let saved = existing.as_ref().and_then(|(p, _)| p.link.clone());
    // a profile with no link has no token the phone knows: the run makes one
    let full = req.full || saved.is_none();
    let mut opts = (h.probe_opts)();
    match &req.via {
        Via::Wired => opts.choice = TransportChoice::Wired,
        // over Bluetooth the coordination runs on a `_probe` channel of the Bluetooth data link
        // session, not on the separate LE coordination characteristic: the phone app opens and
        // closes that one on its own, and the probe found "no carrier" with the link in use
        Via::Bluetooth | Via::Link(_) => match coord {
            Some(c) => opts.coord = Some(Arc::new(c)),
            None => opts.choice = TransportChoice::Bluetooth,
        },
    }
    if full {
        let draft = match &existing {
            Some((p, _)) => ProfileDraft { id: p.id.clone(), name: p.name.clone(), created_ms: p.created_ms, transport: p.transport, net: store.network_source() },
            None => {
                let name = if net.label.trim().is_empty() { "This network".to_string() } else { net.label.clone() };
                match ProfileDraft::new(&name, store.network_source()) {
                    Ok(d) => d,
                    Err(e) => return ProbeDone { message: e, ..Default::default() },
                }
            }
        };
        opts.profile = Some(draft);
    } else {
        let ids: Vec<MethodId> = linkprobe::methods::all_ids().into_iter().filter(|m| req.methods.contains(&m.to_string())).collect();
        opts.side.methods = Some(ids);
    }
    // the workflow's speed queue is the only speed test (one at a time): the probe only finds
    // which methods work, and a full run chooses the profile's link without measuring
    opts.measure_secs = 0;
    // every method runs to its end, cross-network ones too: each one that works is offered the
    // moment it passes, so the rest of the run goes on in the background (its channel is pinned
    // to its transport and survives the switch to Wi-Fi)
    opts.early_end = None;
    let early_store = store.clone();
    // a partial run: the phone holds this network's profile already, so a method that works
    // carries data links with its saved token at once
    let known = if full { None } else { saved.as_ref().map(|l| l.pc_token.clone()).zip(existing.as_ref().map(|(p, _)| p.id.clone())) };
    let progress: linkprobe::ProgressFn = Arc::new(move |p| {
        match &p {
            // kept as this network's profile at once (its token lets a run cut short resume);
            // it holds keys, so it never goes to the UI
            linkprobe::Progress::Profile { profile } => {
                let (st, p2, id) = (early_store.clone(), profile.clone(), profile.id.clone());
                tokio::spawn(async move {
                    if let Ok(Ok(())) = tokio::task::spawn_blocking(move || st.upsert(p2, true)).await {
                        link.set_profile(&id);
                    }
                });
                return;
            }
            // each usable method comes up the moment its availability test passes, joins the
            // list and goes to the speed queue, while the probe goes on testing the others
            linkprobe::Progress::Usable { set, method, peer_addr, pc_token, profile, metrics } => {
                let mbps = goodput(Some(metrics));
                offer_found(link, MethodId::new(*set, method), peer_addr, pc_token, profile, mbps);
            }
            linkprobe::Progress::Works { set, method, peer_addr } => {
                if let Some((token, profile)) = &known {
                    offer_found(link, MethodId::new(*set, method), peer_addr, token, profile, None);
                }
            }
            _ => {}
        }
        link.emit(Event::Probe { progress: ProbeProgress::Linkprobe { progress: p } })
    });
    // a supersede (network change, the phone app away) cancels the run through its own token,
    // so it ends cleanly instead of being dropped
    let mine = cancel.child_token();
    if let Some(t) = link.st().probe_cancel.clone() {
        let m = mine.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = t.cancelled() => m.cancel(),
                _ = m.cancelled() => {}
            }
        });
    }
    let report = bounded_probe(opts, progress, mine.clone(), req.limit).await;
    mine.cancel();
    // the profile job lock goes with the probe, whatever ended it
    drop(guard);
    let ran = matches!(report.outcome, Outcome::LinkChosen | Outcome::NetworkUnavailable);
    let mut profile = existing.as_ref().map(|(p, _)| p.id.clone());
    if full && ran {
        if let Some(p) = report.profile.clone() {
            let id = p.id.clone();
            let s2 = store.clone();
            match tokio::task::spawn_blocking(move || s2.upsert(p, true)).await {
                Ok(Ok(())) => {
                    link.set_profile(&id);
                    profile = Some(id);
                }
                Ok(Err(e)) => return ProbeDone { message: e, ..Default::default() },
                Err(e) => return ProbeDone { message: e.to_string(), ..Default::default() },
            }
        }
    }
    let token = if full { report.link.as_ref().map(|l| l.pc_token.clone()) } else { saved.as_ref().map(|l| l.pc_token.clone()) };
    let mut found = Vec::new();
    if let (Some(token), Some(pid), true) = (token, profile.clone(), ran) {
        let targets = targets_from_report(&report);
        let (keep, pid2) = (targets.clone(), pid.clone());
        let _ = tokio::task::spawn_blocking(move || {
            store::update(|f| {
                let wifi = &mut f.profiles.entry(pid2).or_default().wifi;
                if full {
                    *wifi = keep;
                } else {
                    // a partial run adds to what the profile has
                    wifi.retain(|w| !keep.iter().any(|k| k.method == w.method));
                    wifi.extend(keep);
                }
            })
        })
        .await;
        found = targets.into_iter().map(|target| Candidate::Wifi { target, pc_token: token.clone(), profile: pid.clone() }).collect();
    }
    // a method that reached the phone but did not authenticate is left out: it is no result
    // (the credentials disagreed), so it is never cached as "does not work"
    let mismatched: Vec<String> = report.methods.iter().filter(|r| r.auth_mismatch()).map(|r| MethodId::new(r.set, &r.method).to_string()).collect();
    let results: Vec<(String, bool)> = if ran {
        req.methods
            .iter()
            .filter(|m| !mismatched.contains(m))
            .map(|m| (m.clone(), report.methods.iter().any(|r| r.worked && r.reliable && MethodId::new(r.set, &r.method).to_string() == *m)))
            .collect()
    } else {
        vec![]
    };
    // nothing left with a result: it still ran (an outcome), the cache just learns nothing
    let auth_mismatch = !mismatched.is_empty();
    let mut confirmed = Vec::new();
    // a partial run cut short still knows which methods it reached, with the saved token
    if !ran && !full {
        if let (Some(token), Some(pid)) = (saved.as_ref().map(|l| l.pc_token.clone()), profile.clone()) {
            let targets = targets_from_report(&report);
            confirmed = targets.iter().map(|t| t.method.to_string()).collect();
            found = targets.into_iter().map(|target| Candidate::Wifi { target, pc_token: token.clone(), profile: pid.clone() }).collect();
        }
    }
    let carrier_lost = !ran && report.outcome == Outcome::Failed && carrier_gone(&report.message);
    ProbeDone { profile, results, outcome: Some(report.outcome), message: report.message, found, confirmed, carrier_lost, busy: false, auth_mismatch }
}

/// A method that passed its availability test mid-run, when it can carry data: saved, brought up
/// and offered to the list and the speed queue ([`Link::offer_probed`]).
fn offer_found(link: &'static Link, id: MethodId, peer_addr: &str, pc_token: &str, profile: &str, mbps: Option<f64>) {
    if !id.info().is_some_and(|i| i.reliable) {
        return;
    }
    if let Some(target) = target(id, peer_addr, None, mbps) {
        save_found(link, profile.to_string(), target.clone());
        link.offer_probed(Candidate::Wifi { target, pc_token: pc_token.to_string(), profile: profile.to_string() }, mbps);
    }
}

/// A method the probe found working, saved the moment it is found: the profile's target and the
/// pair's probe result, so a run cut short resumes with only the methods it did not reach.
fn save_found(link: &'static Link, profile: String, t: WifiTarget) {
    let (pair, phone) = {
        let st = link.st();
        // the pair the run started on, not one a report switched to meanwhile
        (st.probe_pair.clone().or_else(|| st.pair.clone()), st.phone_net.as_ref().and_then(|n| n.wifi_net.clone()))
    };
    let method = t.method.to_string();
    tokio::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            store::update(|f| {
                let wifi = &mut f.profiles.entry(profile).or_default().wifi;
                wifi.retain(|w| w.method != t.method);
                wifi.push(t);
            })
        })
        .await;
        if let Some(pair) = pair {
            save_probed(link, &pair, &[(method, true)], phone).await;
        }
    });
}

/// A probe failure that is its coordination carrier going away (the cable, the LE link, the data
/// link session), not the phone or the network refusing.
pub(crate) fn carrier_gone(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    ["broken pipe", "connection reset", "connection aborted", "unexpected eof", "early eof", "carrier", "10053", "10054", "not connected", "channel ended", "session ended"]
        .iter()
        .any(|k| m.contains(k))
}
