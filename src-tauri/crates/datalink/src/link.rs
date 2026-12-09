//! The link: which transports are up, which one is active, the events, and the feature API.
//!
//! Active is the fastest up wired or wifi transport by measured goodput (wired ranks above every
//! wifi until its own test is done); Bluetooth only when neither is up. Everything is driven by
//! events: carrier and keepalive loss, the usbmux attach and detach notifications, the BLE link's
//! status change, and the hints the app forwards ([`Hint`]). No timers besides the 2 s ping.

use crate::channel::{block_on, Channel, ChannelStatus};
use crate::session::Session;
use crate::transport::{Bluetooth, Class, Kind, Transport, TransportId, Wifi, WifiTarget, Wired};
use crate::wire::Priority;
use crate::{pace, probe, services, speed, store, OpenError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Part of the paired phone's Bluetooth name, as the coordination channel uses it.
pub const PHONE_NAME_HINT: &str = "iphone";
/// A measured transport replaces the active one only when it is this much faster: a re-test that
/// lands a few percent either way must not move every open channel.
const SWITCH_MARGIN: f64 = 1.1;

fn mbps_to_bytes(mbps: f64) -> u64 {
    (mbps * 125_000.0).max(1.0) as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// The transport features are routed to now (None: nothing is up).
    Active { transport: Option<TransportId> },
    Up { transport: TransportId, class: Class },
    Down { transport: TransportId, reason: String },
    /// Bringing a transport up failed (the reason is for the UI).
    Failed { transport: TransportId, message: String },
    /// The services features may open now, and the ones refused for bandwidth.
    Availability { allowed: Vec<String>, refused: Vec<String> },
    Probe { progress: ProbeProgress },
    Speed { transport: TransportId, mbps: f64, up_mbps: f64, down_mbps: f64 },
    /// The phone's service list on a transport changed (frame `services`).
    Services { transport: TransportId, services: Vec<String> },
    /// The speed figure channels on `transport` see changed (re-measured, saved figure loaded), or
    /// the active transport changed and channels move to it.
    Link { transport: TransportId, class: Class, bytes_per_sec: u64, measured: bool },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum ProbeProgress {
    Started { via: Kind },
    /// The saved profile's wifi transports came up without a probe.
    Revalidated { wifi: Vec<TransportId> },
    Linkprobe { progress: linkprobe::Progress },
    Finished { outcome: linkprobe::Outcome, message: String, wifi: Vec<TransportId> },
    Skipped { reason: String },
}

/// OS events the app already listens to, forwarded so the link reacts without polling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    /// A phone was attached to or detached from USB.
    Usb,
    /// The phone app started answering on the cable.
    PhoneApp,
    /// The radio, the phone's BLE connection or its advertisement changed.
    Bluetooth,
    /// The network fingerprint changed.
    Network,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TransportInfo {
    pub transport: Option<TransportId>,
    pub class: Option<Class>,
    pub active: bool,
    /// Measured, else last saved, else the probe's figure; None for wired before its test.
    pub mbps: Option<f64>,
    pub measured: bool,
    pub up_mbps: Option<f64>,
    pub down_mbps: Option<f64>,
    pub testing: bool,
    /// The speed test waits for realtime channels on a path it would share to close.
    #[serde(default)]
    pub speed_deferred: bool,
    /// What channels on it see (`Channel::link`).
    #[serde(default)]
    pub bytes_per_sec: u64,
    /// Open realtime channels with their measured rates, and the caps they put on the rest.
    #[serde(default)]
    pub sharing: crate::pace::Sharing,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub active: Option<TransportId>,
    pub transports: Vec<TransportInfo>,
    pub connecting: Vec<TransportId>,
    pub allowed: Vec<String>,
    pub refused: Vec<String>,
    pub phone_id: Option<String>,
    pub profile_id: Option<String>,
    pub probe_running: bool,
    pub last_probe: Option<ProbeProgress>,
    /// The last failure per transport, for the UI.
    pub errors: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Default)]
struct Rank {
    mbps: f64,
    up: f64,
    down: f64,
    measured: bool,
    testing: bool,
    deferred: bool,
}

#[derive(Default)]
pub(crate) struct State {
    started: bool,
    want_bluetooth: bool,
    pub(crate) sessions: BTreeMap<TransportId, Arc<Session>>,
    connecting: BTreeSet<TransportId>,
    rank: BTreeMap<TransportId, Rank>,
    /// Goodput the probe saw for each wifi transport.
    probe_mbps: BTreeMap<TransportId, f64>,
    wifi: BTreeMap<TransportId, WifiTarget>,
    active: Option<TransportId>,
    availability: Option<(Vec<String>, Vec<String>)>,
    phone_id: Option<String>,
    pub(crate) profile_id: Option<String>,
    saved_speeds: BTreeMap<String, f64>,
    pub(crate) probe_running: bool,
    pub(crate) last_probe: Option<ProbeProgress>,
    pub(crate) probed_nets: HashSet<String>,
    usb_listening: bool,
    wired_device: Option<(i64, CancellationToken)>,
    errors: BTreeMap<String, String>,
}

pub struct Link {
    rt: tokio::runtime::Runtime,
    st: Mutex<State>,
    ev: broadcast::Sender<Event>,
    pc_id: OnceLock<String>,
    /// In a `--tool` child: whether this link is the app's (over a pipe) or its own.
    pub(crate) child: crate::share::ChildState,
}

static LINK: OnceLock<Link> = OnceLock::new();

impl Link {
    pub fn global() -> &'static Link {
        LINK.get_or_init(|| Link {
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("datalink").enable_all().build().expect("datalink runtime"),
            st: Mutex::new(State::default()),
            ev: broadcast::channel(256).0,
            pc_id: OnceLock::new(),
            child: crate::share::ChildState::new(),
        })
    }

    /// The link if anything has used it yet (no runtime is made otherwise).
    pub fn get() -> Option<&'static Link> {
        LINK.get()
    }

    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.rt
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        let rx = self.ev.subscribe();
        crate::share::kick();
        rx
    }

    pub(crate) fn emit(&self, e: Event) {
        let _ = self.ev.send(e);
    }

    fn pc_id(&self) -> String {
        self.pc_id.get_or_init(store::pc_id).clone()
    }

    pub fn active(&self) -> Option<TransportId> {
        if let Some(r) = self.child.remote_now() {
            return r.status().active;
        }
        self.st().active.clone()
    }

    /// Opens a channel to `service` on the phone over the active transport. Blocking: call from a
    /// plain thread, not from an async task (use [`Link::open_async`] there).
    pub fn open(&'static self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        block_on(self.open_async(service, priority))
    }

    /// [`Link::open`] for async code, on any tokio runtime.
    pub async fn open_async(&'static self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        let svc = service.to_string();
        self.rt.spawn(async move { self.open_inner(&svc, priority).await }).await.map_err(|e| OpenError::Io(e.to_string()))?
    }

    async fn open_inner(&'static self, service: &str, priority: Priority) -> Result<Channel, OpenError> {
        if let Some(r) = crate::share::route(self).await {
            return r.open(service, priority).await;
        }
        let s = {
            let st = self.st();
            st.active.as_ref().and_then(|a| st.sessions.get(a).cloned())
        };
        let s = s.ok_or(OpenError::NoTransport)?;
        if s.transport.class() == Class::Low && services::high_bandwidth(service) {
            return Err(OpenError::Bandwidth);
        }
        s.open(service, priority, false).await.map(|(c, _)| c)
    }

    pub fn status(&self) -> Status {
        if let Some(r) = self.child.remote_now() {
            return r.status();
        }
        crate::share::kick();
        let st = self.st();
        let transports = st
            .sessions
            .iter()
            .map(|(t, s)| {
                let r = st.rank.get(t).copied().unwrap_or_default();
                let guess = if r.measured { Some(r.mbps) } else { st.saved_speeds.get(&t.to_string()).or(st.probe_mbps.get(t)).copied() };
                TransportInfo {
                    transport: Some(t.clone()),
                    class: Some(s.transport.class()),
                    active: st.active.as_ref() == Some(t),
                    mbps: guess,
                    measured: r.measured,
                    up_mbps: r.measured.then_some(r.up),
                    down_mbps: r.measured.then_some(r.down),
                    testing: r.testing,
                    speed_deferred: r.deferred,
                    bytes_per_sec: s.link_speed().bytes_per_sec,
                    sharing: s.pacer.sharing(),
                }
            })
            .collect();
        let (allowed, refused) = st.availability.clone().unwrap_or_default();
        Status {
            active: st.active.clone(),
            transports,
            connecting: st.connecting.iter().cloned().collect(),
            allowed,
            refused,
            phone_id: st.phone_id.clone(),
            profile_id: st.profile_id.clone(),
            probe_running: st.probe_running,
            last_probe: st.last_probe.clone(),
            errors: st.errors.clone(),
        }
    }

    /// Turns the automatic part on (the first setup call does it): usb arrival brings wired up.
    pub(crate) fn start(&'static self) {
        let first = !std::mem::replace(&mut self.st().started, true);
        if first {
            self.ensure_usb_listen();
            // children this process starts use this link
            crate::share::serve(false);
        }
    }

    /// Reacts to an OS event the app saw. Ignored until a setup function ran once.
    pub fn hint(&'static self, h: Hint) {
        let (started, want_bt, bt_up) = {
            let st = self.st();
            (st.started, st.want_bluetooth, st.sessions.contains_key(&TransportId::of(Kind::Bluetooth)))
        };
        if !started {
            return;
        }
        match h {
            Hint::Usb | Hint::PhoneApp => {
                self.ensure_usb_listen();
                self.rt.spawn(async move {
                    let _ = self.try_wired().await;
                });
            }
            Hint::Bluetooth if want_bt && !bt_up => {
                self.rt.spawn(async move {
                    let _ = self.try_bluetooth().await;
                });
            }
            Hint::Bluetooth => {}
            Hint::Network => {
                self.rt.spawn(async move { self.network_changed().await });
            }
        }
    }

    async fn network_changed(&'static self) {
        let have: HashSet<std::net::IpAddr> = tokio::task::spawn_blocking(|| linkprobe::netinfo::adapters().into_iter().map(|a| a.ip).collect()).await.unwrap_or_default();
        let lost: Vec<Arc<Session>> = {
            let st = self.st();
            st.wifi
                .iter()
                .filter(|(_, t)| t.local_ip.is_some_and(|ip| !have.contains(&ip)))
                .filter_map(|(id, _)| st.sessions.get(id).cloned())
                .collect()
        };
        for s in lost {
            s.transport.gone().cancel();
        }
        let (base_up, wifi_up) = {
            let st = self.st();
            (st.sessions.keys().any(|t| t.kind != Kind::Wifi), st.sessions.keys().any(|t| t.kind == Kind::Wifi))
        };
        if base_up && !wifi_up {
            let _ = probe::run(self, true).await;
        }
    }

    /// usbmux `Listen`: attach brings wired up at once, detach takes it down. When the session
    /// ends (Apple's service stopped) it is reopened by the next hint, not on a timer.
    fn ensure_usb_listen(&'static self) {
        if std::mem::replace(&mut self.st().usb_listening, true) {
            return;
        }
        self.rt.spawn(async move {
            use usb::usbmux::aio::{UsbmuxClient, UsbmuxEvent};
            let c = crate::transport_usbmux();
            if let Ok(mut s) = c.listen().await {
                while let Ok(Some(e)) = UsbmuxClient::next_event(&mut s).await {
                    match e {
                        UsbmuxEvent::Attached(d) if d.is_usb() => {
                            self.rt.spawn(async move {
                                let _ = self.try_wired().await;
                            });
                        }
                        UsbmuxEvent::Detached(id) => {
                            let g = self.st().wired_device.as_ref().filter(|(d, _)| *d == id).map(|(_, g)| g.clone());
                            if let Some(g) = g {
                                g.cancel();
                            }
                        }
                        _ => {}
                    }
                }
            }
            self.st().usb_listening = false;
        });
    }

    pub(crate) async fn try_wired(&'static self) -> Result<(), String> {
        let id = TransportId::of(Kind::Wired);
        if self.is_up_or_connecting(&id) {
            return Ok(());
        }
        let w = match Wired::find().await {
            Ok(w) => w,
            Err(e) => return Err(self.failed(&id, e.to_string())),
        };
        let (dev, gone) = (w.device_id, w.gone());
        self.st().wired_device = Some((dev, gone));
        self.bring_up(Arc::new(w)).await
    }

    pub(crate) async fn try_bluetooth(&'static self) -> Result<(), String> {
        self.st().want_bluetooth = true;
        let id = TransportId::of(Kind::Bluetooth);
        if self.is_up_or_connecting(&id) {
            return Ok(());
        }
        self.bring_up(Arc::new(Bluetooth::new(PHONE_NAME_HINT))).await
    }

    /// Brings up every target at once; returns the ones that came up.
    pub(crate) async fn bring_up_wifi(&'static self, targets: Vec<WifiTarget>, pc_token: &str) -> Vec<TransportId> {
        let mut set = tokio::task::JoinSet::new();
        for t in targets {
            let w = Wifi::new(t.clone(), pc_token);
            let id = w.id();
            {
                let mut st = self.st();
                if let Some(m) = t.probe_mbps {
                    st.probe_mbps.insert(id.clone(), m);
                }
                st.wifi.insert(id.clone(), t);
            }
            set.spawn(async move { (id, self.bring_up(Arc::new(w)).await.is_ok()) });
        }
        let mut up = Vec::new();
        while let Some(r) = set.join_next().await {
            if let Ok((id, true)) = r {
                up.push(id);
            }
        }
        up
    }

    fn is_up_or_connecting(&self, id: &TransportId) -> bool {
        let st = self.st();
        st.sessions.contains_key(id) || st.connecting.contains(id)
    }

    fn failed(&self, id: &TransportId, message: String) -> String {
        self.st().errors.insert(id.to_string(), message.clone());
        self.emit(Event::Failed { transport: id.clone(), message: message.clone() });
        message
    }

    /// Brings up any transport, as the setup functions do for the real ones. Test harness only:
    /// it points the link at a loopback carrier without touching USB or the network.
    #[cfg(feature = "test-harness")]
    pub async fn attach(&'static self, t: Arc<dyn Transport>) -> Result<(), String> {
        let l = self;
        self.rt.spawn(async move { l.bring_up(t).await }).await.map_err(|e| e.to_string())?
    }

    // boxed: the background probe it starts brings up wifi through here again
    fn bring_up(&'static self, t: Arc<dyn Transport>) -> crate::BoxFut<Result<(), String>> {
        Box::pin(async move {
        let id = t.id();
        {
            let mut st = self.st();
            if st.sessions.contains_key(&id) || !st.connecting.insert(id.clone()) {
                return Ok(());
            }
        }
        let phone_id = self.st().phone_id.clone();
        let r = Session::start(t.clone(), &self.pc_id(), phone_id).await;
        self.st().connecting.remove(&id);
        let s = match r {
            Ok(s) => s,
            Err(e) => return Err(self.failed(&id, e.to_string())),
        };
        {
            let mut st = self.st();
            st.errors.remove(&id.to_string());
            if !s.phone_id.is_empty() {
                st.phone_id = Some(s.phone_id.clone());
            }
            st.sessions.insert(id.clone(), s.clone());
            st.rank.insert(id.clone(), Rank::default());
            // the link speed until the speed test: last saved, else the probe's figure
            if let Some(m) = st.saved_speeds.get(&id.to_string()).or(st.probe_mbps.get(&id)) {
                s.set_speed(mbps_to_bytes(*m), false);
            }
        }
        self.emit(Event::Up { transport: id.clone(), class: t.class() });
        self.rt.spawn(self.follow_services(s.clone()));
        let gone = t.gone();
        let watched = s.clone();
        self.rt.spawn(async move {
            tokio::select! {
                _ = watched.down.cancelled() => {}
                _ = gone.cancelled() => watched.set_down("the transport went away", ChannelStatus::Moved),
            }
            self.session_down(&watched);
        });
        self.repick();
        if t.class() == Class::High {
            self.rt.spawn(self.measure(s));
        }
        if matches!(id.kind, Kind::Wired | Kind::Bluetooth) {
            self.rt.spawn(async move {
                let _ = probe::run(self, true).await;
            });
        }
        Ok(())
    })
    }

    fn session_down(&'static self, s: &Arc<Session>) {
        {
            let mut st = self.st();
            if st.sessions.get(&s.tid).is_some_and(|x| x.id == s.id) {
                st.sessions.remove(&s.tid);
                st.rank.remove(&s.tid);
                if s.tid.kind == Kind::Wired {
                    st.wired_device = None;
                }
            } else {
                return;
            }
        }
        self.emit(Event::Down { transport: s.tid.clone(), reason: s.reason() });
        self.repick();
    }

    /// Frame `services` from the phone: the new list counts for availability at once, and the
    /// events wake features that got `unknown_service`.
    async fn follow_services(&'static self, s: Arc<Session>) {
        let mut rx = s.services_watch();
        loop {
            tokio::select! {
                r = rx.changed() => if r.is_err() { return },
                _ = s.down.cancelled() => return,
            }
            let list = rx.borrow_and_update().clone();
            let current = self.st().sessions.get(&s.tid).is_some_and(|x| x.id == s.id);
            if !current {
                return;
            }
            self.emit(Event::Services { transport: s.tid.clone(), services: list });
            self.repick();
        }
    }

    fn emit_link(&self, s: &Session) {
        let l = s.link_speed();
        self.emit(Event::Link { transport: s.tid.clone(), class: l.class, bytes_per_sec: l.bytes_per_sec, measured: l.measured });
    }

    /// A realtime channel is open on `t` or on a transport whose path the test would share.
    fn realtime_near(&self, t: &TransportId) -> bool {
        self.st().sessions.values().any(|o| shares_path(&o.tid, t) && o.pacer.realtime_open() > 0)
    }

    fn set_test_state(&self, t: &TransportId, testing: bool, deferred: bool) {
        if let Some(r) = self.st().rank.get_mut(t) {
            r.testing = testing;
            r.deferred = deferred;
        }
    }

    async fn measure(&'static self, s: Arc<Session>) {
        let tid = s.tid.clone();
        let run = || speed::run(&s);
        let res = when_quiet(|| self.realtime_near(&tid), &s.down, |testing, deferred| self.set_test_state(&tid, testing, deferred), run).await;
        let Some(res) = res else { return };
        let profile = {
            let mut st = self.st();
            let Some(r) = st.rank.get_mut(&s.tid) else { return };
            r.testing = false;
            match &res {
                Ok(m) => {
                    *r = Rank { mbps: m.mbps, up: m.up_mbps, down: m.down_mbps, measured: true, testing: false, deferred: false };
                    st.saved_speeds.insert(s.tid.to_string(), m.mbps);
                }
                Err(e) => {
                    st.errors.insert(s.tid.to_string(), format!("speed test: {e}"));
                }
            }
            st.profile_id.clone()
        };
        if let Ok(m) = res {
            // outside the state lock: it queues a frame for the phone
            s.set_speed(mbps_to_bytes(m.mbps), true);
            self.emit(Event::Speed { transport: s.tid.clone(), mbps: m.mbps, up_mbps: m.up_mbps, down_mbps: m.down_mbps });
            self.emit_link(&s);
            if let Some(p) = profile {
                let key = s.tid.to_string();
                let _ = tokio::task::spawn_blocking(move || store::update(|f| f.profiles.entry(p).or_default().speeds.insert(key, m.mbps))).await;
            }
            self.repick();
        }
    }

    /// The profile in use is known: its saved speeds rank transports until they are re-measured,
    /// and speeds measured before it was known are saved under it.
    pub(crate) fn set_profile(&self, id: &str) {
        let saved = store::profile(id).speeds;
        let (measured, unmeasured): (Vec<(String, f64)>, Vec<(Arc<Session>, f64)>) = {
            let mut st = self.st();
            st.profile_id = Some(id.to_string());
            for (k, v) in saved {
                st.saved_speeds.entry(k).or_insert(v);
            }
            let measured = st.rank.iter().filter(|(_, r)| r.measured).map(|(t, r)| (t.to_string(), r.mbps)).collect();
            // sessions still on a guess take the saved figure until their test
            let unmeasured = st
                .sessions
                .iter()
                .filter(|(t, _)| !st.rank.get(*t).is_some_and(|r| r.measured))
                .filter_map(|(t, s)| st.saved_speeds.get(&t.to_string()).map(|m| (s.clone(), *m)))
                .collect();
            (measured, unmeasured)
        };
        if !measured.is_empty() {
            store::update(|f| f.profiles.entry(id.to_string()).or_default().speeds.extend(measured));
        }
        for (s, m) in unmeasured {
            if s.set_speed(mbps_to_bytes(m), false) {
                self.emit_link(&s);
            }
        }
        self.repick();
    }

    fn score(st: &State, t: &TransportId) -> f64 {
        let r = st.rank.get(t).copied().unwrap_or_default();
        if r.measured {
            return r.mbps;
        }
        match t.kind {
            // provisional: above every wifi until its own test is done
            Kind::Wired => f64::INFINITY,
            _ => st.saved_speeds.get(&t.to_string()).or(st.probe_mbps.get(t)).copied().unwrap_or(0.0),
        }
    }

    fn pick(st: &State) -> Option<TransportId> {
        let high: Vec<&TransportId> = st.sessions.keys().filter(|t| t.kind != Kind::Bluetooth).collect();
        if high.is_empty() {
            return st.sessions.keys().find(|t| t.kind == Kind::Bluetooth).cloned();
        }
        let best = high.iter().copied().max_by(|a, b| Self::score(st, a).total_cmp(&Self::score(st, b)))?;
        if let Some(cur) = st.active.as_ref().filter(|c| c.kind != Kind::Bluetooth && st.sessions.contains_key(*c)) {
            let (b, c) = (Self::score(st, best), Self::score(st, cur));
            if cur != best && c.is_finite() && b.is_finite() && b <= c * SWITCH_MARGIN {
                return Some(cur.clone());
            }
        }
        Some(best.clone())
    }

    fn repick(&self) {
        let mut moved = None;
        let mut events = Vec::new();
        {
            let mut st = self.st();
            let new = Self::pick(&st);
            if new != st.active {
                if let Some(old) = st.active.as_ref().and_then(|a| st.sessions.get(a)) {
                    moved = Some(old.clone());
                }
                st.active = new.clone();
                let link = new.as_ref().and_then(|a| st.sessions.get(a)).map(|s| (s.tid.clone(), s.link_speed()));
                events.push(Event::Active { transport: new });
                // channels move: their reopened selves see this transport's figure
                if let Some((t, l)) = link {
                    events.push(Event::Link { transport: t, class: l.class, bytes_per_sec: l.bytes_per_sec, measured: l.measured });
                }
            }
            let avail = Self::availability(&st);
            if st.availability.as_ref() != Some(&avail) {
                st.availability = Some(avail.clone());
                events.push(Event::Availability { allowed: avail.0, refused: avail.1 });
            }
        }
        // the old transport stays up (keepalive and all); only the features move
        if let Some(old) = moved {
            old.end_channels(ChannelStatus::Moved);
        }
        for e in events {
            self.emit(e);
        }
    }

    fn availability(st: &State) -> (Vec<String>, Vec<String>) {
        let Some(s) = st.active.as_ref().and_then(|a| st.sessions.get(a)) else { return (vec![], vec![]) };
        let offered = s.services().into_iter().filter(|x| !x.starts_with('_'));
        if s.transport.class() == Class::High {
            return (offered.collect(), vec![]);
        }
        let (refused, allowed): (Vec<String>, Vec<String>) = offered.partition(|x| services::high_bandwidth(x));
        let mut refused: BTreeSet<String> = refused.into_iter().collect();
        refused.extend(services::HIGH_BANDWIDTH.iter().map(|x| x.to_string()));
        (allowed, refused.into_iter().collect())
    }

    /// Ends every session with `bye` (app exit).
    pub fn shutdown(&'static self, reason: &str) {
        let all: Vec<Arc<Session>> = self.st().sessions.values().cloned().collect();
        let _g = self.rt.enter();
        for s in all {
            s.bye(reason);
        }
    }
}

/// Whether a speed test on `b` would crowd traffic on `a`: the same transport, or two wifi
/// transports (one radio and one network, whatever the method). Wired and Bluetooth are paths
/// of their own.
pub fn shares_path(a: &TransportId, b: &TransportId) -> bool {
    a == b || (a.kind == Kind::Wifi && b.kind == Kind::Wifi)
}

/// Runs `run` (the speed test) only while `busy` is false: it waits for realtime channels to
/// close, and drops a test in progress when one opens, to run it again once they are gone. Woken
/// by realtime opens and closes on any pacer, never by a timer. `state(testing, deferred)` tracks
/// it for `Status`. None when `down` fired first.
pub(crate) async fn when_quiet<T, Fut: std::future::Future<Output = T>>(busy: impl Fn() -> bool, down: &CancellationToken, state: impl Fn(bool, bool), mut run: impl FnMut() -> Fut) -> Option<T> {
    loop {
        let mut changes = pace::realtime_changes();
        if busy() {
            state(false, true);
            tokio::select! {
                r = changes.changed() => if r.is_err() { return None },
                _ = down.cancelled() => return None,
            }
            continue;
        }
        state(true, false);
        let opened = async {
            loop {
                if changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
                if busy() {
                    return;
                }
            }
        };
        tokio::select! {
            r = run() => {
                state(false, false);
                return Some(r);
            }
            _ = opened => {}
            _ = down.cancelled() => {
                state(false, false);
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pace::Pacer;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    fn wifi(n: &str) -> TransportId {
        TransportId { kind: Kind::Wifi, name: n.into() }
    }

    #[test]
    fn which_paths_are_shared() {
        let wired = TransportId::of(Kind::Wired);
        let bt = TransportId::of(Kind::Bluetooth);
        assert!(shares_path(&wired, &wired));
        assert!(shares_path(&wifi("same:tcp"), &wifi("same:tcp6")));
        assert!(!shares_path(&wired, &wifi("same:tcp")));
        assert!(!shares_path(&bt, &wifi("same:tcp")));
        assert!(!shares_path(&bt, &wired));
    }

    fn pacer() -> Arc<Pacer> {
        Arc::new(Pacer::with(pace::config_for(30_000_000), false))
    }

    #[tokio::test]
    async fn speed_test_waits_for_realtime_to_close() {
        let p = pacer();
        let cam = p.realtime("camera");
        let runs = Arc::new(AtomicU32::new(0));
        let deferred = Arc::new(Mutex::new(Vec::new()));
        let down = CancellationToken::new();
        let task = {
            let (p, runs, deferred, down) = (p.clone(), runs.clone(), deferred.clone(), down.clone());
            tokio::spawn(async move {
                when_quiet(
                    || p.realtime_open() > 0,
                    &down,
                    |t, d| deferred.lock().unwrap().push((t, d)),
                    || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        async { 42 }
                    },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0, "no test while the camera streams");
        assert_eq!(deferred.lock().unwrap().first(), Some(&(false, true)));
        drop(cam);
        let r = tokio::time::timeout(Duration::from_secs(2), task).await.expect("ran once realtime closed").unwrap();
        assert_eq!(r, Some(42));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(deferred.lock().unwrap().last(), Some(&(false, false)));
    }

    #[tokio::test]
    async fn realtime_opening_mid_test_restarts_it_later() {
        let p = pacer();
        let runs = Arc::new(AtomicU32::new(0));
        let down = CancellationToken::new();
        let task = {
            let (p, runs, down) = (p.clone(), runs.clone(), down.clone());
            tokio::spawn(async move {
                when_quiet(
                    || p.realtime_open() > 0,
                    &down,
                    |_, _| {},
                    || {
                        let n = runs.fetch_add(1, Ordering::SeqCst);
                        async move {
                            // the first run is long enough to be interrupted
                            if n == 0 {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                            n
                        }
                    },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mic = p.realtime("microphone");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        drop(mic);
        let r = tokio::time::timeout(Duration::from_secs(2), task).await.expect("second run").unwrap();
        assert_eq!(r, Some(1));
    }

    #[tokio::test]
    async fn down_ends_a_deferred_test() {
        let p = pacer();
        let _cam = p.realtime("camera");
        let down = CancellationToken::new();
        let d2 = down.clone();
        let task = tokio::spawn(async move { when_quiet(|| p.realtime_open() > 0, &d2, |_, _| {}, || async { 1 }).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        down.cancel();
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap(), None);
    }
}
