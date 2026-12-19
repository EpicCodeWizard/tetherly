//! General info about the phone, one source per transport (the owner's chart): on the cable
//! lockdown through Apple Mobile Device Service (exact battery, name, model, iOS version, clock,
//! storage), on Bluetooth the phone's own GATT services (battery, device information, current
//! time), on Wi-Fi the Tetherly app's "status" service on the data link. The app is never used on
//! the cable or Bluetooth. The guided phone test is in `tetherly_tests::status`.

pub mod api;
pub mod ble;
pub mod link;
pub mod lockdown;
pub mod status;
#[cfg(windows)]
pub mod setup;

pub mod log {
    //! Appends to `%LOCALAPPDATA%\StatusMirror\log.txt`, only when the message changes. Every
    //! logged line also goes to stderr or to the sink (`logging::file::ChangeLog`).

    pub use logging::file::{ChangeLog as Logger, Sink};

    /// Also writes the log file; `Logger::default()` only prints on stderr.
    pub fn app_data() -> Logger {
        Logger::in_local_app_data("StatusMirror\\log.txt")
    }
}

/// The shared async usbmux client with Status Mirror's settings, for lockdown only.
pub mod usbmux {
    pub use usb::usbmux::aio::*;
    use usb::usbmux::{Ident, KeyOrder};
    use usb::plist::Layout;

    /// The usbmux service in use, "127.0.0.1:port".
    pub fn muxd() -> String {
        usb::usbmux::endpoint().to_string()
    }
    pub const PROG: &str = "statusmirror";
    /// Lockdown's usbmux messages put ClientVersionString and ProgName after the caller's keys.
    pub const LOCKDOWN: Ident = ident(PROG, KeyOrder::IdentityLast, Layout::Compact);
}

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

use bluetooth::native::NativeStatus;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};

use lockdown::{DeviceInfo, Reading};
use status::{PhoneStatus, Via};

pub use log::Logger;

pub enum Event {
    /// `None`: the app is not connected (or Wi-Fi is not the active transport).
    App(Option<PhoneStatus>),
    /// `None`: the lockdown session ended or never started.
    Lockdown(Option<Reading>),
    /// Lockdown's general values, once per session; `None` when the session ended.
    Info(Option<DeviceInfo>),
    /// The phone's own GATT services; `None` while there is no LE link.
    Ble(Option<NativeStatus>),
    /// The data link's active transport.
    Transport(Option<Via>),
    /// A source task panicked (sent by its watcher).
    Panicked(&'static str),
}

pub struct Config {
    /// usbmux endpoint for lockdown (csmuxd unless `--usbmux` is given).
    pub lockdown_mux: String,
}

/// The app's line rides the data link; only lockdown uses usbmux.
pub fn resolve_config(usbmux: Option<&str>) -> Result<Config, String> {
    let lockdown_mux = match usbmux {
        Some(a) => usbmux::check_addr(a).map_err(|e| format!("--usbmux: {e}"))?,
        None => usbmux::muxd(),
    };
    Ok(Config { lockdown_mux })
}

/// A reading is only used while it is at most this old.
pub const FRESH: Duration = Duration::from_secs(10);

/// Where a field came from (`sources` in the snapshot).
pub const FROM_LOCKDOWN: &str = "lockdown";
pub const FROM_BLUETOOTH: &str = "bluetooth";
pub const FROM_APP: &str = "app";

#[derive(Default)]
pub struct State {
    pub status: Option<PhoneStatus>,
    pub lockdown: Option<Reading>,
    pub info: Option<DeviceInfo>,
    pub ble: Option<NativeStatus>,
    /// The data link's active transport.
    pub transport: Option<Via>,
    amds: Option<(Option<i32>, Instant)>,
    /// At least one app attempt / lockdown attempt has ended without data.
    pub app_failed: bool,
    pub lockdown_failed: bool,
}

impl State {
    pub fn apply(&mut self, e: Event, now: Instant) {
        match e {
            Event::App(s) => {
                self.app_failed |= s.is_none();
                self.status = s;
            }
            Event::Lockdown(r) => {
                self.lockdown_failed |= r.is_none();
                self.lockdown = r;
                self.amds = Some((r.map(|r| r.percent), now));
            }
            Event::Info(i) => self.info = i,
            Event::Ble(b) => self.ble = b,
            Event::Transport(t) => self.transport = t,
            Event::Panicked(_) => {}
        }
    }

    /// The lockdown reading, if it is at most 10 s old.
    pub fn exact_percent(&self, now: Instant) -> Option<(i32, &'static str)> {
        self.amds
            .and_then(|(p, at)| Some((p?, at)))
            .filter(|(_, at)| now - *at < FRESH)
            .map(|(p, _)| (p, FROM_LOCKDOWN))
    }

    /// The column in use. A live lockdown session means the phone is on the cable, whatever the
    /// link says (the link needs the app; lockdown does not). Otherwise the link's active
    /// transport decides; with no link, an LE link to the phone means Bluetooth.
    pub fn mode(&self, now: Instant) -> Option<Via> {
        if self.exact_percent(now).is_some() || self.info.is_some() {
            return Some(Via::Usb);
        }
        match self.transport {
            Some(v) => Some(v),
            None if self.ble.is_some() => Some(Via::Bluetooth),
            None => None,
        }
    }

    pub fn snapshot(&self, now: Instant, wall: SystemTime) -> Snapshot {
        let mode = self.mode(now);
        let mut snap = Snapshot {
            via: mode.map(Via::name),
            lockdown: self.lockdown,
            gap_name: self.ble.as_ref().and_then(|b| b.device_name.clone()),
            ..Snapshot::default()
        };
        match mode {
            Some(Via::Usb) => self.from_lockdown(&mut snap, now, wall),
            Some(Via::Bluetooth) => self.from_ble(&mut snap, wall),
            Some(Via::Wifi) => self.from_app(&mut snap, wall),
            None => {}
        }
        snap
    }

    fn from_lockdown(&self, snap: &mut Snapshot, now: Instant, wall: SystemTime) {
        let exact = self.exact_percent(now);
        snap.connected = exact.is_some() || self.info.is_some();
        let mut f = Fields::new(snap, FROM_LOCKDOWN);
        if let Some((p, _)) = exact {
            f.set(|s| &mut s.percent, "percent", Some(p));
            f.snap.percent_source = Some(FROM_LOCKDOWN);
            let l = self.lockdown;
            f.set(|s| &mut s.plugged_in, "pluggedIn", l.map(|l| l.external_connected));
            f.set(|s| &mut s.charging, "charging", l.map(|l| l.charging));
            f.set(|s| &mut s.full, "full", l.map(|l| l.fully_charged));
        }
        let Some(i) = &self.info else { return };
        f.set(|s| &mut s.name, "name", i.name.clone());
        f.set(|s| &mut s.model, "model", i.product_type.clone());
        f.set(|s| &mut s.model_number, "modelNumber", i.model_number.clone());
        f.set(|s| &mut s.ios_version, "iosVersion", i.ios_version.clone());
        f.set(|s| &mut s.build, "build", i.build.clone());
        f.set(|s| &mut s.time_zone, "timeZone", i.time_zone.clone());
        f.set(|s| &mut s.storage_total, "storageTotal", i.storage_total);
        f.set(|s| &mut s.storage_free, "storageFree", i.storage_free);
        let time = i.time_at(wall);
        let pattern = i.time_pattern();
        f.set(|s| &mut s.time, "time", time);
        f.set(|s| &mut s.tz_offset, "tzOffset", i.tz_offset);
        f.set(|s| &mut s.time_pattern, "timePattern", pattern.map(str::to_owned));
        if let (Some(t), Some(o)) = (time, i.tz_offset) {
            let c = status::clock_text(t + o as f64, pattern.unwrap_or("h:mm"));
            f.set(|s| &mut s.clock, "clock", Some(c));
        }
        f.snap.info = Some(i.clone());
    }

    fn from_ble(&self, snap: &mut Snapshot, wall: SystemTime) {
        let Some(b) = &self.ble else { return };
        snap.connected = true;
        let mut f = Fields::new(snap, FROM_BLUETOOTH);
        f.set(|s| &mut s.percent, "percent", b.battery_level.map(i32::from));
        if b.battery_level.is_some() {
            f.snap.percent_source = Some(FROM_BLUETOOTH);
        }
        f.set(|s| &mut s.plugged_in, "pluggedIn", b.power.and_then(|p| p.plugged_in));
        f.set(|s| &mut s.charging, "charging", b.power.and_then(|p| p.charging));
        f.set(|s| &mut s.name, "name", b.device_name.clone().or_else(|| b.device.clone()));
        f.set(|s| &mut s.model, "model", b.model_number.clone());
        f.set(|s| &mut s.manufacturer, "manufacturer", b.manufacturer.clone());
        f.set(|s| &mut s.ios_version, "iosVersion", b.software_revision.clone());
        if let Some((t, off)) = b.time_at(wall) {
            // without Local Time Information only the wall clock is known, not the instant
            if let Some(o) = off {
                f.set(|s| &mut s.time, "time", Some(t));
                f.set(|s| &mut s.tz_offset, "tzOffset", Some(o));
            }
            f.set(|s| &mut s.clock, "clock", Some(status::clock_text(t + off.unwrap_or(0) as f64, "h:mm")));
        }
        f.snap.ble = Some(b.clone());
    }

    fn from_app(&self, snap: &mut Snapshot, wall: SystemTime) {
        let Some(s) = &self.status else { return };
        snap.connected = true;
        let mut f = Fields::new(snap, FROM_APP);
        // the owner's chart: no battery percent on Wi-Fi, so the app's value is never used
        f.set(|x| &mut x.plugged_in, "pluggedIn", Some(s.plugged_in));
        f.set(|x| &mut x.charging, "charging", Some(s.charging));
        f.set(|x| &mut x.full, "full", Some(s.full));
        f.set(|x| &mut x.low_power, "lowPower", Some(s.low_power));
        f.set(|x| &mut x.thermal, "thermal", s.thermal.clone());
        f.set(|x| &mut x.time, "time", Some(s.time));
        f.set(|x| &mut x.tz_offset, "tzOffset", Some(s.tz_offset));
        f.set(|x| &mut x.time_pattern, "timePattern", Some(s.time_pattern.clone()));
        f.set(|x| &mut x.clock, "clock", Some(s.clock(wall)));
        f.snap.app = Some(s.raw.clone());
    }
}

/// Sets a snapshot field and records its source when it has a value.
struct Fields<'a> {
    snap: &'a mut Snapshot,
    from: &'static str,
}

impl<'a> Fields<'a> {
    fn new(snap: &'a mut Snapshot, from: &'static str) -> Self {
        Fields { snap, from }
    }

    fn set<T>(&mut self, field: impl for<'s> FnOnce(&'s mut Snapshot) -> &'s mut Option<T>, name: &'static str, v: Option<T>) {
        if v.is_some() {
            self.snap.sources.insert(name, self.from);
        }
        *field(self.snap) = v;
    }
}

/// One output line: every field from the one source of the transport in use (`via`), and
/// `sources` naming it per field (`lockdown`, `bluetooth` or `app`). `percent` is lockdown's
/// exact value on the cable, the phone's Battery Level on Bluetooth, the app's on Wi-Fi.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// The source in use has data.
    pub connected: bool,
    /// The column in use: `usb`, `wifi` or `bluetooth`.
    pub via: Option<&'static str>,
    pub percent: Option<i32>,
    pub percent_source: Option<&'static str>,
    pub plugged_in: Option<bool>,
    pub charging: Option<bool>,
    pub full: Option<bool>,
    pub low_power: Option<bool>,
    /// The phone's thermal state (app only, so Wi-Fi only).
    pub thermal: Option<String>,
    pub time: Option<f64>,
    pub tz_offset: Option<i32>,
    pub time_pattern: Option<String>,
    pub clock: Option<String>,
    pub lockdown: Option<Reading>,
    pub app: Option<Map<String, Value>>,
    pub name: Option<String>,
    /// The phone's GAP Device Name (0x2A00) read live from its own LE services while an LE link
    /// is up, whatever the transport in use: the name set in Settings > General > About > Name
    /// (iOS serves it to a bonded central, unlike `UIDevice.name`). Not in `sources`; the main
    /// window names the phone with it when the cable is not there.
    pub gap_name: Option<String>,
    /// `iPhone15,2`.
    pub model: Option<String>,
    pub model_number: Option<String>,
    pub manufacturer: Option<String>,
    pub ios_version: Option<String>,
    pub build: Option<String>,
    pub time_zone: Option<String>,
    /// Bytes.
    pub storage_total: Option<i64>,
    pub storage_free: Option<i64>,
    /// Everything lockdown gave (cable).
    pub info: Option<DeviceInfo>,
    /// Everything the phone's own GATT services gave (Bluetooth).
    pub ble: Option<NativeStatus>,
    /// Field name (as serialized) to its source.
    pub sources: BTreeMap<&'static str, &'static str>,
}

impl Snapshot {
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The running sources. Dropping it stops them.
pub struct Monitor {
    pub rx: mpsc::UnboundedReceiver<Event>,
    stop: watch::Sender<bool>,
    lockdown: Watched,
    others: Vec<Watched>,
}

/// A source task plus a watcher that reports its panic as `Event::Panicked`. Awaiting `done`
/// waits for the task itself.
struct Watched {
    task: tokio::task::AbortHandle,
    done: tokio::task::JoinHandle<()>,
}

fn spawn_watched(
    name: &'static str,
    tx: &mpsc::UnboundedSender<Event>,
    fut: impl Future<Output = ()> + Send + 'static,
) -> Watched {
    let h = tokio::spawn(fut);
    let task = h.abort_handle();
    let tx = tx.clone();
    let done = tokio::spawn(async move {
        if let Err(e) = h.await
            && e.is_panic()
        {
            let _ = tx.send(Event::Panicked(name));
        }
    });
    Watched { task, done }
}

impl Monitor {
    pub fn start(cfg: Config, log: Logger) -> Monitor {
        let (tx, rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let others = vec![
            spawn_watched("link", &tx, link::run(tx.clone(), log.clone())),
            spawn_watched("transport", &tx, link::follow(tx.clone())),
            spawn_watched("bluetooth", &tx, ble::run(tx.clone(), log.clone())),
        ];
        let lockdown = spawn_watched(
            "lockdown",
            &tx,
            lockdown::run(cfg.lockdown_mux, tx.clone(), log, stop_rx),
        );
        Monitor {
            rx,
            stop,
            lockdown,
            others,
        }
    }

    /// Ends the lockdown session politely (StopSession, 2 s cap) and stops everything else.
    pub async fn shutdown(self) {
        for t in &self.others {
            t.task.abort();
        }
        let _ = self.stop.send(true);
        let mut lockdown = self.lockdown;
        if tokio::time::timeout(Duration::from_secs(3), &mut lockdown.done)
            .await
            .is_err()
        {
            lockdown.task.abort();
            let _ = lockdown.done.await;
        }
        for t in self.others {
            let _ = t.done.await;
        }
    }
}

/// Emits a line whenever the snapshot changes (checked every 200 ms), and at least once a second.
/// Returns when `emit` returns false or `stop` resolves. `Err` names a source task that panicked.
pub async fn watch(
    cfg: Config,
    log: Logger,
    mut emit: impl FnMut(&Snapshot) -> bool,
    stop: impl Future<Output = ()>,
) -> Result<(), String> {
    let mut m = Monitor::start(cfg, log);
    let mut st = State::default();
    let mut last: Option<(Snapshot, Instant)> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(stop);
    let mut result = Ok(());
    loop {
        tokio::select! {
            _ = &mut stop => break,
            e = m.rx.recv() => match e {
                Some(Event::Panicked(name)) => {
                    result = Err(format!("the {name} task panicked"));
                    break;
                }
                Some(e) => st.apply(e, Instant::now()),
                None => break,
            },
            _ = tick.tick() => {}
        }
        let now = Instant::now();
        let snap = st.snapshot(now, SystemTime::now());
        let due = match &last {
            None => true,
            Some((prev, at)) => *prev != snap || now - *at >= Duration::from_secs(1),
        };
        if due {
            if !emit(&snap) {
                break;
            }
            last = Some((snap, now));
        }
    }
    m.shutdown().await;
    result
}

/// Runs the sources until the app status and the exact percentage are both known, or until each
/// is known to be unavailable, or until `limit`.
pub async fn once(cfg: Config, log: Logger, limit: Duration, stop: impl Future<Output = ()>) -> (Snapshot, State) {
    let mut m = Monitor::start(cfg, log);
    let mut st = State::default();
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline, stop);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = &mut stop => break,
            e = m.rx.recv() => match e {
                Some(e) => st.apply(e, Instant::now()),
                None => break,
            },
        }
        let now = Instant::now();
        let app_done = st.status.is_some() || st.app_failed;
        let battery_done = st.exact_percent(now).is_some() || st.lockdown_failed;
        if app_done && battery_done {
            break;
        }
    }
    let snap = st.snapshot(Instant::now(), SystemTime::now());
    m.shutdown().await;
    (snap, st)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(p: i32) -> Option<Reading> {
        Some(Reading {
            percent: p,
            charging: false,
            external_connected: false,
            fully_charged: false,
        })
    }

    #[test]
    fn exact_percent_follows_lockdown() {
        let t0 = Instant::now();
        let mut st = State::default();
        assert_eq!(st.exact_percent(t0), None);
        st.apply(Event::Lockdown(reading(80)), t0);
        assert_eq!(st.exact_percent(t0 + Duration::from_secs(2)), Some((80, "lockdown")));
        st.apply(Event::Lockdown(reading(82)), t0 + Duration::from_secs(3));
        assert_eq!(st.exact_percent(t0 + Duration::from_secs(3)), Some((82, "lockdown")));
        // the session ended: no number until the next reading
        st.apply(Event::Lockdown(None), t0 + Duration::from_secs(4));
        assert_eq!(st.exact_percent(t0 + Duration::from_secs(5)), None);
    }

    #[test]
    fn stale_readings_expire() {
        let t0 = Instant::now();
        let mut st = State::default();
        st.apply(Event::Lockdown(reading(50)), t0);
        assert_eq!(
            st.exact_percent(t0 + Duration::from_millis(9_999)),
            Some((50, "lockdown"))
        );
        assert_eq!(st.exact_percent(t0 + FRESH), None);
    }

    const LINE: &str = r#"{"charging":true,"exact":true,"full":false,"hour24":true,"lowPower":true,"percent":85,"pluggedIn":true,"time":1762790512,"timePattern":"HH:mm","tzOffset":0,"v":2}"#;

    fn app(via: Via) -> Event {
        Event::App(Some(PhoneStatus::parse(LINE, via).unwrap()))
    }

    fn info() -> DeviceInfo {
        DeviceInfo {
            name: Some("Sam's iPhone".into()),
            product_type: Some("iPhone15,2".into()),
            ios_version: Some("26.1".into()),
            time: Some(1_796_740_205.0),
            tz_offset: Some(3600),
            uses_24h: Some(true),
            storage_total: Some(128),
            received: Some(SystemTime::UNIX_EPOCH),
            ..Default::default()
        }
    }

    fn ble() -> NativeStatus {
        let t = SystemTime::UNIX_EPOCH;
        let mut b = NativeStatus::default();
        b.device = Some("iPhone".into());
        b.apply(0x2A19, &[47], t);
        b.apply(0x2A24, b"iPhone15,2", t);
        b.apply(0x2A29, b"Apple Inc.", t);
        b.apply(0x2A2B, &[0xEA, 0x07, 12, 8, 14, 30, 0, 2, 0, 0], t);
        b.apply(0x2A0F, &[4, 0], t);
        b.services = vec!["180F".into()];
        b
    }

    fn json(st: &State, t: Instant) -> Value {
        serde_json::from_str(&st.snapshot(t, SystemTime::UNIX_EPOCH).to_line()).unwrap()
    }

    #[test]
    fn wired_uses_lockdown_only() {
        let t0 = Instant::now();
        let mut st = State::default();
        st.apply(Event::Transport(Some(Via::Usb)), t0);
        st.apply(Event::Lockdown(reading(83)), t0);
        st.apply(Event::Info(Some(info())), t0);
        st.apply(Event::Ble(Some(ble())), t0);
        // even a stray app line is ignored on the cable
        st.apply(app(Via::Usb), t0);
        let s = st.snapshot(t0, SystemTime::UNIX_EPOCH);
        assert!(s.connected);
        assert_eq!(s.via, Some("usb"));
        assert_eq!((s.percent, s.percent_source), (Some(83), Some("lockdown")));
        assert_eq!((s.plugged_in, s.charging, s.full), (Some(false), Some(false), Some(false)));
        assert_eq!(s.name.as_deref(), Some("Sam's iPhone"));
        assert_eq!(s.model.as_deref(), Some("iPhone15,2"));
        assert_eq!(s.ios_version.as_deref(), Some("26.1"));
        assert_eq!((s.time, s.tz_offset), (Some(1_796_740_205.0), Some(3600)));
        // 14:30:05 UTC at +1 h, 24-hour
        assert_eq!(s.clock.as_deref(), Some("15:30"));
        // app-only fields are dropped on the cable
        assert_eq!((s.low_power, s.thermal.as_deref(), s.app.as_ref()), (None, None, None));
        assert!(s.ble.is_none() && s.manufacturer.is_none());
        assert!(s.sources.values().all(|v| *v == "lockdown"), "{:?}", s.sources);
        assert_eq!(s.sources.get("percent"), Some(&"lockdown"));
        assert_eq!(s.sources.get("lowPower"), None);
    }

    #[test]
    fn a_live_lockdown_session_means_wired_whatever_the_link_says() {
        let t0 = Instant::now();
        let mut st = State::default();
        st.apply(Event::Transport(Some(Via::Wifi)), t0);
        st.apply(app(Via::Wifi), t0);
        st.apply(Event::Info(Some(info())), t0);
        assert_eq!(st.mode(t0), Some(Via::Usb));
        assert_eq!(json(&st, t0)["sources"]["name"], "lockdown");
        // the session ends: back to the link's transport
        st.apply(Event::Info(None), t0);
        assert_eq!(st.mode(t0), Some(Via::Wifi));
    }

    #[test]
    fn bluetooth_uses_the_phones_own_services_only() {
        let t0 = Instant::now();
        let mut st = State::default();
        st.apply(Event::Transport(Some(Via::Bluetooth)), t0);
        st.apply(Event::Ble(Some(ble())), t0);
        st.apply(app(Via::Bluetooth), t0);
        let s = st.snapshot(t0, SystemTime::UNIX_EPOCH);
        assert!(s.connected);
        assert_eq!(s.via, Some("bluetooth"));
        assert_eq!((s.percent, s.percent_source), (Some(47), Some("bluetooth")));
        assert_eq!(s.model.as_deref(), Some("iPhone15,2"));
        assert_eq!(s.manufacturer.as_deref(), Some("Apple Inc."));
        assert_eq!(s.name.as_deref(), Some("iPhone"));
        // CTS 14:30:00 local at +1 h is 13:30 UTC
        assert_eq!(s.tz_offset, Some(3600));
        assert_eq!(s.time, Some(1_796_740_200.0 - 3600.0));
        assert_eq!(s.clock.as_deref(), Some("2:30"));
        assert_eq!((s.low_power, s.app.as_ref(), s.plugged_in), (None, None, None));
        assert!(s.sources.values().all(|v| *v == "bluetooth"), "{:?}", s.sources);
        // no LE link: nothing, the app is still not used
        st.apply(Event::Ble(None), t0);
        let s = st.snapshot(t0, SystemTime::UNIX_EPOCH);
        assert!(!s.connected && s.percent.is_none() && s.app.is_none());
    }

    #[test]
    fn the_gap_name_rides_every_transport_while_le_is_up() {
        let t0 = Instant::now();
        let mut st = State::default();
        let mut b = ble();
        b.apply(0x2A00, b"iPhone-sim\0", SystemTime::UNIX_EPOCH);
        st.apply(Event::Ble(Some(b)), t0);
        for via in [Via::Bluetooth, Via::Wifi, Via::Usb] {
            st.apply(Event::Transport(Some(via)), t0);
            let j = json(&st, t0);
            assert_eq!(j["gapName"], "iPhone-sim", "{via:?}");
            assert!(j["sources"].get("gapName").is_none());
        }
        st.apply(Event::Info(Some(info())), t0);
        let s = st.snapshot(t0, SystemTime::UNIX_EPOCH);
        assert_eq!((s.name.as_deref(), s.gap_name.as_deref()), (Some("Sam's iPhone"), Some("iPhone-sim")));
        // no LE link: no GAP name
        st.apply(Event::Ble(None), t0);
        assert_eq!(json(&st, t0)["gapName"], Value::Null);
        // Windows refused the read: Windows' record name is never the GAP name
        st.apply(Event::Ble(Some(ble())), t0);
        assert_eq!(json(&st, t0)["gapName"], Value::Null);
    }

    #[test]
    fn ble_without_any_link_is_bluetooth() {
        let t0 = Instant::now();
        let mut st = State::default();
        assert_eq!(st.mode(t0), None);
        assert!(!st.snapshot(t0, SystemTime::UNIX_EPOCH).connected);
        st.apply(Event::Ble(Some(ble())), t0);
        assert_eq!(st.mode(t0), Some(Via::Bluetooth));
        assert_eq!(json(&st, t0)["percentSource"], "bluetooth");
    }

    #[test]
    fn wifi_uses_the_app_only() {
        let t0 = Instant::now();
        let mut st = State::default();
        st.apply(Event::Transport(Some(Via::Wifi)), t0);
        st.apply(Event::Ble(Some(ble())), t0);
        st.apply(app(Via::Wifi), t0);
        let s = st.snapshot(t0, SystemTime::now());
        assert!(s.connected);
        assert_eq!((s.percent, s.percent_source), (None, None));
        assert_eq!((s.plugged_in, s.low_power), (Some(true), Some(true)));
        assert_eq!(s.app.as_ref().unwrap()["percent"], 85);
        assert!(s.ble.is_none() && s.model.is_none());
        let j: Value = serde_json::from_str(&s.to_line()).unwrap();
        assert_eq!(j["via"], "wifi");
        assert_eq!(j["timePattern"], "HH:mm");
        assert_eq!(j["thermal"], Value::Null);
        assert_eq!(j["sources"]["lowPower"], "app");
        assert!(j["sources"].get("thermal").is_none());
        assert!(j["sources"].get("percent").is_none());
        let with_thermal = LINE.replace(r#""time":"#, r#""thermal":"fair","time":"#);
        st.apply(Event::App(Some(PhoneStatus::parse(&with_thermal, Via::Wifi).unwrap())), t0);
        let j = json(&st, t0);
        assert_eq!((j["thermal"].as_str(), j["sources"]["thermal"].as_str()), (Some("fair"), Some("app")));
        st.apply(Event::App(None), t0);
        let s = st.snapshot(t0, SystemTime::now());
        assert!(!s.connected && s.clock.is_none() && s.app.is_none() && s.sources.is_empty());
        assert!(st.app_failed);
    }

    #[test]
    fn a_panicking_source_is_reported() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let w = spawn_watched("test", &tx, async { panic!("boom") });
            let _ = w.done.await;
            assert!(matches!(rx.recv().await, Some(Event::Panicked("test"))));
        });
    }
}
