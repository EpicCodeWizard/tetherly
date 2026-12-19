//! Connectivity watcher: what the app tells the user about the cable, Bluetooth and the wireless
//! link, and the automatic profile check. Contract: `app\docs\setup-architecture.md`, section
//! "Connectivity watcher and prompts".
//!
//! Strictly event driven. The evaluation runs on app open and on an OS-reported change (usbmux
//! attach or detach, Bluetooth radio or connection status, IP interface or address change), with
//! a short debounce that only coalesces bursts. Each event re-checks only its own fact and the
//! result shows as soon as that check returns (a cable change does not wait for the Bluetooth
//! scan or the link ping). Nothing re-tests on a timer, nothing pings to keep a link alive, and a
//! failed check is not retried: the next event decides again.
//!
//! The three facts:
//! - `wired`: the PC sees the phone over usbmux.
//! - `bluetooth`: the phone answers on the Tetherly GATT service.
//! - `wifi`: the current network's profile link answers one revalidate ping.

use crate::methods::MethodId;
use crate::netkey::{MatchKind, NetworkKey};
use crate::profiles::Profile;
use crate::{BoxFut, TransportChoice};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub wired: bool,
    pub bluetooth: bool,
    pub wifi: bool,
}

/// What the facts call for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// No way to reach the phone: the unskippable "Pair over Bluetooth or plug in the cable".
    pub hard: bool,
    /// Soft "Connect Bluetooth": Bluetooth is down while the cable or the wireless link is up.
    pub connect_bluetooth: bool,
    /// The wireless link is down but the phone is reachable: run ultraquick and pick a profile.
    pub auto_check: bool,
}

/// The decision table (all eight cases are in the tests).
pub fn decide(f: Facts) -> Decision {
    let any = f.wired || f.bluetooth || f.wifi;
    Decision { hard: !any, connect_bluetooth: any && !f.bluetooth, auto_check: !f.wifi && (f.wired || f.bluetooth) }
}

/// The control channel for the automatic check and the suggested standard test: the cable when it
/// is in, else Bluetooth.
pub fn check_transport(f: Facts) -> TransportChoice {
    if f.wired {
        TransportChoice::Wired
    } else {
        TransportChoice::Bluetooth
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoftKind {
    ConnectBluetooth,
    RunStandard,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalChange {
    Show(SoftKind),
    Hide(SoftKind),
}

/// Soft prompts: shown on the rising edge of a condition only. A condition that stays true is
/// never shown again, so a skip lasts until the condition clears and comes back.
#[derive(Debug, Default)]
pub struct Prompter {
    needed: BTreeSet<SoftKind>,
    open: BTreeSet<SoftKind>,
}

impl Prompter {
    pub fn update(&mut self, now: &BTreeSet<SoftKind>) -> Vec<ModalChange> {
        let mut out = Vec::new();
        for k in now.difference(&self.needed) {
            self.open.insert(*k);
            out.push(ModalChange::Show(*k));
        }
        for k in self.needed.difference(now) {
            if self.open.remove(k) {
                out.push(ModalChange::Hide(*k));
            }
        }
        self.needed = now.clone();
        out
    }

    /// The user skipped or acted on it. True when it was open.
    pub fn dismiss(&mut self, k: SoftKind) -> bool {
        self.open.remove(&k)
    }

    pub fn needed(&self, k: SoftKind) -> bool {
        self.needed.contains(&k)
    }

    pub fn open(&self) -> Vec<SoftKind> {
        self.open.iter().copied().collect()
    }
}

/// Result of the automatic check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum AutoCheck {
    /// A saved profile works here and is now active.
    Activated { profile_id: String, name: String, method: String },
    /// No saved profile works: suggest a standard test.
    NoneWork { message: String },
    /// Could not run (another profile job, no phone app answering). The previous soft state stays.
    Skipped { reason: String },
}

/// Profiles whose stored method connects now (`worked`, from ultraquick), best first: the current
/// network's own profile, then the active one, then the stronger saved plan, then the most recent
/// use. A soft order, not a filter beyond "its method connects".
pub fn rank_profiles<'a>(profiles: &'a [Profile], worked: &HashSet<MethodId>, active: Option<&str>, current: &NetworkKey) -> Vec<&'a Profile> {
    let mut v: Vec<(&Profile, RankKey)> = profiles
        .iter()
        .filter(|p| p.link.as_ref().is_some_and(|l| worked.contains(&l.method)))
        .map(|p| {
            let net = match p.network.matches(current) {
                Some(MatchKind::Exact) => 2,
                Some(_) => 1,
                None => 0,
            };
            let act = u8::from(active == Some(p.id.as_str()));
            (p, (net, act, (plan_score(p) * 1000.0) as i64, p.last_used_ms))
        })
        .collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.1));
    v.into_iter().map(|x| x.0).collect()
}

/// (network match, active, plan score x1000, last used): larger is better.
type RankKey = (u8, u8, i64, u64);

/// Mean class score of the profile's saved plan (0 without one).
pub fn plan_score(p: &Profile) -> f64 {
    let Some(plan) = p.link.as_ref().and_then(|l| l.plan_or_derive()) else { return 0.0 };
    if plan.picks.is_empty() {
        return 0.0;
    }
    plan.picks.iter().map(|k| k.score).sum::<f64>() / plan.picks.len() as f64
}

/// One evaluation's view, for the UI (`connectivity://state`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WatchState {
    pub facts: Facts,
    pub decision: Decision,
    /// The automatic check is running.
    pub checking: bool,
    pub auto: Option<AutoCheck>,
    /// Soft prompts open now.
    pub open: Vec<SoftKind>,
    pub network_label: String,
    /// What triggered it ("app opened", "usb", "bluetooth", "network", ...).
    pub reason: String,
    pub at_ms: u64,
}

/// A soft prompt to show or hide (`connectivity://modal`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModalEvent {
    pub kind: SoftKind,
    pub show: bool,
    /// Prefill for the standard test's profile name.
    pub network_label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WatchEvent {
    State(WatchState),
    Modal(ModalEvent),
    /// A line for the log only (how long each check took).
    Note(String),
}

/// What the evaluation asks of the platform. Each call is one check, made only at an evaluation.
pub trait Env: Send + Sync {
    fn wired(&self) -> BoxFut<bool>;
    fn bluetooth(&self) -> BoxFut<bool>;
    fn wifi(&self) -> BoxFut<bool>;
    fn network_label(&self) -> String;
    fn auto_check(&self, via: TransportChoice, cancel: CancellationToken) -> BoxFut<AutoCheck>;
}

/// Which facts an evaluation re-checks, and whether it runs the automatic check even when the
/// facts did not change (app open, a profile job ended).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    pub wired: bool,
    pub bluetooth: bool,
    pub wifi: bool,
    pub auto: bool,
}

impl Scope {
    pub const ALL: Scope = Scope { wired: true, bluetooth: true, wifi: true, auto: true };

    pub fn union(self, o: Scope) -> Scope {
        Scope { wired: self.wired || o.wired, bluetooth: self.bluetooth || o.bluetooth, wifi: self.wifi || o.wifi, auto: self.auto || o.auto }
    }
}

/// Holds the soft prompt state, the facts and the last view between evaluations.
pub struct Watcher {
    prompter: Mutex<Prompter>,
    last: Mutex<WatchState>,
    /// None until the first check returned.
    facts: Mutex<Option<Facts>>,
    /// Which of wired, bluetooth, wifi have been checked at least once. The hard prompt waits
    /// for all three (no flash of it while a slow check is still out).
    known: Mutex<[bool; 3]>,
    /// The newest check started per fact: an older check that returns later is dropped.
    gens: [AtomicU64; 3],
    /// The facts changed into an auto-check case and no check has concluded since.
    auto_owed: AtomicBool,
    /// One automatic check at a time (a cancelled one ends before the next starts).
    auto_lock: tokio::sync::Mutex<()>,
    sink: Arc<dyn Fn(WatchEvent) + Send + Sync>,
}

impl Watcher {
    pub fn new(sink: Arc<dyn Fn(WatchEvent) + Send + Sync>) -> Arc<Watcher> {
        Arc::new(Watcher {
            prompter: Mutex::default(),
            last: Mutex::default(),
            facts: Mutex::default(),
            known: Mutex::default(),
            gens: Default::default(),
            auto_owed: AtomicBool::new(false),
            auto_lock: tokio::sync::Mutex::new(()),
            sink,
        })
    }

    pub fn state(&self) -> WatchState {
        self.last.lock().unwrap().clone()
    }

    /// The user skipped or acted on a soft prompt. It stays closed while its condition holds.
    pub fn dismiss(&self, k: SoftKind) {
        if self.prompter.lock().unwrap().dismiss(k) {
            let label = self.last.lock().unwrap().network_label.clone();
            (self.sink)(WatchEvent::Modal(ModalEvent { kind: k, show: false, network_label: label }));
            self.publish(|s| s.open.retain(|x| *x != k));
        }
    }

    fn publish(&self, f: impl FnOnce(&mut WatchState)) {
        let s = {
            let mut g = self.last.lock().unwrap();
            f(&mut g);
            g.open = self.prompter.lock().unwrap().open();
            g.clone()
        };
        (self.sink)(WatchEvent::State(s));
    }

    fn apply(&self, now: &BTreeSet<SoftKind>, label: &str) {
        let changes = self.prompter.lock().unwrap().update(now);
        for c in changes {
            let (kind, show) = match c {
                ModalChange::Show(k) => (k, true),
                ModalChange::Hide(k) => (k, false),
            };
            (self.sink)(WatchEvent::Modal(ModalEvent { kind, show, network_label: label.to_string() }));
        }
    }

    /// The soft prompts the decision calls for before the automatic check concludes: run-standard
    /// keeps its state while the check may still change it.
    fn soft_now(&self, d: Decision) -> BTreeSet<SoftKind> {
        let mut now = BTreeSet::new();
        if d.connect_bluetooth {
            now.insert(SoftKind::ConnectBluetooth);
        }
        if d.auto_check && self.prompter.lock().unwrap().needed(SoftKind::RunStandard) {
            now.insert(SoftKind::RunStandard);
        }
        now
    }

    /// Updates the facts and shows the result at once when it changed (or `always`).
    fn set_facts(&self, f: impl FnOnce(&mut Facts), reason: &str, label: &str, always: bool) {
        let (facts, changed) = {
            let mut g = self.facts.lock().unwrap();
            let old = *g;
            let mut x = old.unwrap_or_default();
            f(&mut x);
            *g = Some(x);
            (x, old != Some(x))
        };
        if !changed && !always {
            return;
        }
        let d = self.decide_known(facts);
        if changed && d.auto_check {
            self.auto_owed.store(true, AtomicOrdering::SeqCst);
        }
        self.apply(&self.soft_now(d), label);
        self.publish(|s| {
            let keep = d.auto_check && s.decision.auto_check;
            *s = WatchState {
                facts,
                decision: d,
                checking: keep && s.checking,
                auto: if d.hard { None } else { s.auto.clone() },
                open: vec![],
                network_label: label.into(),
                reason: reason.into(),
                at_ms: crate::coord::unix_ms(),
            };
        });
    }

    /// `decide`, except that the hard prompt waits until every fact was checked once.
    fn decide_known(&self, facts: Facts) -> Decision {
        let mut d = decide(facts);
        if !self.known.lock().unwrap().iter().all(|k| *k) {
            d.hard = false;
        }
        d
    }

    /// One fact's check: shown as soon as it returns, unless a newer check of it started since.
    async fn check(&self, i: usize, fut: BoxFut<bool>, reason: &str, label: &str, always: bool) {
        let gen = self.gens[i].fetch_add(1, AtomicOrdering::SeqCst) + 1;
        let t0 = std::time::Instant::now();
        let v = fut.await;
        let name = ["cable", "bluetooth", "network link"][i];
        (self.sink)(WatchEvent::Note(format!("{name} check: {v} in {} ms", t0.elapsed().as_millis())));
        if self.gens[i].load(AtomicOrdering::SeqCst) != gen {
            return;
        }
        self.known.lock().unwrap()[i] = true;
        self.set_facts(
            |f| match i {
                0 => f.wired = v,
                1 => f.bluetooth = v,
                _ => f.wifi = v,
            },
            reason,
            label,
            always,
        );
    }

    /// A full evaluation: every fact, and the automatic check when the facts call for it.
    pub async fn evaluate(&self, env: &dyn Env, reason: &str, cancel: CancellationToken) {
        self.evaluate_scope(env, reason, Scope::ALL, cancel).await
    }

    /// Re-checks the facts in `scope`, each shown as soon as its check returns. Cancelled (a
    /// newer event arrived): stops where it is; what already showed stays.
    pub async fn evaluate_scope(&self, env: &dyn Env, reason: &str, scope: Scope, cancel: CancellationToken) {
        let label = env.network_label();
        let first = self.facts.lock().unwrap().is_none();
        let scope = if first { Scope::ALL } else { scope };
        // the checks are never cancelled: each shows its result when it returns
        let label_ref = label.as_str();
        let always = scope.auto;
        tokio::join!(
            async {
                if scope.wired {
                    self.check(0, env.wired(), reason, label_ref, always).await
                }
            },
            async {
                if scope.bluetooth {
                    self.check(1, env.bluetooth(), reason, label_ref, always).await
                }
            },
            async {
                if scope.wifi {
                    self.check(2, env.wifi(), reason, label_ref, always).await
                }
            },
        );
        if cancel.is_cancelled() {
            return;
        }
        let _one = tokio::select! {
            g = self.auto_lock.lock() => g,
            _ = cancel.cancelled() => return,
        };
        let facts = self.facts.lock().unwrap().unwrap_or_default();
        let d = self.decide_known(facts);
        if !d.auto_check || !(scope.auto || self.auto_owed.load(AtomicOrdering::SeqCst)) {
            return;
        }
        self.auto_owed.store(true, AtomicOrdering::SeqCst);
        self.publish(|s| {
            s.checking = true;
            s.auto = None;
        });
        let r = tokio::select! {
            r = env.auto_check(check_transport(facts), cancel.clone()) => r,
            _ = cancel.cancelled() => return,
        };
        self.auto_owed.store(false, AtomicOrdering::SeqCst);
        let mut now = self.soft_now(d);
        let label = env.network_label();
        match &r {
            AutoCheck::NoneWork { .. } => {
                now.insert(SoftKind::RunStandard);
            }
            AutoCheck::Activated { .. } => {
                now.remove(&SoftKind::RunStandard);
            }
            AutoCheck::Skipped { .. } => {}
        }
        let activated = matches!(r, AutoCheck::Activated { .. });
        self.apply(&now, &label);
        self.publish(|s| {
            s.checking = false;
            s.auto = Some(r);
        });
        // the listing just reached the profile's method: the wireless link is up
        if activated {
            self.set_facts(|f| f.wifi = true, reason, &label, false);
        }
    }
}

/// Why an evaluation runs. Each one is an app open or an OS-reported change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trigger {
    AppOpened,
    Usb,
    Bluetooth,
    Network,
    /// A profile job (create, reconnect, list) ended; the facts may have changed under it.
    JobEnded,
    /// The phone app started or stopped answering on the cable: the cable fact and the wireless
    /// link (the phone answers its saved links only while the app runs) can both have changed.
    PhoneApp,
    /// The data link brought a link up, lost it, failed one or ended a workflow: it is the
    /// source of truth for what reaches the phone, so every fact is re-checked against it (no
    /// automatic check: the data link's own Wi-Fi workflow does that job).
    DataLink,
}

impl Trigger {
    /// What this event can have changed.
    pub fn scope(&self) -> Scope {
        match self {
            Trigger::AppOpened | Trigger::JobEnded => Scope::ALL,
            Trigger::Usb => Scope { wired: true, ..Scope::default() },
            Trigger::Bluetooth => Scope { bluetooth: true, ..Scope::default() },
            Trigger::Network => Scope { wifi: true, ..Scope::default() },
            Trigger::DataLink => Scope { wired: true, bluetooth: true, wifi: true, auto: false },
            Trigger::PhoneApp => Scope { wired: true, wifi: true, ..Scope::default() },
        }
    }

    pub fn text(&self) -> &'static str {
        match self {
            Trigger::AppOpened => "app opened",
            Trigger::Usb => "usb",
            Trigger::Bluetooth => "bluetooth",
            Trigger::Network => "network",
            Trigger::JobEnded => "profile job ended",
            Trigger::PhoneApp => "phone app",
            Trigger::DataLink => "data link",
        }
    }
}

/// Coalesces triggers (waits until `debounce` passes with no new one) and starts an evaluation
/// of the union of their scopes. Evaluations run side by side: a newer one cancels only the older
/// one's automatic check, never a fact check, so a cable change never waits on the Bluetooth scan
/// or the link ping. No timer runs while nothing happens. Ends when every sender is gone.
pub async fn run_loop<F>(mut rx: mpsc::UnboundedReceiver<Trigger>, debounce: Duration, eval: F)
where
    F: Fn(Trigger, Scope, CancellationToken) -> BoxFut<()>,
{
    let mut running: Vec<(CancellationToken, tokio::task::JoinHandle<()>)> = Vec::new();
    while let Some(t) = rx.recv().await {
        let mut last = t;
        let mut scope = last.scope();
        let mut closed = false;
        loop {
            match tokio::time::timeout(debounce, rx.recv()).await {
                Ok(Some(t)) => {
                    scope = scope.union(t.scope());
                    last = merge(last, t);
                }
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }
        running.retain(|(_, h)| !h.is_finished());
        for (ct, _) in &running {
            ct.cancel();
        }
        let ct = CancellationToken::new();
        running.push((ct.clone(), tokio::spawn(eval(last, scope, ct))));
        if closed {
            break;
        }
    }
    for (_, h) in running {
        let _ = h.await;
    }
}

/// An app open in a burst wins (it is the reason the user sees).
fn merge(a: Trigger, b: Trigger) -> Trigger {
    if a == Trigger::AppOpened {
        a
    } else {
        b
    }
}

/// OS network change notifications (IP interface and unicast address changes, both families).
/// Each callback sends [`Trigger::Network`]; dropping the handle cancels both.
#[cfg(windows)]
pub mod net_events {
    use super::Trigger;
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedSender;
    use windows::Win32::Foundation::{HANDLE, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, NotifyIpInterfaceChange, NotifyUnicastIpAddressChange, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
    };
    use windows::Win32::Networking::WinSock::AF_UNSPEC;

    static SINK: Mutex<Option<UnboundedSender<Trigger>>> = Mutex::new(None);
    /// The last network fingerprint: an event that leaves it unchanged is not a change.
    static LAST: Mutex<Option<String>> = Mutex::new(None);

    /// What counts as "the network changed": per adapter, its IPv4 address, prefix and gateway,
    /// and its IPv6 /64 prefixes (not the full address: privacy addresses rotate on their own,
    /// and interface notifications also fire for metric or MTU updates). Link-local is left out.
    pub fn fingerprint(table: &[crate::netinfo::Adapter]) -> String {
        use std::net::IpAddr;
        let mut parts: Vec<String> = table
            .iter()
            .filter_map(|a| match a.ip {
                IpAddr::V4(ip) if !ip.is_link_local() && !ip.is_loopback() => Some(format!("{}|{}/{}|{:?}", a.guid, ip, a.prefix, a.gateway)),
                IpAddr::V6(ip) if (ip.segments()[0] & 0xffc0) != 0xfe80 && !ip.is_loopback() => {
                    let s = ip.segments();
                    Some(format!("{}|{:x}:{:x}:{:x}:{:x}::/64", a.guid, s[0], s[1], s[2], s[3]))
                }
                _ => None,
            })
            .collect();
        parts.sort();
        parts.dedup();
        parts.join(";")
    }

    fn send() {
        let fp = fingerprint(&crate::netinfo::adapters());
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(fp.as_str()) {
                return;
            }
            *last = Some(fp);
        }
        if let Some(tx) = SINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send(Trigger::Network);
        }
    }

    unsafe extern "system" fn on_iface(_: *const core::ffi::c_void, _: *const MIB_IPINTERFACE_ROW, _: MIB_NOTIFICATION_TYPE) {
        send();
    }

    unsafe extern "system" fn on_addr(_: *const core::ffi::c_void, _: *const MIB_UNICASTIPADDRESS_ROW, _: MIB_NOTIFICATION_TYPE) {
        send();
    }

    pub struct NetEvents {
        handles: Vec<HANDLE>,
    }

    // SAFETY: the handles are opaque notification ids, only passed back to CancelMibChangeNotify2.
    unsafe impl Send for NetEvents {}
    unsafe impl Sync for NetEvents {}

    impl Drop for NetEvents {
        fn drop(&mut self) {
            for h in self.handles.drain(..) {
                // SAFETY: a handle returned by a Notify* call, cancelled once
                unsafe {
                    let _ = CancelMibChangeNotify2(h);
                }
            }
            *SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// One subscriber per process (a second call replaces the first's sender).
    pub fn subscribe(tx: UnboundedSender<Trigger>) -> Result<NetEvents, String> {
        *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(fingerprint(&crate::netinfo::adapters()));
        let mut ev = NetEvents { handles: Vec::new() };
        let mut h = HANDLE::default();
        // SAFETY: valid callback, no context, out handle on the stack
        let r = unsafe { NotifyIpInterfaceChange(AF_UNSPEC, Some(on_iface), None, false, &mut h) };
        if r != NO_ERROR {
            return Err(format!("NotifyIpInterfaceChange failed ({})", r.0));
        }
        ev.handles.push(h);
        let mut h = HANDLE::default();
        // SAFETY: as above
        let r = unsafe { NotifyUnicastIpAddressChange(AF_UNSPEC, Some(on_addr), None, false, &mut h) };
        if r != NO_ERROR {
            return Err(format!("NotifyUnicastIpAddressChange failed ({})", r.0));
        }
        ev.handles.push(h);
        Ok(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn network_fingerprint_ignores_privacy_rotation_and_sees_real_changes() {
        use crate::netinfo::Adapter;
        let ad = |ip: &str, prefix: u8, gw: Option<&str>| Adapter {
            ip: ip.parse().unwrap(),
            prefix,
            index: 7,
            alias: "Wi-Fi".into(),
            desc: "Intel".into(),
            ieee80211: true,
            guid: "{A}".into(),
            gateway: gw.map(|g| g.parse().unwrap()),
        };
        let fp = net_events::fingerprint;
        let base = vec![ad("10.0.0.5", 24, Some("10.0.0.1")), ad("2001:db8:1:2::aaaa", 64, None), ad("fe80::1", 64, None)];
        let rotated = vec![ad("10.0.0.5", 24, Some("10.0.0.1")), ad("2001:db8:1:2::bbbb", 64, None), ad("fe80::2", 64, None)];
        assert_eq!(fp(&base), fp(&rotated), "a new privacy address or link-local is not a change");
        let moved = vec![ad("192.168.4.20", 24, Some("192.168.4.1")), ad("2001:db8:9:9::1", 64, None)];
        assert_ne!(fp(&base), fp(&moved), "another network is a change");
        let gw = vec![ad("10.0.0.5", 24, Some("10.0.0.254")), ad("2001:db8:1:2::aaaa", 64, None)];
        assert_ne!(fp(&base), fp(&gw), "a new gateway is a change");
    }
    use std::sync::atomic::{AtomicU32, Ordering};

    fn f(wired: bool, bluetooth: bool, wifi: bool) -> Facts {
        Facts { wired, bluetooth, wifi }
    }

    #[test]
    fn the_eight_cases() {
        let d = |w, b, x| decide(f(w, b, x));
        let row = |hard, bt, auto| Decision { hard, connect_bluetooth: bt, auto_check: auto };
        assert_eq!(d(false, false, false), row(true, false, false));
        assert_eq!(d(false, false, true), row(false, true, false));
        assert_eq!(d(false, true, false), row(false, false, true));
        assert_eq!(d(false, true, true), row(false, false, false));
        assert_eq!(d(true, false, false), row(false, true, true));
        assert_eq!(d(true, false, true), row(false, true, false));
        assert_eq!(d(true, true, false), row(false, false, true));
        assert_eq!(d(true, true, true), row(false, false, false));
        assert_eq!(check_transport(f(true, true, false)), TransportChoice::Wired);
        assert_eq!(check_transport(f(false, true, false)), TransportChoice::Bluetooth);
    }

    #[test]
    fn soft_prompts_show_once_per_condition() {
        let mut p = Prompter::default();
        let bt: BTreeSet<_> = [SoftKind::ConnectBluetooth].into();
        let none = BTreeSet::new();
        assert_eq!(p.update(&bt), vec![ModalChange::Show(SoftKind::ConnectBluetooth)]);
        assert!(p.update(&bt).is_empty(), "same condition: not shown again");
        assert!(p.dismiss(SoftKind::ConnectBluetooth));
        assert!(p.update(&bt).is_empty(), "a skip lasts while the condition holds");
        assert!(p.update(&none).is_empty(), "already closed: nothing to hide");
        assert_eq!(p.update(&bt), vec![ModalChange::Show(SoftKind::ConnectBluetooth)], "it came back");
        assert_eq!(p.update(&none), vec![ModalChange::Hide(SoftKind::ConnectBluetooth)], "cleared while open: hidden");
    }

    struct Fake {
        facts: Mutex<Facts>,
        auto: Mutex<AutoCheck>,
        auto_calls: AtomicU32,
        auto_delay: Duration,
        slow_calls: AtomicU32,
    }

    impl Fake {
        fn new(fx: Facts, auto: AutoCheck) -> Arc<Fake> {
            Arc::new(Fake { facts: Mutex::new(fx), auto: Mutex::new(auto), auto_calls: AtomicU32::new(0), auto_delay: Duration::ZERO, slow_calls: AtomicU32::new(0) })
        }
    }

    impl Env for Fake {
        fn wired(&self) -> BoxFut<bool> {
            let v = self.facts.lock().unwrap().wired;
            Box::pin(async move { v })
        }
        // the real Bluetooth scan and link ping take seconds
        fn bluetooth(&self) -> BoxFut<bool> {
            self.slow_calls.fetch_add(1, Ordering::SeqCst);
            let v = self.facts.lock().unwrap().bluetooth;
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(4)).await;
                v
            })
        }
        fn wifi(&self) -> BoxFut<bool> {
            self.slow_calls.fetch_add(1, Ordering::SeqCst);
            let v = self.facts.lock().unwrap().wifi;
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(4)).await;
                v
            })
        }
        fn network_label(&self) -> String {
            "Home Wi-Fi".into()
        }
        fn auto_check(&self, _via: TransportChoice, _c: CancellationToken) -> BoxFut<AutoCheck> {
            self.auto_calls.fetch_add(1, Ordering::SeqCst);
            let r = self.auto.lock().unwrap().clone();
            let d = self.auto_delay;
            Box::pin(async move {
                tokio::time::sleep(d).await;
                r
            })
        }
    }

    type Sink = Arc<dyn Fn(WatchEvent) + Send + Sync>;

    fn collect() -> (Arc<Mutex<Vec<WatchEvent>>>, Sink) {
        let v: Arc<Mutex<Vec<WatchEvent>>> = Arc::default();
        let v2 = v.clone();
        (v, Arc::new(move |e| v2.lock().unwrap().push(e)))
    }

    fn modals(v: &Mutex<Vec<WatchEvent>>) -> Vec<(SoftKind, bool)> {
        v.lock().unwrap().iter().filter_map(|e| if let WatchEvent::Modal(m) = e { Some((m.kind, m.show)) } else { None }).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_cable_change_shows_at_once_without_the_slow_checks() {
        let (ev, sink) = collect();
        let w = Watcher::new(sink);
        let env = Fake::new(f(true, false, false), AutoCheck::Skipped { reason: "not listening".into() });
        w.evaluate(env.as_ref(), "app opened", CancellationToken::new()).await;
        let slow = env.slow_calls.load(Ordering::SeqCst);
        // unplugged: only the cable is re-checked, and the hard prompt is up at once
        *env.facts.lock().unwrap() = f(false, false, false);
        let t0 = tokio::time::Instant::now();
        w.evaluate_scope(env.as_ref(), "usb", Trigger::Usb.scope(), CancellationToken::new()).await;
        assert!(t0.elapsed() < Duration::from_millis(10));
        assert!(w.state().decision.hard && !w.state().facts.wired);
        assert_eq!(env.slow_calls.load(Ordering::SeqCst), slow);
        assert_eq!(modals(&ev).last(), Some(&(SoftKind::ConnectBluetooth, false)));
        // plugged back in: shows at once; the facts changed, so the owed check runs
        *env.facts.lock().unwrap() = f(true, false, false);
        let calls = env.auto_calls.load(Ordering::SeqCst);
        w.evaluate_scope(env.as_ref(), "usb", Trigger::Usb.scope(), CancellationToken::new()).await;
        assert!(w.state().facts.wired && !w.state().decision.hard);
        assert_eq!(env.auto_calls.load(Ordering::SeqCst), calls + 1);
        // the same cable state again: nothing published, no check (no data spent)
        let shown = |v: &Mutex<Vec<WatchEvent>>| v.lock().unwrap().iter().filter(|e| !matches!(e, WatchEvent::Note(_))).count();
        let n = shown(&ev);
        w.evaluate_scope(env.as_ref(), "usb", Trigger::Usb.scope(), CancellationToken::new()).await;
        assert_eq!(shown(&ev), n);
        assert_eq!(env.auto_calls.load(Ordering::SeqCst), calls + 1);
    }

    #[test]
    fn a_cancelled_scope_is_carried_into_the_next() {
        assert_eq!(Trigger::Usb.scope().union(Trigger::Network.scope()), Scope { wired: true, wifi: true, ..Scope::default() });
        assert_eq!(Trigger::Bluetooth.scope().union(Trigger::AppOpened.scope()), Scope::ALL);
    }

    #[tokio::test(start_paused = true)]
    async fn evaluation_follows_the_table_and_dedupes() {
        let (ev, sink) = collect();
        let w = Watcher::new(sink);
        // cable, no Bluetooth, no wifi, nothing works: both soft prompts, the check ran once
        let env = Fake::new(f(true, false, false), AutoCheck::NoneWork { message: "none".into() });
        w.evaluate(env.as_ref(), "app opened", CancellationToken::new()).await;
        assert_eq!(modals(&ev), vec![(SoftKind::ConnectBluetooth, true), (SoftKind::RunStandard, true)]);
        assert_eq!(env.auto_calls.load(Ordering::SeqCst), 1);
        let s = w.state();
        assert!(!s.checking && matches!(s.auto, Some(AutoCheck::NoneWork { .. })) && s.open.len() == 2);
        // the same facts again (an unrelated event): no prompt again
        w.evaluate(env.as_ref(), "network", CancellationToken::new()).await;
        assert_eq!(modals(&ev).len(), 2);
        // skip Bluetooth, then a profile starts working: run-standard hides, Bluetooth stays skipped
        w.dismiss(SoftKind::ConnectBluetooth);
        *env.auto.lock().unwrap() = AutoCheck::Activated { profile_id: "a".into(), name: "Home".into(), method: "tcp-ipv6 (diff)".into() };
        w.evaluate(env.as_ref(), "usb", CancellationToken::new()).await;
        assert_eq!(modals(&ev)[2..], [(SoftKind::ConnectBluetooth, false), (SoftKind::RunStandard, false)]);
        // everything up: nothing at all, no check
        *env.facts.lock().unwrap() = f(true, true, true);
        let calls = env.auto_calls.load(Ordering::SeqCst);
        w.evaluate(env.as_ref(), "bluetooth", CancellationToken::new()).await;
        assert_eq!(env.auto_calls.load(Ordering::SeqCst), calls);
        assert_eq!(modals(&ev).len(), 4);
        // nothing at all: hard, no soft prompt, no check
        *env.facts.lock().unwrap() = f(false, false, false);
        w.evaluate(env.as_ref(), "usb", CancellationToken::new()).await;
        assert!(w.state().decision.hard && w.state().open.is_empty());
        assert_eq!(env.auto_calls.load(Ordering::SeqCst), calls);
    }

    #[tokio::test(start_paused = true)]
    async fn a_skipped_check_keeps_the_previous_prompt() {
        let (ev, sink) = collect();
        let w = Watcher::new(sink);
        let env = Fake::new(f(false, true, false), AutoCheck::NoneWork { message: "none".into() });
        w.evaluate(env.as_ref(), "app opened", CancellationToken::new()).await;
        assert_eq!(modals(&ev), vec![(SoftKind::RunStandard, true)]);
        *env.auto.lock().unwrap() = AutoCheck::Skipped { reason: "busy".into() };
        w.evaluate(env.as_ref(), "network", CancellationToken::new()).await;
        assert_eq!(modals(&ev).len(), 1, "not hidden, not shown again");
        assert!(w.state().open.contains(&SoftKind::RunStandard));
    }

    #[tokio::test(start_paused = true)]
    async fn bursts_coalesce_and_a_new_event_cancels_the_running_one() {
        let (tx, rx) = mpsc::unbounded_channel();
        let runs: Arc<Mutex<Vec<(Trigger, bool)>>> = Arc::default();
        let started: Arc<Mutex<Vec<Trigger>>> = Arc::default();
        let r2 = runs.clone();
        let s2 = started.clone();
        let task = tokio::spawn(run_loop(rx, Duration::from_millis(1500), move |t, _scope, ct: CancellationToken| -> BoxFut<()> {
            let r = r2.clone();
            s2.lock().unwrap().push(t.clone());
            Box::pin(async move {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => r.lock().unwrap().push((t, true)),
                    _ = ct.cancelled() => r.lock().unwrap().push((t, false)),
                }
            })
        }));
        // a burst inside the debounce window is one evaluation, and app open wins
        tx.send(Trigger::AppOpened).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        tx.send(Trigger::Network).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        tx.send(Trigger::Usb).unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(*runs.lock().unwrap(), vec![(Trigger::AppOpened, true)]);
        // an event while evaluating cancels it; the newer one runs after its own debounce
        tx.send(Trigger::Bluetooth).unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        tx.send(Trigger::Network).unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        // the older one is told to stop (its automatic check ends), the newer one runs to the end
        assert_eq!(*started.lock().unwrap(), vec![Trigger::AppOpened, Trigger::Bluetooth, Trigger::Network]);
        assert_eq!(runs.lock().unwrap()[1..], [(Trigger::Bluetooth, false), (Trigger::Network, true)]);
        // quiet: nothing runs on its own
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(started.lock().unwrap().len(), 3);
        drop(tx);
        task.await.unwrap();
    }

    #[test]
    fn profiles_rank_by_network_then_active_then_plan_then_use() {
        use crate::methods::Set;
        use crate::netkey::{NetKind, NetworkFacts};
        let key = |id: &str| NetworkKey::from_facts(&NetworkFacts { kind: Some(NetKind::Wifi), nlm_id: Some(id.into()), ssid: Some(id.into()), gateway_mac: Some(id.into()), ..Default::default() });
        let link = |m: &str| -> crate::store::StoredLink {
            serde_json::from_value(serde_json::json!({
                "version": 2, "chosen_at_ms": 0, "method": {"set": "diff", "name": m}, "reliable": true, "client": "pc",
                "peer_addr": null, "phone_detail": null, "local_ip": null, "if_index": null, "iface": null, "ports": {},
                "pc_token": "", "phone_token": "", "cert_pin": null, "cert_der": null, "cert_key": null,
                "network": {}, "media": null, "metrics": null
            }))
            .unwrap()
        };
        let prof = |id: &str, net: &str, m: Option<&str>, used: u64| Profile {
            id: id.into(),
            name: id.into(),
            network: key(net),
            link: m.map(link),
            transport: None,
            created_ms: 0,
            updated_ms: 0,
            last_used_ms: used,
        };
        let ps = vec![prof("old", "B", Some("tcp-ipv6"), 1), prof("recent", "B", Some("tcp-ipv6"), 9), prof("here", "A", Some("tcp-ipv6"), 0), prof("dead", "A", Some("udp-upnp"), 99), prof("nolink", "A", None, 99)];
        let worked: HashSet<MethodId> = [MethodId::new(Set::Diff, "tcp-ipv6")].into();
        let names = |v: Vec<&Profile>| v.into_iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(names(rank_profiles(&ps, &worked, None, &key("A"))), ["here", "recent", "old"]);
        assert_eq!(names(rank_profiles(&ps, &worked, Some("old"), &key("Z"))), ["old", "recent", "here"]);
        assert!(rank_profiles(&ps, &HashSet::new(), None, &key("A")).is_empty());
    }
}
