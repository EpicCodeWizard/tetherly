//! Connectivity watcher (Windows side): the OS event sources, the checks behind the three facts,
//! the automatic profile check, and the Tauri commands and events. The logic and the decision
//! table are in `linkprobe::watch`; the contract is in `app\docs\setup-architecture.md`, section
//! "Connectivity watcher and prompts".
//!
//! Event sources: usbmux `Listen` (attach and detach), the Bluetooth radio's `StateChanged`, the
//! paired iPhone's `ConnectionStatusChanged` and the Tetherly advertisement, and IP Helper
//! interface and address change notifications. Checks run at startup and once per event.
//!
//! "Cable" is the phone on the cable with Tetherly answering. While Tetherly answers, the PC holds
//! one connection to it; the phone closing it (app closed or suspended, cable out) is the event.
//! The phone cannot start a connection over USB, so the app opening has no event: only while the
//! phone is on the cable and Tetherly does not answer, the PC tries every 100 ms (local usbmux,
//! no network) and stops as soon as it answers.
//!
//! Events: `connectivity://state` (`linkprobe::watch::WatchState`) after every step, and
//! `connectivity://modal` (`linkprobe::watch::ModalEvent`) when a soft prompt opens or closes.

use crate::linkprofiles::{job_running, probe_opts, CreateResult, RunGuard};
use linkprobe::methods::MethodId;
use linkprobe::profiles::ProfileStore;
use linkprobe::watch::{self, AutoCheck, Env, SoftKind, Trigger, WatchEvent, WatchState, Watcher};
use linkprobe::{BoxFut, Outcome, TransportChoice};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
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

/// How often the PC tries the phone app while the phone is on the cable and Tetherly is closed.
const CABLE_POLL: Duration = Duration::from_millis(100);
/// The held connection to Tetherly on the cable: (id, stop). Its end is the "app closed" event.
static CABLE_HOLD: Mutex<Option<(u64, CancellationToken)>> = Mutex::new(None);
static CABLE_HOLD_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CABLE_POLLING: AtomicBool = AtomicBool::new(false);
/// The phone's own network as it reported it on the held connection: 0 unknown, 1 up, 2 down
/// (no Wi-Fi and no cellular). The phone sends it on every change; the PC has no event of its own.
static PHONE_NET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The last cable check saw the phone on USB (with or without Tetherly answering).
static USB_PRESENT: AtomicBool = AtomicBool::new(false);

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
    tauri::async_runtime::spawn(async move {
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
                                PHONE_NET.store(if up { 1 } else { 2 }, Ordering::SeqCst);
                                trigger(Trigger::Network);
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

/// Tries Tetherly on the cable every [`CABLE_POLL`] until it answers (then holds the connection
/// and re-checks) or the phone leaves the cable. Paused while a profile job holds the phone.
fn start_cable_poll() {
    if CABLE_POLLING.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let c = usbmux_client();
        loop {
            tokio::time::sleep(CABLE_POLL).await;
            if holding() {
                break;
            }
            if job_running() {
                continue;
            }
            let devs = c.list_devices().await.unwrap_or_default();
            let Some(d) = devs.iter().find(|d| d.is_usb()) else { break };
            if let Ok((0, Some(s))) = c.connect(d.device_id, linkprobe::methods::consts::COORD_PORT).await {
                hold(s);
                trigger(Trigger::PhoneApp);
                break;
            }
        }
        CABLE_POLLING.store(false, Ordering::SeqCst);
    });
}

fn usbmux_client() -> usb::usbmux::aio::UsbmuxClient {
    use usb::plist::Layout;
    use usb::usbmux::aio::{ident, UsbmuxClient};
    use usb::usbmux::KeyOrder;
    UsbmuxClient::new(None, ident("Tetherly", KeyOrder::TypeFirst, Layout::Compact), Duration::from_secs(5))
}

/// Opens the usbmux `Listen` session if none is open: every attach or detach after that is an
/// event. When the session ends (Apple Mobile Device Service stopped) it is not reopened on a
/// timer; the next evaluation, from any event, opens it again.
fn ensure_usb_listen() {
    if USB_LISTENING.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let c = usbmux_client();
        if let Ok(mut s) = c.listen().await {
            // the session first reports the phones already attached; only later ones are news
            let mut seen_any = false;
            while let Ok(Some(e)) = usb::usbmux::aio::UsbmuxClient::next_event(&mut s).await {
                let news = match &e {
                    usb::usbmux::aio::UsbmuxEvent::Attached(d) => d.is_usb() && seen_any,
                    usb::usbmux::aio::UsbmuxEvent::Detached(_) => true,
                };
                seen_any = true;
                if news {
                    trigger(Trigger::Usb);
                }
            }
            trigger(Trigger::Usb);
        }
        USB_LISTENING.store(false, Ordering::SeqCst);
    });
}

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
            let devs = c.list_devices().await.unwrap_or_default();
            USB_PRESENT.store(devs.iter().any(|d| d.is_usb()), Ordering::SeqCst);
            let v = match devs.iter().find(|d| d.is_usb()) {
                None => {
                    drop_hold();
                    false
                }
                // the held connection is still open: Tetherly answers
                Some(_) if holding() => true,
                Some(d) => match c.connect(d.device_id, linkprobe::methods::consts::COORD_PORT).await {
                    Ok((0, Some(s))) => {
                        hold(s);
                        true
                    }
                    _ => {
                        start_cable_poll();
                        false
                    }
                },
            };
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
        Box::pin(async move {
            let v = tauri::async_runtime::spawn_blocking(|| bluetooth::coord::reachable_now(PHONE_NAME_HINT)).await.unwrap_or(false);
            if let Some(e) = ENV.get() {
                e.last_ble.store(v, Ordering::SeqCst);
            }
            v
        })
    }

    fn wifi(&self) -> BoxFut<bool> {
        // on the cable with Tetherly closed: nothing on the phone answers a saved link
        let on_cable_closed = !holding() && !job_running() && USB_PRESENT.load(Ordering::SeqCst);
        // the phone said it has neither Wi-Fi nor cellular
        let phone_offline = holding() && PHONE_NET.load(Ordering::SeqCst) == 2;
        if on_cable_closed || phone_offline {
            return Box::pin(async { false });
        }
        Box::pin(async {
            let found = tauri::async_runtime::spawn_blocking(|| ProfileStore::system().for_current_network()).await.ok().flatten();
            let Some(link) = found.and_then(|(p, _)| p.link) else { return false };
            matches!(linkprobe::revalidate(&link, &Default::default()).await, linkprobe::Revalidation::Valid { .. })
        })
    }

    fn network_label(&self) -> String {
        linkprobe::current_network().label
    }

    fn auto_check(&self, via: TransportChoice, cancel: CancellationToken) -> BoxFut<AutoCheck> {
        Box::pin(async move {
            let Ok((_guard, job)) = RunGuard::begin_quiet() else {
                return AutoCheck::Skipped { reason: "another profile job is running".into() };
            };
            // a newer event or profile_cancel stops the listing
            let stop = job.clone();
            let c2 = cancel.clone();
            tauri::async_runtime::spawn(async move {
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
            AutoCheck::NoneWork { message: format!("{} methods connect, but no saved profile works here", worked.len()) }
        })
    }
}

static ENV: OnceLock<Arc<WinEnv>> = OnceLock::new();

/// Starts the watcher: subscribes to the OS events and runs the first evaluation (app opened).
/// Call once from the app's setup; never in `--tool` mode.
pub fn start(app: &AppHandle) {
    if WATCHER.get().is_some() {
        return;
    }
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
    tauri::async_runtime::spawn(watch::run_loop(rx, DEBOUNCE, move |t, scope, ct| {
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
    use std::io::Write;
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
    let body = match e {
        WatchEvent::State(s) => serde_json::json!({"ms": ms, "state": s}),
        WatchEvent::Modal(m) => serde_json::json!({"ms": ms, "modal": m}),
        WatchEvent::Note(n) => serde_json::json!({"ms": ms, "note": n}),
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{body}");
    }
}

struct BleWatch(#[allow(dead_code)] bluetooth::coord::Watch);
// SAFETY: the WinRT objects inside are agile (Radio, BluetoothLEDevice); they are only held to
// keep the subscriptions alive and dropped once at exit.
unsafe impl Send for BleWatch {}

/// The latest evaluation (facts, decision, open soft prompts).
#[tauri::command]
pub fn connectivity_state() -> WatchState {
    WATCHER.get().map(|w| w.state()).unwrap_or_default()
}

/// The window was opened or shown: evaluate again ("every time the app is opened").
#[tauri::command]
pub fn connectivity_check() {
    trigger(Trigger::AppOpened);
}

/// The user skipped a soft prompt. It stays closed until its condition clears and comes back.
#[tauri::command]
pub fn connectivity_dismiss(kind: SoftKind) {
    if let Some(w) = WATCHER.get() {
        w.dismiss(kind);
    }
}

/// The soft prompt's action: a standard test that saves a profile, over the cable when it is in,
/// else Bluetooth. `name` None: the network's label. Progress on `linkprobe://progress`.
#[tauri::command]
pub async fn connectivity_run_standard(app: AppHandle, name: Option<String>) -> Result<CreateResult, String> {
    let w = WATCHER.get().ok_or("the connectivity watcher is not running")?;
    w.dismiss(SoftKind::RunStandard);
    let s = w.state();
    let name = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| if s.network_label.is_empty() { "This network".into() } else { s.network_label.clone() });
    let r = crate::linkprofiles::profile_create(app, name, Some(watch::check_transport(s.facts))).await?;
    // the transport only picks the channel for this run; the profile keeps following the setting
    if let Some(p) = &r.profile {
        let _ = linkprobe::profiles::set_profile_transport(&p.id, None);
    }
    Ok(r)
}
