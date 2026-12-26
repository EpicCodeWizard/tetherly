//! Connectivity watcher (Windows side): the OS event sources, the checks behind the three facts,
//! the automatic profile check, and the commands and events the app uses. The logic and the decision
//! table are in `linkprobe::watch`.
//!
//! Event sources: usbmux `Listen` (attach and detach), the Bluetooth radio's `StateChanged`, the
//! paired iPhone's `ConnectionStatusChanged` and the Tetherly advertisement, and IP Helper
//! interface and address change notifications. Checks run at startup and once per event. The
//! `Listen` session stays open: when csmuxd restarts it is reopened on its own (0.5 s,
//! 1 s, 2 s, then every 5 s until usbmux takes it), and the iPhone the new session reports is an
//! event, since it may have been attached while nobody listened.
//!
//! "Cable" is the phone on the cable with Tetherly answering. While Tetherly answers, the PC holds
//! one connection to it; the phone closing it (app closed or suspended, cable out) is the event.
//! The phone cannot start a connection over USB, so the app opening has no event: only while the
//! phone is on the cable and Tetherly does not answer, the PC tries every 100 ms (local usbmux,
//! no network) and stops as soon as it answers.
//!
//! Events: `connectivity://state` (`linkprobe::watch::WatchState`) after every step, and
//! `connectivity://modal` (`linkprobe::watch::ModalEvent`) when a soft prompt opens or closes.

use crate::ui::App;
use crate::linkprofiles::{job_running, probe_opts, CreateResult, RunGuard};
use linkprobe::methods::MethodId;
use linkprobe::profiles::ProfileStore;
use linkprobe::watch::{self, AutoCheck, Env, SoftKind, Trigger, WatchEvent, WatchState, Watcher};
use linkprobe::{BoxFut, Outcome, TransportChoice};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// No batching delay: every event starts its own check at once (only events that arrive together
/// share one).
const DEBOUNCE: Duration = Duration::ZERO;
const PHONE_NAME_HINT: &str = "iphone";

static WATCHER: OnceLock<Arc<Watcher>> = OnceLock::new();
static TRIGGERS: OnceLock<UnboundedSender<Trigger>> = OnceLock::new();
/// The OS subscriptions; dropping them unsubscribes, so they live for the process.
static SUBSCRIPTIONS: Mutex<Vec<Box<dyn Send>>> = Mutex::new(Vec::new());

/// Queues an evaluation (debounced). Safe to call before `start`: it is ignored then.
pub fn trigger(t: Trigger) {
    crate::datalinkcmds::hint(&t);
    if let Some(tx) = TRIGGERS.get() {
        let _ = tx.send(t);
    }
}

struct WinEnv {
    /// The last Bluetooth answer, reused while a profile job holds the link.
    last_ble: AtomicBool,
    /// The last cable answer, reused while a profile job holds the link (a test connection
    /// would replace the job's session on the phone).
    last_wired: AtomicBool,
}

static USB_LISTENING: AtomicBool = AtomicBool::new(false);
/// The usbmux in use moved (Apple's service and csmuxd, [`usb::usbmux::port`]): the `Listen`
/// session reopens on the new one at once.
static USBMUX_MOVED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The usbmux port changed (a driver switch): the watcher's `Listen` follows it now, and the
/// cable is checked again.
pub fn usbmux_moved() {
    USBMUX_MOVED.notify_one();
    drop_hold();
    trigger(Trigger::Usb);
}

/// How often the PC tries the phone app while the phone is on the cable and Tetherly is closed.
const CABLE_POLL: Duration = Duration::from_millis(100);
/// The held connection to Tetherly on the cable: (id, stop). Its end is the "app closed" event.
static CABLE_HOLD: Mutex<Option<(u64, CancellationToken)>> = Mutex::new(None);
static CABLE_HOLD_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CABLE_POLLING: AtomicBool = AtomicBool::new(false);
/// The phone's own network as it reported it on the held connection: 0 unknown, 1 up, 2 down
/// (no Wi-Fi and no cellular). The phone sends it on every change; the PC has no event of its own.
static PHONE_NET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// The phone's network as last reported on any held connection (0 never): a held connection
/// that comes back (after every probe, which takes the port over) repeats the same line, and only
/// a different value is a change.
static PHONE_NET_LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// The watcher is connecting to the phone's coordination port now (see [`coord_free`]).
static COORD_CONNECTING: AtomicBool = AtomicBool::new(false);

/// Nothing of the watcher's is connecting to the phone's coordination port. The phone keeps one
/// coordination session (a new connection replaces the old), so the probe waits for this after
/// taking the job lock, and the watcher, which sets the flag before it looks at the lock, drops a
/// connection it made after a job started.
pub fn coord_free() -> bool {
    !COORD_CONNECTING.load(Ordering::SeqCst)
}

/// Connects to the phone's coordination port unless a profile job holds it, never racing a job
/// that starts meanwhile (see [`coord_free`]).
async fn coord_connect(c: &usb::usbmux::aio::UsbmuxClient, device: i64) -> Option<tokio::net::TcpStream> {
    coord_try(c, device).await.ok()
}

/// usbmux's answer when the phone is there and nothing listens on the port.
const USBMUX_REFUSED: i64 = 3;

/// [`coord_connect`] that says why not: `Err(true)` when the phone itself refused (it is on the
/// cable and Tetherly is closed), `Err(false)` for anything else (a job, no such device, usbmux).
async fn coord_try(c: &usb::usbmux::aio::UsbmuxClient, device: i64) -> Result<tokio::net::TcpStream, bool> {
    COORD_CONNECTING.store(true, Ordering::SeqCst);
    let r = if job_running() { None } else { c.connect(device, linkprobe::methods::consts::COORD_PORT).await.ok() };
    let s = match r {
        Some((0, Some(s))) if !job_running() => Ok(s),
        Some((USBMUX_REFUSED, _)) => Err(true),
        _ => Err(false),
    };
    COORD_CONNECTING.store(false, Ordering::SeqCst);
    s
}

/// The longest the wireless check waits for the data link's search (nothing up yet, launch or
/// total loss) to end. With anything up the data link answers at once.
const LINK_SETTLE: Duration = Duration::from_secs(15);

/// The last cable check saw the phone on USB (with or without Tetherly answering).
static USB_PRESENT: AtomicBool = AtomicBool::new(false);

/// The data link has a transport of `kind` up: it is the source of truth for what reaches the
/// phone, so a fact it has up is up here too (the watcher's own checks can lag or miss it).
fn link_has(kind: datalink::Kind) -> bool {
    datalink::Link::get().is_some_and(|l| l.status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == kind)))
}

/// The phone may be reached over `kind` now: never before setup completes, the cable alone in
/// wired mode (the data link's hold, which pairflow sets). The watcher connects to nothing else.
fn may_reach(kind: datalink::Kind) -> bool {
    datalink::Link::get().is_some_and(|l| l.allowed(kind))
}

/// What the data link says of Bluetooth now, for the watcher's Bluetooth fact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BtLook {
    /// The data link's Bluetooth transport is up.
    up: bool,
    /// An LE pairing is in flight (it waits on the user: no "connect Bluetooth" meanwhile).
    pairing: bool,
    /// A run of the Bluetooth workflow or a Bluetooth bring-up is going now.
    in_flight: bool,
}

fn bt_look() -> BtLook {
    let pairing = bluetooth::bond::pairing_now();
    let Some(l) = datalink::Link::get() else { return BtLook { pairing, ..BtLook::default() } };
    let s = l.status();
    let bt = |t: &datalink::TransportId| t.kind == datalink::Kind::Bluetooth;
    BtLook {
        up: s.transports.iter().any(|t| t.transport.as_ref().is_some_and(bt)),
        pairing: pairing || s.bluetooth_pairing.is_some(),
        in_flight: s.connecting.iter().any(bt) || s.workflows.iter().any(|w| w.workflow == datalink::Workflow::Bluetooth && w.running),
    }
}

/// The Bluetooth fact as far as the data link settles it: Some(true) up or pairing; `last` (the
/// answer before) while a run or bring-up is in flight, which is no change of state; None: ask
/// the OS whether the phone answers. A run in flight is not "up": that would flip the fact, the
/// decision and the "connect Bluetooth" prompt on and off with every run, twice a second.
fn bt_settled(look: BtLook, last: bool) -> Option<bool> {
    if look.up || look.pairing {
        return Some(true);
    }
    if look.in_flight {
        return Some(last);
    }
    None
}

fn holding() -> bool {
    CABLE_HOLD.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

fn drop_hold() {
    if let Some((_, ct)) = CABLE_HOLD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        ct.cancel();
    }
}

/// Keeps the connection open and reads until the phone closes it, then re-checks the cable.
fn hold(stream: tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt;
    let id = CABLE_HOLD_ID.fetch_add(1, Ordering::SeqCst) + 1;
    let ct = CancellationToken::new();
    if let Some((_, old)) = CABLE_HOLD.lock().unwrap_or_else(|e| e.into_inner()).replace((id, ct.clone())) {
        old.cancel();
    }
    crate::rt::spawn(async move {
        let mut s = stream;
        let mut buf = [0u8; 512];
        let mut line = Vec::new();
        loop {
            tokio::select! {
                r = s.read(&mut buf) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if b != b'\n' {
                                if line.len() < 4096 {
                                    line.push(b);
                                }
                                continue;
                            }
                            // {"t":"phone_net","up":bool}: the phone's network changed
                            let v = serde_json::from_slice::<serde_json::Value>(&line).unwrap_or_default();
                            if v["t"] == "phone_net" {
                                let up = v["up"].as_bool().unwrap_or(true);
                                let now = if up { 1 } else { 2 };
                                PHONE_NET.store(now, Ordering::SeqCst);
                                // the same line again on a held connection that came back is
                                // no change (else the Wi-Fi workflow re-runs after every probe)
                                if PHONE_NET_LAST.swap(now, Ordering::SeqCst) != now {
                                    trigger(Trigger::Network);
                                }
                            }
                            line.clear();
                        }
                    }
                },
                _ = ct.cancelled() => return,
            }
        }
        PHONE_NET.store(0, Ordering::SeqCst);
        // a profile job (the quick check included) took the phone's port over: not an app
        // change, and the job's end re-checks everything
        if job_running() {
            let mut g = CABLE_HOLD.lock().unwrap_or_else(|e| e.into_inner());
            if g.as_ref().is_some_and(|(i, _)| *i == id) {
                *g = None;
            }
            return;
        }
        {
            let mut g = CABLE_HOLD.lock().unwrap_or_else(|e| e.into_inner());
            if g.as_ref().is_some_and(|(i, _)| *i == id) {
                *g = None;
            }
        }
        trigger(Trigger::PhoneApp);
    });
}

/// Asks of the phone that refused per listing of the devices.
const RELIST_AFTER: u8 = 9;

/// Tries Tetherly on the cable every [`CABLE_POLL`] until it answers (then holds the connection
/// and re-checks) or the phone leaves the cable. Paused while a profile job holds the phone.
fn start_cable_poll() {
    if CABLE_POLLING.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::rt::spawn(async move {
        let c = usbmux_client();
        // the phone that refused last time: asked again without listing the devices first
        // (half the usbmux requests of a poll); anything but a refusal looks it up again, and
        // so does every ninth poll, in case a usbmux answers "refused" for a phone that left
        let mut device: Option<(i64, u8)> = None;
        loop {
            tokio::time::sleep(CABLE_POLL).await;
            if holding() {
                break;
            }
            if job_running() {
                continue;
            }
            if !may_reach(datalink::Kind::Wired) {
                break;
            }
            let (id, asked) = match device {
                Some((id, asked)) if asked < RELIST_AFTER => (id, asked),
                _ => {
                    let devs = c.list_devices().await.unwrap_or_default();
                    let Some(d) = devs.iter().find(|d| d.is_usb()) else { break };
                    (d.device_id, 0)
                }
            };
            match coord_try(&c, id).await {
                Ok(s) => {
                    hold(s);
                    trigger(Trigger::PhoneApp);
                    break;
                }
                Err(refused) => device = refused.then_some((id, asked + 1)),
            }
        }
        CABLE_POLLING.store(false, Ordering::SeqCst);
    });
}

/// Reads the phone's name over the cable once per usbmux device id (a replug gets a new one):
/// lockdownd's unpaired `DeviceName` and `UniqueDeviceID`, no pair record, no session.
fn name_from_cable(device_id: i64) {
    static NAMED: Mutex<Option<i64>> = Mutex::new(None);
    {
        let mut g = NAMED.lock().unwrap_or_else(|e| e.into_inner());
        if *g == Some(device_id) {
            return;
        }
        *g = Some(device_id);
    }
    crate::rt::spawn(async move {
        match linkprobe::probe::phone_name(&usbmux_client(), device_id).await {
            Some((udid, name)) => {
                crate::wired::note("cable_name", "read from lockdown before setup is complete");
                crate::uiwin::learn_cable_name(None, udid.as_deref(), &name);
            }
            // tried again on the next plug-in, or the next check after a failed read
            None => *NAMED.lock().unwrap_or_else(|e| e.into_inner()) = None,
        }
    });
}

fn usbmux_client() -> usb::usbmux::aio::UsbmuxClient {
    use usb::plist::Layout;
    use usb::usbmux::aio::{ident, UsbmuxClient};
    use usb::usbmux::KeyOrder;
    UsbmuxClient::new(None, ident("Tetherly", KeyOrder::TypeFirst, Layout::Compact), Duration::from_secs(5))
}

/// Opens the usbmux `Listen` session and keeps it open for the process (one task; a no-op while
/// it runs): every attach or detach is an event. When the session ends or usbmux refuses it
/// (csmuxd stopped or restarting) it is reopened after [`LISTEN_BACKOFF`]
/// until usbmux takes it. Every cable check makes its own usbmux connections, so none of them
/// outlives a restart.
fn ensure_usb_listen() {
    if USB_LISTENING.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::rt::spawn(async move {
        use usb::usbmux::aio::{UsbmuxClient, UsbmuxEvent};
        let mut fails = 0usize;
        let mut reopen = false;
        loop {
            // made each time: the driver mode (Apple's service or csmuxd) may have changed
            let c = usbmux_client();
            let Ok(mut s) = c.listen().await else {
                tokio::select! {
                    _ = tokio::time::sleep(LISTEN_BACKOFF[fails.min(LISTEN_BACKOFF.len() - 1)]) => fails += 1,
                    _ = USBMUX_MOVED.notified() => fails = 0,
                }
                continue;
            };
            fails = 0;
            // the session first reports the phones already attached: at launch the first
            // evaluation covers them; after a reopen they are news (their attach was missed)
            let mut seen_any = false;
            loop {
                let e = tokio::select! {
                    e = UsbmuxClient::next_event(&mut s) => e,
                    // the other usbmux serves now: this session watches the wrong one
                    _ = USBMUX_MOVED.notified() => break,
                };
                let Ok(Some(e)) = e else { break };
                let news = match &e {
                    UsbmuxEvent::Attached(d) => d.is_usb() && (seen_any || reopen),
                    UsbmuxEvent::Detached(_) => true,
                };
                seen_any = true;
                if news {
                    trigger(Trigger::Usb);
                }
            }
            // usbmux stopped or restarted: the phone may be gone, or back soon. A held
            // connection went through the old service, so it is not trusted any more.
            drop_hold();
            trigger(Trigger::Usb);
            reopen = true;
        }
    });
}

/// The cable check's reason in `connectivity.log`, only when it changes.
fn log_cable_reason(why: &str) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *g != why {
        *g = why.to_string();
        drop(g);
        crate::wired::note("cable_check", why);
    }
}

/// The waits before reopening `Listen` after it ended or was refused; the last repeats.
const LISTEN_BACKOFF: [Duration; 4] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5)];

impl Env for WinEnv {
    /// The phone is on the cable and Tetherly answers on it: a local usbmux connection to the
    /// app's port, which the phone refuses at once while the app is not open.
    fn wired(&self) -> BoxFut<bool> {
        ensure_usb_listen();
        if job_running() {
            let v = self.last_wired.load(Ordering::SeqCst);
            return Box::pin(async move { v });
        }
        Box::pin(async move {
            let c = usbmux_client();
            let listed = c.list_devices().await;
            let no_mux = listed.is_err();
            let devs = listed.unwrap_or_default();
            USB_PRESENT.store(devs.iter().any(|d| d.is_usb()), Ordering::SeqCst);
            // before setup completes (and not in wired mode) the cable is not used: no
            // connection to the phone over it
            if !may_reach(datalink::Kind::Wired) {
                drop_hold();
                // the one exception: lockdownd's unpaired DeviceName names the phone in the
                // status bar (once per plug-in, off this check)
                if let Some(d) = devs.iter().find(|d| d.is_usb()) {
                    name_from_cable(d.device_id);
                }
                log_cable_reason("the cable is not used until setup is complete");
                if let Some(e) = ENV.get() {
                    e.last_wired.store(false, Ordering::SeqCst);
                }
                return false;
            }
            let v = match devs.iter().find(|d| d.is_usb()) {
                None => {
                    drop_hold();
                    false
                }
                // the held connection is still open: Tetherly answers
                Some(_) if holding() => true,
                Some(d) => match coord_connect(&c, d.device_id).await {
                    Some(s) => {
                        hold(s);
                        true
                    }
                    // a job took the port meanwhile: its answer stands
                    None if job_running() => ENV.get().is_some_and(|e| e.last_wired.load(Ordering::SeqCst)),
                    None => {
                        start_cable_poll();
                        false
                    }
                },
            };
            let linked = link_has(datalink::Kind::Wired);
            let why = if v {
                "Tetherly answers on the cable"
            } else if linked {
                "the data link's cable transport is up"
            } else if no_mux {
                if usb::usbmux::serving() == usb::usbmux::Mode::Apple {
                    "Apple's usbmux is not running (127.0.0.1:27015)"
                } else {
                    "csmuxd is not serving usbmux (127.0.0.1:27016)"
                }
            } else if !USB_PRESENT.load(Ordering::SeqCst) {
                "usbmux lists no iPhone on USB"
            } else {
                "the iPhone is on USB but Tetherly does not answer on it (not open on the iPhone)"
            };
            let mux = usb::csmuxd::attach_error();
            let why_full;
            let why = if !v && !linked && !mux.is_empty() {
                why_full = format!("{why} (csmuxd: {mux})");
                why_full.as_str()
            } else {
                why
            };
            log_cable_reason(why);
            let v = v || linked;
            if let Some(e) = ENV.get() {
                e.last_wired.store(v, Ordering::SeqCst);
            }
            v
        })
    }

    fn bluetooth(&self) -> BoxFut<bool> {
        if job_running() {
            let v = self.last_ble.load(Ordering::SeqCst);
            return Box::pin(async move { v });
        }
        let last = self.last_ble.load(Ordering::SeqCst);
        let settled = bt_settled(bt_look(), last);
        Box::pin(async move {
            let v = match settled {
                Some(v) => v,
                None => crate::rt::spawn_blocking(|| bluetooth::coord::reachable_now(PHONE_NAME_HINT)).await.unwrap_or(false),
            };
            if let Some(e) = ENV.get() {
                e.last_ble.store(v, Ordering::SeqCst);
            }
            v
        })
    }

    fn wifi(&self) -> BoxFut<bool> {
        // the data link decides: its Wi-Fi up is the answer. With another link up its Wi-Fi
        // workflow is the one looking (its result is a data link event that checks again), so no
        // ping and no wait here. Only while nothing is up is its search waited for (bounded, so
        // the hard prompt does not flash meanwhile), then the saved profile link pinged.
        // no saved link pinged before setup completes
        if !may_reach(datalink::Kind::Wifi) {
            return Box::pin(async { false });
        }
        let Some(l) = datalink::Link::get() else { return saved_link_answers() };
        let has_wifi = |s: &datalink::Status| s.transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == datalink::Kind::Wifi));
        let s = l.status();
        if has_wifi(&s) {
            return Box::pin(async { true });
        }
        if !s.transports.is_empty() {
            return Box::pin(async { false });
        }
        Box::pin(async move {
            if l.status().reach == datalink::Reach::Searching {
                let mut ev = l.events();
                let searched = async {
                    while l.status().reach == datalink::Reach::Searching {
                        if matches!(ev.recv().await, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                            break;
                        }
                    }
                };
                let _ = tokio::time::timeout(LINK_SETTLE, searched).await;
            }
            let s = l.status();
            if has_wifi(&s) {
                return true;
            }
            if !s.transports.is_empty() {
                return false;
            }
            saved_link_answers().await
        })
    }

    fn network_label(&self) -> String {
        linkprobe::current_network().label
    }

    fn auto_check(&self, via: TransportChoice, cancel: CancellationToken) -> BoxFut<AutoCheck> {
        Box::pin(async move {
            if !may_reach(datalink::Kind::Wifi) {
                return AutoCheck::Skipped { reason: i18n::t("probe.backend.setupIncomplete").into() };
            }
            // the data link's Wi-Fi workflow probes and picks a profile on every change itself
            if datalink::Link::get().is_some_and(|l| !l.status().transports.is_empty()) {
                return AutoCheck::Skipped { reason: i18n::t("probe.backend.dataLinkChecksWifi").into() };
            }
            let Ok((_guard, job)) = RunGuard::begin_quiet() else {
                return AutoCheck::Skipped { reason: i18n::t("probe.backend.jobRunning").into() };
            };
            // a newer event or profile_cancel stops the listing
            let stop = job.clone();
            let c2 = cancel.clone();
            crate::rt::spawn(async move {
                c2.cancelled().await;
                stop.cancel();
            });
            let mut opts = probe_opts();
            opts.choice = via;
            let rep = linkprobe::list_methods(opts, Arc::new(|_| {}), job).await;
            match rep.outcome {
                Outcome::MethodsListed => {}
                Outcome::NetworkUnavailable => return AutoCheck::NoneWork { message: rep.message },
                _ => return AutoCheck::Skipped { reason: rep.message },
            }
            let worked: HashSet<MethodId> = rep.methods.iter().filter(|m| m.worked).map(|m| MethodId::new(m.set, &m.method)).collect();
            let store = ProfileStore::system();
            let profiles = store.profiles();
            let active = store.active_id();
            let current = store.current_network();
            for p in watch::rank_profiles(&profiles, &worked, active.as_deref(), &current) {
                if cancel.is_cancelled() {
                    return AutoCheck::Skipped { reason: "cancelled".into() };
                }
                let Some(link) = &p.link else { continue };
                // the listing reached this method just now, so it works here. A link the PC dials
                // takes the phone address the listing used: the saved one goes stale (IPv6
                // privacy addresses rotate), and a ping right now would meet the probe engines
                // the phone still runs for a few seconds, not the saved-link responder.
                let fresh = rep.methods.iter().find(|m| MethodId::new(m.set, &m.method) == link.method).and_then(|m| m.peer_addr.clone());
                if let Some(addr) = fresh.filter(|a| link.client == "pc" && link.peer_addr.as_ref() != Some(a)) {
                    let mut l = link.clone();
                    l.peer_addr = Some(addr);
                    let _ = store.set_link(&p.id, Some(l), None);
                }
                let _ = store.set_active(&p.id);
                let _ = store.mark_used(&p.id);
                return AutoCheck::Activated { profile_id: p.id.clone(), name: p.name.clone(), method: link.method.to_string() };
            }
            AutoCheck::NoneWork { message: i18n::tf("probe.backend.noneWork", &[("count", &worked.len())]) }
        })
    }
}

/// The current network's profile link answers one revalidate ping. False on the cable with
/// Tetherly closed (nothing on the phone answers) and when the phone said it has no network.
fn saved_link_answers() -> BoxFut<bool> {
    let on_cable_closed = !holding() && !job_running() && USB_PRESENT.load(Ordering::SeqCst);
    // the phone said it has neither Wi-Fi nor cellular
    let phone_offline = holding() && PHONE_NET.load(Ordering::SeqCst) == 2;
    if on_cable_closed || phone_offline {
        return Box::pin(async { false });
    }
    Box::pin(async {
        let found = crate::rt::spawn_blocking(|| ProfileStore::system().for_current_network()).await.ok().flatten();
        let Some(link) = found.and_then(|(p, _)| p.link) else { return false };
        matches!(linkprobe::revalidate(&link, &Default::default()).await, linkprobe::Revalidation::Valid { .. })
    })
}

static ENV: OnceLock<Arc<WinEnv>> = OnceLock::new();

/// Starts the watcher: subscribes to the OS events and runs the first evaluation (app opened).
/// Call once from the app's setup; never in `--tool` mode.
pub fn start(app: &App) {
    if WATCHER.get().is_some() {
        return;
    }
    // every Bluetooth connect decision next to the watcher's lines
    bluetooth::btlog::set_sink(|v| log_line(serde_json::json!({ "bluetooth": v })));
    let h = app.clone();
    let w = Watcher::new(Arc::new(move |e| {
        log_event(&e);
        let _ = match e {
            WatchEvent::State(s) => h.emit("connectivity://state", s),
            WatchEvent::Modal(m) => h.emit("connectivity://modal", m),
            WatchEvent::Note(_) => Ok(()),
        };
    }));
    let _ = WATCHER.set(w.clone());
    let env = Arc::new(WinEnv { last_ble: AtomicBool::new(false), last_wired: AtomicBool::new(false) });
    let _ = ENV.set(env.clone());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = TRIGGERS.set(tx.clone());
    let mut subs = SUBSCRIPTIONS.lock().unwrap_or_else(|e| e.into_inner());
    match watch::net_events::subscribe(tx.clone()) {
        Ok(n) => subs.push(Box::new(n)),
        Err(e) => eprintln!("connectivity: network events: {e}"),
    }
    drop(subs);
    // WinRT subscriptions are made on an MTA thread; the handlers fire on system threads
    std::thread::spawn(|| match bluetooth::coord::watch(PHONE_NAME_HINT, || trigger(Trigger::Bluetooth)) {
        Ok(b) => SUBSCRIPTIONS.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(BleWatch(b))),
        Err(e) => eprintln!("connectivity: bluetooth events: {e}"),
    });
    crate::rt::spawn(watch::run_loop(rx, DEBOUNCE, move |t, scope, ct| {
        let w = w.clone();
        let env = env.clone();
        Box::pin(async move { w.evaluate_scope(env.as_ref(), t.text(), scope, ct).await })
    }));
    trigger(Trigger::AppOpened);
}

/// One JSON line per state step and prompt change, in `%LOCALAPPDATA%\Tetherly\logs\connectivity.log`
/// (what the watcher saw and decided, for checking prompts after the fact). Trimmed to the last
/// half when it passes 1 MB.
fn log_event(e: &WatchEvent) {
    log_line(match e {
        WatchEvent::State(s) => serde_json::json!({"state": s}),
        WatchEvent::Modal(m) => serde_json::json!({"modal": m}),
        WatchEvent::Note(n) => serde_json::json!({"note": n}),
    });
}

/// One JSON line in `connectivity.log`, `ms` added. One writer at a time, so lines never mix.
pub fn log_line(mut body: serde_json::Value) {
    use std::io::Write;
    static LOG: Mutex<()> = Mutex::new(());
    let _g = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("Tetherly").join("logs")) else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("connectivity.log");
    let big = std::fs::metadata(&path).map(|m| m.len() > 1 << 20).unwrap_or(false);
    if let Some(t) = big.then(|| std::fs::read_to_string(&path).ok()).flatten() {
        // cut where a line starts, so the file stays valid UTF-8 and whole JSON lines
        let half = t.len() / 2;
        let start = t.as_bytes()[half..].iter().position(|&b| b == b'\n').map_or(t.len(), |i| half + i + 1);
        let _ = std::fs::write(&path, &t[start..]);
    }
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    if let Some(o) = body.as_object_mut() {
        o.insert("ms".into(), (ms as u64).into());
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{body}");
    }
}

struct BleWatch(#[allow(dead_code)] bluetooth::coord::Watch);
// SAFETY: the WinRT objects inside are agile (Radio, BluetoothLEDevice); they are only held to
// keep the subscriptions alive and dropped once at exit.
unsafe impl Send for BleWatch {}

/// The latest evaluation (facts, decision, open soft prompts).
pub fn connectivity_state() -> WatchState {
    WATCHER.get().map(|w| w.state()).unwrap_or_default()
}

/// The window was opened or shown: evaluate again ("every time the app is opened").
pub fn connectivity_check() {
    trigger(Trigger::AppOpened);
}

/// The user skipped a soft prompt. It stays closed until its condition clears and comes back.
pub fn connectivity_dismiss(kind: SoftKind) {
    if let Some(w) = WATCHER.get() {
        w.dismiss(kind);
    }
}

/// The soft prompt's action: a standard test that saves a profile, over the cable when it is in,
/// else Bluetooth. `name` None: the network's label. Progress on `linkprobe://progress`.
pub async fn connectivity_run_standard(app: App, name: Option<String>) -> Result<CreateResult, String> {
    let w = WATCHER.get().ok_or("the connectivity watcher is not running")?;
    w.dismiss(SoftKind::RunStandard);
    let s = w.state();
    let name = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| if s.network_label.is_empty() { i18n::t("probe.backend.thisNetwork").into() } else { s.network_label.clone() });
    let r = crate::linkprofiles::profile_create(app, name, Some(watch::check_transport(s.facts))).await?;
    // the transport only picks the channel for this run; the profile keeps following the setting
    if let Some(p) = &r.profile {
        let _ = linkprobe::profiles::set_profile_transport(&p.id, None);
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn the_bluetooth_fact_holds_while_a_run_is_in_flight() {
        let look = |up, pairing, in_flight| BtLook { up, pairing, in_flight };
        assert_eq!(bt_settled(look(true, false, true), false), Some(true), "up is up");
        assert_eq!(bt_settled(look(false, true, false), false), Some(true), "a pairing waits on the user");
        assert_eq!(bt_settled(look(false, false, true), false), Some(false), "a run is no change");
        assert_eq!(bt_settled(look(false, false, true), true), Some(true), "a run is no change");
        assert_eq!(bt_settled(look(false, false, false), true), None, "settled: the OS answers");
    }

    /// The log's steady state: Wi-Fi up, the phone not answering over Bluetooth, the Bluetooth
    /// workflow's runs starting and ending (each start and end an event that re-checks). The fact
    /// follows `bt_settled` as `WinEnv::bluetooth` does.
    struct Steady {
        in_flight: AtomicBool,
        last: AtomicBool,
        checks: AtomicUsize,
    }

    impl Env for Steady {
        fn wired(&self) -> BoxFut<bool> {
            Box::pin(async { false })
        }
        fn bluetooth(&self) -> BoxFut<bool> {
            self.checks.fetch_add(1, Ordering::SeqCst);
            let look = BtLook { in_flight: self.in_flight.load(Ordering::SeqCst), ..BtLook::default() };
            // the phone does not answer: the OS says so whenever it is asked
            let v = bt_settled(look, self.last.load(Ordering::SeqCst)).unwrap_or(false);
            self.last.store(v, Ordering::SeqCst);
            Box::pin(async move { v })
        }
        fn wifi(&self) -> BoxFut<bool> {
            Box::pin(async { true })
        }
        fn network_label(&self) -> String {
            "Home".into()
        }
        fn auto_check(&self, _via: TransportChoice, _cancel: CancellationToken) -> BoxFut<AutoCheck> {
            Box::pin(async { AutoCheck::Skipped { reason: "test".into() } })
        }
    }

    #[test]
    fn a_steady_state_makes_no_repeated_decisions() {
        let events: Arc<Mutex<Vec<WatchEvent>>> = Arc::default();
        let sink = events.clone();
        let w = Watcher::new(Arc::new(move |e| sink.lock().unwrap().push(e)));
        let env = Steady { in_flight: AtomicBool::new(false), last: AtomicBool::new(false), checks: AtomicUsize::new(0) };
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(w.evaluate(&env, "app opened", CancellationToken::new()));
        let decisions = |ev: &[WatchEvent]| ev.iter().filter_map(|e| if let WatchEvent::State(s) = e { Some(s.decision) } else { None }).collect::<Vec<_>>();
        let modals = |ev: &[WatchEvent]| ev.iter().filter(|e| matches!(e, WatchEvent::Modal(_))).count();
        let first = events.lock().unwrap().clone();
        let d = *decisions(&first).last().expect("a first decision");
        assert!(d.connect_bluetooth && !d.hard, "{d:?}");
        let shown = modals(&first);
        events.lock().unwrap().clear();
        // forty runs of the Bluetooth workflow: each start (a Bluetooth event) and end (a data
        // link event) re-checks
        for _ in 0..40 {
            env.in_flight.store(true, Ordering::SeqCst);
            rt.block_on(w.evaluate_scope(&env, Trigger::Bluetooth.text(), Trigger::Bluetooth.scope(), CancellationToken::new()));
            env.in_flight.store(false, Ordering::SeqCst);
            rt.block_on(w.evaluate_scope(&env, Trigger::DataLink.text(), Trigger::DataLink.scope(), CancellationToken::new()));
        }
        assert!(env.checks.load(Ordering::SeqCst) >= 80, "the fact was checked each time");
        let ev = events.lock().unwrap().clone();
        assert!(decisions(&ev).is_empty(), "no decision repeated or flipped: {:?}", decisions(&ev));
        assert_eq!(modals(&ev), 0, "no prompt shown or hidden again (shown {shown} at first)");
        assert_eq!(w.state().decision, d);
    }
}
