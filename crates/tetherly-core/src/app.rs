//! The app's life: [`boot`] before the shell's UI loop (one instance per session, process
//! setup), [`start`] once the shell can take events and windows (the host, every watcher, the
//! startup admin step), and the exit ([`begin_shutdown`], [`stop_for_exit`]). Also the host's own
//! commands (`list_features`, `run_action`, `row_set`, the admin modal).
//!
//! Events: `feature-state` ([`StatePayload`]) and `feature-batch` (`Vec<`[`BatchItem`]`>`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::host::{self, ActionResult, Event, Host, Options, Row};
use crate::ui::App;
use crate::{
    assistive, boottrace, btpair, btsession, compat, connectivity, datalinkcmds, featuregate, features, host_settings, instance,
    latency, mirrorwin, pairflow, phonelink, phonewin, setup_batch, speakerpolicy, telurl, tuning, uiwin, win, wired,
};

#[derive(Clone, Serialize)]
pub struct StatePayload {
    pub id: String,
    #[serde(flatten)]
    pub state: host::State,
}

/// What the window takes from a batch: feature events (a pairing code). Logs stay in the host.
#[derive(Clone, Serialize)]
pub struct BatchItem {
    pub id: String,
    pub kind: String,
    pub json: String,
}

pub(crate) fn batch_items(ev: Event, out: &mut Vec<BatchItem>) {
    match ev {
        Event::Feature { id, kind, json } => out.push(BatchItem { id, kind, json }),
        Event::Batch(v) => v.into_iter().for_each(|e| batch_items(e, out)),
        Event::Log { .. } | Event::Dropped { .. } | Event::State { .. } => {}
    }
}

pub fn list_features(host: &Host) -> Vec<Row> {
    host.rows()
}

/// Anything that can wait on a feature runs here, never on the UI thread.
pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    crate::rt::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

pub async fn run_action(host: Host, id: String, action: String, input: Option<String>) -> Result<ActionResult, String> {
    blocking(move || host.run_action(&id, &action, input.as_deref())).await
}

/// The Settings section's toggle: starts or stops one of [`features::SETTINGS_ROWS`]. Other rows
/// belong to the cards, which start and stop them themselves.
pub async fn row_set(host: Host, id: String, on: bool) -> Result<(), String> {
    if !features::SETTINGS_ROWS.contains(&id.as_str()) {
        return Err(format!("{id} is not a settings row"));
    }
    blocking(move || if on { host.start(&id).map(|_| ()) } else { host.stop(&id).map(|_| ()) }).await
}

/// What the startup admin step left undone (`setup_batch::AdminState`).
pub fn admin_status() -> setup_batch::AdminState {
    setup_batch::admin_status()
}

/// Retry and Retry admin: the batch again for what is missing (one UAC prompt).
pub async fn admin_retry(app: App, host: Host) -> Result<setup_batch::AdminState, String> {
    blocking(move || Ok(setup_batch::admin_retry(&app, &host))).await
}

/// Continue anyway: closes the modal.
pub fn admin_dismiss(app: &App) -> setup_batch::AdminState {
    setup_batch::admin_dismiss(app)
}

/// Opens or brings up the main window from any thread (the tray).
pub fn open_main(app: &App) {
    let h = app.clone();
    let _ = app.run_on_main_thread(move || create_or_show_main(&h));
}

/// Close in the tray menu: stops every feature, then exits.
pub fn quit(app: &App) {
    begin_shutdown(app);
}

/// Must run on the main thread.
pub fn create_or_show_main(app: &App) {
    if let Err(e) = uiwin::open_on_main(app, uiwin::MAIN) {
        eprintln!("cannot create the window: {e}");
    }
}

/// Every feature was stopped for the exit; exit requests now go through.
static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
/// `--background`: closing the window keeps the app and its features running.
static BACKGROUND: AtomicBool = AtomicBool::new(false);

pub fn shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::SeqCst)
}

pub fn shutdown_done() -> bool {
    SHUTDOWN_DONE.load(Ordering::SeqCst)
}

/// Features are down (an update's installer takes over now).
pub fn mark_shutdown_done() {
    SHUTDOWN_DONE.store(true, Ordering::SeqCst);
}

/// Everything an exit (or an update's installer) needs stopped first. Blocks. How long each
/// step and each feature's stop took goes to `connectivity.log` (`exit`), so a slow Close names
/// what it waited on.
pub fn stop_for_exit(host: &Host) {
    let t0 = std::time::Instant::now();
    let ms = |d: std::time::Duration| (d.as_secs_f64() * 1e3).round();
    let mut at = t0;
    let mut lap = || {
        let d = at.elapsed();
        at = std::time::Instant::now();
        ms(d)
    };
    datalinkcmds::shutdown();
    let link = lap();
    bluetooth::authguard::stop();
    let guard = lap();
    let rows = host.stop_all_timed();
    let stop_all = lap();
    // a wired screen mirror gives the phone back to Apple's driver while the helper runs
    wired::on_exit(host);
    let driver = lap();
    tuning::release_gpu_warm();
    let gpu = lap();
    let rows: serde_json::Map<String, serde_json::Value> = rows.into_iter().map(|(id, d)| (id.to_string(), ms(d).into())).collect();
    connectivity::log_line(serde_json::json!({ "exit": {
        "link_bye_ms": link, "auth_guard_ms": guard, "stop_all_ms": stop_all, "rows_ms": rows,
        "driver_ms": driver, "gpu_ms": gpu, "total_ms": ms(t0.elapsed()),
    } }));
}

/// Last resort when the exit did not come through the window.
pub fn exit_fallback(host: &Host) {
    bluetooth::authguard::stop();
    host.stop_all();
    wired::on_exit(host);
    tuning::release_gpu_warm();
}

/// Stops all features on a worker thread, then exits; the window stays until then.
pub fn begin_shutdown(app: &App) {
    if SHUTTING_DOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("shutdown".into())
        .spawn(move || {
            stop_for_exit(&app.host().expect("the host is set before the app starts"));
            SHUTDOWN_DONE.store(true, Ordering::SeqCst);
            app.exit(0);
        });
}

/// How the shell wants the app to start ([`configure`], before [`boot`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupOpts {
    /// The main window shows at once with a loading state. The startup checks, the GPU warm start
    /// and the admin prompt wait for its first frame ([`first_frame`]); `startup://ready` says
    /// when the checks are done. Off: the window waits for the checks and the prompt.
    pub early_main: bool,
}

impl StartupOpts {
    pub const DEFAULT: StartupOpts = StartupOpts { early_main: false };
}

static STARTUP_OPTS: std::sync::Mutex<StartupOpts> = std::sync::Mutex::new(StartupOpts::DEFAULT);

/// Before [`boot`].
pub fn configure(o: StartupOpts) {
    *STARTUP_OPTS.lock().unwrap_or_else(|e| e.into_inner()) = o;
}

pub fn startup_opts() -> StartupOpts {
    *STARTUP_OPTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The main window shows before the startup checks end (and there is a main window to show).
pub fn early_main() -> bool {
    startup_opts().early_main && !BACKGROUND.load(Ordering::SeqCst)
}

/// The main window's first frame is on screen (or there will be none to wait for).
static FIRST_FRAME: (std::sync::Mutex<bool>, std::sync::Condvar) = (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// From the shell: the main window's first frame was presented. The work held for it starts.
pub fn first_frame() {
    let mut f = FIRST_FRAME.0.lock().unwrap_or_else(|e| e.into_inner());
    if !*f {
        *f = true;
        boottrace::mark("first frame presented");
        FIRST_FRAME.1.notify_all();
    }
}

/// Blocks until the main window's first frame is on screen, at most `max`. Returns at once without
/// an early main window (the option off, or `--background`). True if the frame came.
pub fn wait_first_frame(max: std::time::Duration) -> bool {
    if !early_main() {
        return true;
    }
    let f = FIRST_FRAME.0.lock().unwrap_or_else(|e| e.into_inner());
    let (f, _) = FIRST_FRAME
        .1
        .wait_timeout_while(f, max, |done| !*done)
        .unwrap_or_else(|e| e.into_inner());
    *f
}

/// The startup checks are done: the main window swaps its loading state for the cards.
pub const READY_EVENT: &str = "startup://ready";
static READY: AtomicBool = AtomicBool::new(false);

/// The loading state is over (always true without an early main window).
pub fn startup_ready() -> bool {
    !early_main() || READY.load(Ordering::SeqCst)
}

/// Once: `startup://ready`. From the checks, or the cap when they hang.
pub(crate) fn mark_ready(app: &App, why: &str) {
    if READY.swap(true, Ordering::SeqCst) {
        return;
    }
    boottrace::mark(&format!("ready ({why})"));
    let _ = app.emit(READY_EVENT, ());
}

/// How long checks that hang may keep the loading state after the first frame.
const READY_CAP: std::time::Duration = std::time::Duration::from_secs(6);

#[derive(Debug, Default, PartialEq)]
pub struct AppFlags {
    /// `--background` (sign-in start): no window until a second launch; starts the saved rows.
    pub background: bool,
    /// `--show`, `--quit`: sent to the running instance by a second launch.
    pub show: bool,
    pub quit: bool,
}

/// Anything else (unknown flags, a file Windows passed) is ignored.
pub fn parse_app_flags(args: &[String]) -> AppFlags {
    let mut f = AppFlags::default();
    for a in args {
        match a.as_str() {
            "--background" => f.background = true,
            "--show" => f.show = true,
            "--quit" => f.quit = true,
            _ => {}
        }
    }
    f
}

/// What [`boot`] found out, for [`start`].
pub struct Boot {
    signals: instance::Signals,
    opts: Options,
    pub background: bool,
    start_rows: Vec<String>,
}

/// Before the shell's UI loop. A second launch hands its request to the running instance and
/// exits here.
pub fn boot() -> Boot {
    boottrace::mark("boot begins");
    // ring and aws-lc-rs are both linked: pick one before any TLS or QUIC use
    linkprobe::ensure_crypto();
    #[cfg(windows)]
    phone_windows::sink::set_phone_addresses(|| uiwin::known_phone().classic);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = parse_app_flags(&args);
    // one instance per session: a later launch hands its request over and exits
    let signals = match instance::claim() {
        instance::Claim::Primary(s) => s,
        instance::Claim::Secondary => {
            let r = if flags.quit {
                instance::signal_quit()
            } else if let Some(n) = telurl::from_args(&args) {
                telurl::write_request(&n) && instance::signal_dial()
            } else {
                instance::signal_show()
            };
            std::process::exit(if r { 0 } else { 1 });
        }
    };
    if flags.show || flags.quit {
        std::process::exit(1);
    }
    BACKGROUND.store(flags.background, Ordering::SeqCst);
    // admin steps go to the session's elevated helper (one prompt), else prompt per step
    tetherly_windows::elevate::set_broker(crate::elevhelper::client::broker);
    win::set_dpi_awareness();
    // Tetherly's own app identity for its windows: without one, Windows matches the running exe to
    // a Start-menu shortcut that points at it, and the only ones are the iPhone media shortcuts
    // (Music, Spotify), so the taskbar showed the Music icon. Same id as the notifications.
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&windows::core::HSTRING::from(
            notifications_windows::AUMID,
        ));
    }
    win::install_crash_handler();
    win::pin_com_mta();
    // built here first so every thread sees the same plan
    let _ = tetherly_windows::cpu::plan();
    // before the warm start: it opens the device the preference picks
    host_settings::apply();
    // with an early main window the warm start follows the startup checks (`setup_batch`): its
    // DLL loads (WinFsp, imaging, the NVIDIA driver) hold the process's loader lock, which the
    // window's own device and DLLs and the checks' threads need too
    if !early_main() {
        tuning::spawn_warm_start();
    }
    compat::spawn_report(
        features::registry()
            .iter()
            .flat_map(|f| {
                let s = f.spec();
                s.rows().into_iter().map(move |v| (s.id.to_string(), v.id.to_string(), v.label.to_string()))
            })
            .collect(),
    );
    let opts = Options {
        elevate: true,
        latency_log: Some(latency::default_log_path()),
        ..Options::default()
    };
    let background = flags.background;
    let start_rows = if background {
        instance::load_background_list(&instance::background_list_path())
            .into_iter()
            .filter(|r| !uiwin::card_row(r))
            .collect()
    } else {
        Vec::new()
    };
    boottrace::mark("boot done");
    Boot { signals, opts, background, start_rows }
}

/// From the shell's setup, on its UI thread, once `app`'s shell can take events and windows:
/// builds the host (kept in `app`), starts every watcher, shows the main window (unless
/// `--background`) and the startup admin step. Returns the host for the shell's own state.
pub fn start(app: &App, boot: Boot) -> Host {
    let Boot { signals, opts, background, start_rows } = boot;
    boottrace::mark("core start begins");
    let handle = app.clone();
    let sink = Arc::new(move |ev: Event| {
        mirrorwin::observe(&ev);
        pairflow::observe(&ev);
        btsession::observe(&ev);
        assistive::observe(&ev);
        let _ = match ev {
            Event::State { id, state } => {
                uiwin::on_state(&handle, &id, &state);
                speakerpolicy::on_state(&handle, &id, &state);
                if let Some(h) = handle.host() {
                    wired::on_state(&h, &id, &state);
                }
                handle.emit("feature-state", StatePayload { id, state })
            }
            other => {
                let mut items = Vec::new();
                batch_items(other, &mut items);
                if items.is_empty() {
                    return;
                }
                for i in items.iter().filter(|i| i.id == "device-status" && i.kind == "status") {
                    uiwin::on_status(&handle, &i.json);
                }
                phonewin::on_batch(&handle, &items);
                // a notification's body was clicked on the PC
                for i in items.iter().filter(|i| i.kind == "open") {
                    let h = handle.clone();
                    let phone = i.json.contains("\"phone\"");
                    let _ = std::thread::Builder::new().name("notif-open".into()).spawn(move || {
                        let r = if phone { uiwin::open(&h, uiwin::PHONE) } else { mirrorwin::open_remote(&h) };
                        if let Err(e) = r {
                            eprintln!("notification open: {e}");
                        }
                    });
                }
                handle.emit("feature-batch", items)
            }
        };
    });
    let host = Host::new(features::registry(), opts, sink);
    app.set_host(host.clone());
    boottrace::mark("host built");
    datalinkcmds::start(app);
    featuregate::start(app);
    features::contacts::start(app);
    features::photos::start(app);
    phonewin::start(app);
    uiwin::watch_live_name(app);
    pairflow::start(app);
    assistive::start(app);
    // the Bluetooth request: on its own while the Bluetooth link is down
    btpair::start(app);
    connectivity::start(app);
    // the phone's classic authentication requests are answered by Tetherly, not Windows
    bluetooth::authguard::set_target(uiwin::phone_bt_address);
    bluetooth::authguard::set_le_bond_check(pairflow::phone_le_bond);
    bluetooth::authguard::set_on_accepted(|| bluetooth::retry::kick(bluetooth::retry::Source::Event, "classic pairing accepted"));
    // a side-by-side test copy (TETHERLY_INSTANCE) leaves the PC's radio and its pairing
    // callbacks to the real app: both are machine-wide
    let shared = !tetherly_windows::instance::active();
    if shared {
        let _ = std::thread::Builder::new().name("bt-auth-guard".into()).spawn(bluetooth::authguard::start);
    }
    // this PC's Bluetooth radio: switched on now and whenever it goes off (rate limited);
    // after connectivity::start so its log reaches connectivity.log
    #[cfg(windows)]
    if shared {
        bluetooth::adapter::start_keeper();
    }
    // the phone's driver: Apple's by default, libusb0 only for wired screen mirroring (or
    // the own driver chosen for this PC)
    wired::start(app, &host);
    // the window is created now (its page loads) but shows once the admin step is over
    uiwin::hold_main(app);
    boottrace::mark("watchers started");
    if !background {
        create_or_show_main(app);
        boottrace::mark("main window requested");
    }
    // one UAC prompt for whatever setup still needs admin; also starts the saved rows
    setup_batch::spawn_startup(app.clone(), host.clone(), start_rows);
    if early_main() {
        // checks that hang must not keep the loading state for good
        let app = app.clone();
        let _ = std::thread::Builder::new().name("ready-cap".into()).spawn(move || {
            wait_first_frame(READY_CAP);
            std::thread::sleep(READY_CAP);
            mark_ready(&app, "cap");
        });
    }
    // the cards that are on (all by default) start in the background, then follow the gates
    uiwin::spawn_apply(&host);
    // tel: and callto: links open the Phone window with the number on the keypad
    telurl::spawn_register();
    phonelink::start(app);
    if let Some(n) = telurl::from_args(&std::env::args().skip(1).collect::<Vec<_>>()) {
        telurl::deliver(app, n);
    }
    let handle = app.clone();
    instance::spawn_listener(signals, move |req| {
        let h = handle.clone();
        match req {
            instance::Request::Show => {
                let h2 = h.clone();
                let _ = h.run_on_main_thread(move || create_or_show_main(&h2));
            }
            instance::Request::Quit => begin_shutdown(&h),
            instance::Request::Dial => telurl::on_signal(&h),
        }
    });
    boottrace::mark("core start done");
    host
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn app_flags() {
        assert_eq!(parse_app_flags(&[]), AppFlags::default());
        let f = parse_app_flags(&a(&["--background", "--run", "camera"]));
        assert_eq!(
            f,
            AppFlags {
                background: true,
                ..AppFlags::default()
            },
            "the console modes are gone: anything else is ignored"
        );
        assert!(parse_app_flags(&a(&["--show"])).show);
        assert!(parse_app_flags(&a(&["--quit"])).quit);
    }

    #[test]
    fn batches_carry_feature_events_only() {
        let mut out = Vec::new();
        batch_items(
            Event::Batch(vec![
                Event::Log {
                    id: "a".into(),
                    stream: host::Stream::Stdout,
                    line: "x".into(),
                },
                Event::Batch(vec![Event::Feature {
                    id: "a".into(),
                    kind: "pin".into(),
                    json: "{}".into(),
                }]),
                Event::Dropped { total: 3 },
            ]),
            &mut out,
        );
        let j = serde_json::to_string(&out).unwrap();
        assert_eq!(j, r#"[{"id":"a","kind":"pin","json":"{}"}]"#);
    }
}
