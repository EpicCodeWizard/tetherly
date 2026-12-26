//! The windows of the new UI and the main window's cards.
//!
//! Windows: `main` (the cards), `phone`, `photos`, `camera-settings`, `mic-settings` belong to
//! the UI shell (GPUI views, picked by label), reached through
//! [`crate::ui::WindowIntents`]. `mirror` is a native window (`crate::mirrorwin`), not a shell
//! window, for speed.
//!
//! Events: `ui://windows` (payload `Vec<String>`, the open window labels other than `main`)
//! whenever one opens or closes; `ui://cards` (payload [`Cards`]) when a card toggles.
//!
//! Cards that run in the background (notifications, media, clipboard, files, camera, microphone)
//! are kept in `%APPDATA%\Tetherly\cards.json`, all on by default, and are the only source of truth
//! for their rows (the old `--background` list keeps the other rows). [`apply`] runs at start (with
//! or without a window), on every link gate change, on a card toggle, and 5 s after a card row
//! ends on its own: each card that is on and allowed is started if it is not running, a card that
//! is off is stopped, and the two notifications cards pick one variant of the one feature (the old
//! one stops before the new one starts). General info always runs (it names the phone). Nothing
//! but csmuxd runs before setup is complete (`featuregate`'s setup hold): held rows are stopped.
//!
//! `ui://identity` (payload [`Identity`]: `{name, model, modelNumber, connected, display}`) when general
//! info's snapshot changes it; command `phone_identity` for the current one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::host::{Host, State as RowState};
use crate::ui::App;

pub const MAIN: &str = "main";
pub const PHONE: &str = "phone";
pub const PHOTOS: &str = "photos";
pub const CAMERA_SETTINGS: &str = "camera-settings";
pub const MIC_SETTINGS: &str = "mic-settings";
pub const MIRROR: &str = "mirror";

static OPEN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// A window is open now (native ones included).
pub fn is_window_open(label: &str) -> bool {
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).contains(label)
}

fn open_list() -> Vec<String> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

/// Records a window opening or closing and tells the page. Native windows call it too.
pub fn set_open(app: &App, label: &str, open: bool) {
    if label == MAIN {
        return;
    }
    let changed = {
        let mut s = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if open { s.insert(label.to_string()) } else { s.remove(label) }
    };
    if changed {
        let _ = app.emit("ui://windows", open_list());
        // the Screen window owns AirPlay and the cable: the speaker moves off them or back
        if label == MIRROR {
            crate::speakerpolicy::spawn_apply(app);
        }
    }
}

/// A shell window's title and sizes in logical pixels.
pub struct WinSpec {
    pub title: &'static str,
    pub w: f64,
    pub h: f64,
    pub min_w: f64,
    pub min_h: f64,
}

pub fn spec(label: &str) -> Option<WinSpec> {
    Some(match label {
        MAIN => WinSpec { title: i18n::t("main.windowTitle"), w: 1040.0, h: 740.0, min_w: 520.0, min_h: 380.0 },
        PHONE => WinSpec { title: i18n::t("phone.title"), w: 420.0, h: 860.0, min_w: 360.0, min_h: 640.0 },
        PHOTOS => WinSpec { title: i18n::t("photos.windowTitle"), w: 1180.0, h: 800.0, min_w: 640.0, min_h: 480.0 },
        CAMERA_SETTINGS => WinSpec { title: i18n::t("camera.title"), w: 900.0, h: 620.0, min_w: 640.0, min_h: 460.0 },
        MIC_SETTINGS => WinSpec { title: i18n::t("mic.title"), w: 640.0, h: 560.0, min_w: 480.0, min_h: 420.0 },
        _ => return None,
    })
}

/// The main or Phone window opened or closed: fetch the latest calls, favorites and contacts
/// from the phone. These, and the Phone window's contacts page opening or closing, are the only
/// triggers: never on focus, a timer or a reconnect. In the background; a
/// trigger while a pull runs joins it.
pub fn sync_on_open(app: &App, label: &str) {
    if label != MAIN && label != PHONE {
        return;
    }
    // no contacts sync or PBAP pull before setup is complete
    if !bluetooth::gate::complete() {
        return;
    }
    contacts_windows::api::sync_now();
    crate::phonewin::refresh_all(app);
}

/// The main window waits for the startup admin step (`crate::setup_batch::spawn_startup`):
/// while `held`, a show is kept as `pending` and done by [`release_main`]. `epoch` names the
/// current safety timer.
struct MainHold {
    held: bool,
    pending: bool,
    epoch: u32,
}

static MAIN_HOLD: Mutex<MainHold> = Mutex::new(MainHold { held: false, pending: false, epoch: 0 });

/// How long the startup checks may hide the window before it shows anyway.
const HOLD_CHECKS: Duration = Duration::from_secs(6);
/// How long the prompt and the batch may.
const HOLD_BATCH: Duration = Duration::from_secs(10 * 60);

/// Before the main window is created at startup: it shows after [`release_main`].
pub fn hold_main(app: &App) {
    let epoch = {
        let mut h = MAIN_HOLD.lock().unwrap_or_else(|e| e.into_inner());
        h.held = true;
        h.epoch += 1;
        h.epoch
    };
    // an early main window is already up: nothing to cap
    if !crate::app::early_main() {
        hold_cap(app, epoch, HOLD_CHECKS);
    }
}

/// The admin prompt is about to show: the window waits for it and the batch, not just the checks.
pub fn extend_main_hold(app: &App) {
    let epoch = {
        let mut h = MAIN_HOLD.lock().unwrap_or_else(|e| e.into_inner());
        if !h.held {
            return;
        }
        h.epoch += 1;
        h.epoch
    };
    hold_cap(app, epoch, HOLD_BATCH);
}

/// A check or the batch that hangs must not hide the app for good.
fn hold_cap(app: &App, epoch: u32, after: Duration) {
    let app = app.clone();
    let _ = std::thread::Builder::new().name("main-hold".into()).spawn(move || {
        std::thread::sleep(after);
        let late = {
            let h = MAIN_HOLD.lock().unwrap_or_else(|e| e.into_inner());
            h.held && h.epoch == epoch
        };
        if late {
            eprintln!("main window: shown after {} s without the admin step's end", after.as_secs());
            release_main(&app);
        }
    });
}

/// False while the main window is held; its show then waits for [`release_main`].
pub fn may_show(label: &str) -> bool {
    if let Some(warm) = warm_flag(label) {
        // built ahead and hidden: it shows when a call or the user opens it
        return !warm.load(std::sync::atomic::Ordering::SeqCst);
    }
    if label != MAIN {
        return true;
    }
    // the shell shows a loading state until the checks are done (`app::early_main`)
    if crate::app::early_main() {
        return true;
    }
    let mut h = MAIN_HOLD.lock().unwrap_or_else(|e| e.into_inner());
    if h.held {
        h.pending = true;
        return false;
    }
    true
}

/// The admin step is over (or not needed): the main window shows if it was asked to meanwhile.
pub fn release_main(app: &App) {
    let show = {
        let mut h = MAIN_HOLD.lock().unwrap_or_else(|e| e.into_inner());
        if !h.held {
            return;
        }
        h.held = false;
        std::mem::take(&mut h.pending)
    };
    crate::boottrace::mark("main window released");
    if !show {
        return;
    }
    let h = app.clone();
    let _ = app.run_on_main_thread(move || {
        if h.windows().exists(MAIN) {
            h.windows().show(MAIN);
        }
    });
}

/// The Phone and Photos windows are built hidden and only hidden on close, so opening one shows it
/// at once instead of waiting for a new window and its first render (seconds). True while it
/// is hidden that way.
static PHONE_WARM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PHOTOS_WARM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn warm_flag(label: &str) -> Option<&'static std::sync::atomic::AtomicBool> {
    match label {
        PHONE => Some(&PHONE_WARM),
        PHOTOS => Some(&PHOTOS_WARM),
        _ => None,
    }
}

/// The event a kept window's page hears when it is hidden or shown again. Photos has its own
/// names: `emit` reaches every window, and the Phone page resets on `ui://hidden`.
fn kept_event(label: &str, shown: bool) -> &'static str {
    match (label, shown) {
        (PHOTOS, false) => "photos://window-hidden",
        (PHOTOS, true) => "photos://window-shown",
        (_, false) => "ui://hidden",
        (_, true) => "ui://shown",
    }
}

/// Builds the Phone or Photos window hidden, once the main window is up (never in `--background`).
pub fn prewarm(app: &App, label: &'static str) {
    let Some(warm) = warm_flag(label) else { return };
    let h = app.clone();
    let _ = app.run_on_main_thread(move || {
        if h.windows().exists(label) || !bluetooth::gate::complete() {
            return;
        }
        warm.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Err(e) = h.windows().build(label) {
            warm.store(false, std::sync::atomic::Ordering::SeqCst);
            eprintln!("{label} window prewarm: {e}");
        }
    });
}

/// From the shell's close request: the Phone or Photos window's close hides it instead. Returns
/// true when it did.
pub fn hide_on_close(app: &App, label: &str) -> bool {
    let Some(warm) = warm_flag(label) else { return false };
    if !app.windows().exists(label) {
        return false;
    }
    warm.store(true, std::sync::atomic::Ordering::SeqCst);
    app.windows().hide(label);
    let _ = app.emit(kept_event(label, false), ());
    app.windows().hide_rendering(label);
    // a close as far as the rest of the app knows
    set_open(app, label, false);
    sync_on_open(app, label);
    true
}

/// Opens or focuses a window. Must run on the main thread.
pub fn open_on_main(app: &App, label: &str) -> Result<(), String> {
    if label == MIRROR {
        return crate::mirrorwin::open(app);
    }
    let w = app.windows();
    // an opening, not a focus of a window already shown
    if !w.exists(label) || !w.is_visible(label) {
        sync_on_open(app, label);
    }
    if let Some(warm) = warm_flag(label) {
        warm.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    if w.exists(label) {
        if label != MAIN {
            set_open(app, label, true);
        }
        if warm_flag(label).is_some() && !w.is_visible(label) {
            if label == PHONE {
                // the prewarmed page ran `phone_start` once, when it was built: rows stopped since
                // (a removal and a new setup) run again, and the page reloads what it shows
                crate::phonewin::start_rows(app);
            }
            let _ = app.emit(kept_event(label, true), ());
        }
        if may_show(label) {
            w.show(label);
        }
        return Ok(());
    }
    w.build(label)?;
    if label != MAIN {
        set_open(app, label, true);
    }
    Ok(())
}

/// The page's first render is done (`ui_ready`): shows the window unless it stays hidden for now
/// (prebuilt and hidden, or the held main window), then prewarms Phone and Photos after the main
/// window. Returns whether the window is on screen now. UI thread.
pub fn ui_ready(app: &App, label: &str) -> bool {
    let shown = show_ready(app, label);
    if !shown {
        // prebuilt and hidden (Phone, Photos) or held (main): nothing to paint until it shows,
        // and a prebuilt page stays frozen until then
        if label == PHONE || label == PHOTOS {
            app.windows().hide_rendering(label);
        } else {
            app.windows().set_rendering(label, false);
        }
    }
    if label == MAIN {
        let app = app.clone();
        // after the main window's own start, off its critical path; one window at a time
        let _ = std::thread::Builder::new().name("window-prewarm".into()).spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            prewarm(&app, PHONE);
            std::thread::sleep(std::time::Duration::from_secs(2));
            prewarm(&app, PHOTOS);
        });
    }
    shown
}

/// False when the window stays hidden for now.
fn show_ready(app: &App, label: &str) -> bool {
    // the main window waits for the startup admin prompt
    if !may_show(label) {
        return false;
    }
    app.windows().show(label);
    true
}

/// Opens from any thread.
pub fn open(app: &App, label: &str) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let h = app.clone();
    let l = label.to_string();
    app.run_on_main_thread(move || {
        let _ = tx.send(open_on_main(&h, &l));
    })?;
    rx.recv().map_err(|e| e.to_string())?
}

pub fn close(app: &App, label: &str) {
    if label == MIRROR {
        crate::mirrorwin::close(app);
        return;
    }
    if app.windows().exists(label) {
        app.windows().close(label);
    }
}

/// Every window but the main one: on a reset (Remove iPhone, a fresh setup) nothing of the old
/// phone stays on screen. The Phone window hides, as its own close does.
pub fn close_feature_windows(app: &App) {
    for label in [PHONE, PHOTOS, CAMERA_SETTINGS, MIC_SETTINGS, MIRROR] {
        if label == PHONE {
            if app.windows().exists(PHONE) && app.windows().is_visible(PHONE) {
                hide_on_close(app, PHONE);
            }
        } else if label == PHOTOS {
            // gone for good, hidden or not: its page holds the old phone's library
            if app.windows().exists(PHOTOS) {
                PHOTOS_WARM.store(false, std::sync::atomic::Ordering::SeqCst);
                app.windows().destroy(PHOTOS);
            }
        } else {
            close(app, label);
        }
    }
}

/// From the shell's window events: a shell window was destroyed.
pub fn destroyed(app: &App, label: &str) {
    set_open(app, label, false);
    sync_on_open(app, label);
}

pub async fn window_open(app: App, label: String) -> Result<(), String> {
    crate::rt::spawn_blocking(move || open(&app, &label)).await.map_err(|e| e.to_string())?
}

pub fn windows_open() -> Vec<String> {
    open_list()
}

/// Windows' own window menu (Restore, Move, Size, Minimize, Maximize, Close) for a frameless
/// window `hwnd`, at screen point (x, y) in physical pixels: what a right-click on a native title
/// bar or Alt+Space shows. The chosen item runs as the system command it is.
pub fn window_system_menu(hwnd: isize, resizable: bool, x: i32, y: i32) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMenu, IsZoomed, PostMessageW, SetForegroundWindow, TrackPopupMenu, EnableMenuItem, MF_BYCOMMAND,
            MF_ENABLED, MF_GRAYED, SC_MAXIMIZE, SC_MOVE, SC_RESTORE, SC_SIZE, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_SYSCOMMAND,
        };
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        unsafe {
            let menu = GetSystemMenu(hwnd, false);
            if menu.is_invalid() {
                return Err("this window has no system menu".into());
            }
            // the states a native caption shows: restore only when maximized, move and size only when not
            let max = IsZoomed(hwnd).as_bool();
            let on = |b: bool| if b { MF_ENABLED } else { MF_GRAYED };
            let _ = EnableMenuItem(menu, SC_RESTORE, MF_BYCOMMAND | on(max));
            let _ = EnableMenuItem(menu, SC_MOVE, MF_BYCOMMAND | on(!max));
            let _ = EnableMenuItem(menu, SC_SIZE, MF_BYCOMMAND | on(!max && resizable));
            let _ = EnableMenuItem(menu, SC_MAXIMIZE, MF_BYCOMMAND | on(!max && resizable));
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, Some(0), hwnd, None);
            if cmd.0 != 0 {
                let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(cmd.0 as usize), LPARAM(0));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (hwnd, resizable, x, y);
    Ok(())
}

// cards

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Cards {
    pub notifications: bool,
    pub media: bool,
    pub clipboard: bool,
    pub files: bool,
    pub camera: bool,
    pub microphone: bool,
    /// The Bluetooth Speaker card: off unless turned on (the PC is never an audio output otherwise).
    pub speaker: bool,
    /// Cards whose help popup the user asked not to see again ("Don't show again").
    pub help_hidden: BTreeSet<String>,
}

impl Default for Cards {
    fn default() -> Self {
        Cards {
            notifications: true,
            media: true,
            clipboard: true,
            files: true,
            camera: true,
            microphone: true,
            speaker: false,
            help_hidden: BTreeSet::new(),
        }
    }
}

fn app_data(file: &str) -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join(file)
}

fn write_atomic(p: &std::path::Path, text: &str) -> Result<(), String> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, p).map_err(|e| e.to_string())
}

static CARDS: Mutex<Option<Cards>> = Mutex::new(None);

pub fn cards() -> Cards {
    let mut c = CARDS.lock().unwrap_or_else(|e| e.into_inner());
    c.get_or_insert_with(|| read_cards(&app_data("cards.json"))).clone()
}

fn read_cards(p: &std::path::Path) -> Cards {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_cards(p: &std::path::Path, c: &Cards) -> Result<(), String> {
    write_atomic(p, &serde_json::to_string_pretty(c).map_err(|e| e.to_string())?)
}

fn save_cards(c: &Cards) -> Result<(), String> {
    write_cards(&app_data("cards.json"), c)?;
    *CARDS.lock().unwrap_or_else(|e| e.into_inner()) = Some(c.clone());
    Ok(())
}

/// A feature the cards own, with every row it has.
struct CardFeature {
    id: &'static str,
    rows: &'static [&'static str],
}

const NOTIFICATION_ROWS: &[&str] = &["notifications-media", "notifications", "media-controls"];

/// General info first: it names the phone.
const FEATURES: [CardFeature; 7] = [
    // Tetherly's usbmux for the phone on the mirror's libusb0 driver (Apple's service cannot see
    // it then): it runs while that driver is bound for the own driver or a screen mirror session
    CardFeature { id: "csmuxd", rows: &["csmuxd"] },
    CardFeature { id: "device-status", rows: &["device-status"] },
    CardFeature { id: "notifications", rows: NOTIFICATION_ROWS },
    CardFeature { id: "clipboard", rows: &["clipboard"] },
    CardFeature { id: "files-windows", rows: &["files"] },
    CardFeature { id: "camera", rows: &["camera"] },
    CardFeature { id: "microphone", rows: &["microphone"] },
];

/// The notifications feature runs one process; the two cards pick its row.
pub(crate) fn notifications_row(c: &Cards) -> Option<&'static str> {
    match (c.notifications, c.media) {
        (true, true) => Some("notifications-media"),
        (true, false) => Some("notifications"),
        (false, true) => Some("media-controls"),
        (false, false) => None,
    }
}

/// The row a card feature should run, None to keep it stopped.
fn wanted_row(c: &Cards, feature: &str) -> Option<&'static str> {
    match feature {
        "device-status" => Some("device-status"),
        // kept through a driver switch's re-plug: a stop and start for it cost the cable 17 s
        "csmuxd" => (!cfg!(test) && crate::wired::csmuxd_wanted()).then_some("csmuxd"),
        "notifications" => notifications_row(c),
        "clipboard" => c.clipboard.then_some("clipboard"),
        "files-windows" => c.files.then_some("files"),
        "camera" => c.camera.then_some("camera"),
        "microphone" => c.microphone.then_some("microphone"),
        _ => None,
    }
}

/// Rows that should be running for these cards (general info always).
pub fn wanted_rows(c: &Cards) -> Vec<&'static str> {
    FEATURES.iter().filter_map(|f| wanted_row(c, f.id)).collect()
}

/// The cards decide these rows; the old `--background` list keeps the others.
pub fn card_row(row: &str) -> bool {
    FEATURES.iter().any(|f| f.rows.contains(&row))
}

/// The shortest gap between two starts of a row that ended on its own: the background retry.
pub const RETRY: Duration = Duration::from_secs(5);

/// What one feature needs now.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    stop: Option<&'static str>,
    start: Option<&'static str>,
    /// Look again after this long.
    retry: Option<Duration>,
}

/// `live`: the feature's row whose run is going and its state. `ended`: the wanted row's last run
/// ended on its own (exited or crashed), started `since` ago (None: not started by the cards).
fn decide(
    wanted: Option<&'static str>,
    live: Option<(&'static str, &RowState)>,
    ended: Option<Option<Duration>>,
) -> Plan {
    let mut p = Plan::default();
    if let Some((row, st)) = live {
        if Some(row) == wanted {
            return p;
        }
        // a stop already under way, or one that timed out: look again once it is through
        if matches!(st, RowState::Stopping | RowState::NotStopped) {
            p.retry = Some(RETRY);
            return p;
        }
        p.stop = Some(row);
    }
    let Some(w) = wanted else { return p };
    match ended {
        Some(Some(since)) if since < RETRY => p.retry = Some(RETRY - since),
        _ => p.start = Some(w),
    }
    p
}

fn is_live(st: &RowState) -> bool {
    matches!(st, RowState::Starting | RowState::Running | RowState::Stopping | RowState::NotStopped)
}

fn live_row(host: &Host, f: &CardFeature) -> Option<(&'static str, RowState)> {
    f.rows.iter().find_map(|r| host.status(r).ok().map(|s| s.state).filter(is_live).map(|st| (*r, st)))
}

static APPLYING: Mutex<()> = Mutex::new(());
/// When the cards last started each row.
static STARTED: Mutex<BTreeMap<&'static str, Instant>> = Mutex::new(BTreeMap::new());
/// Features the startup setup batch may still change; started after it.
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The pending background retry.
static RETRY_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Holds these features back until [`release_setup`]. Call before the first apply.
pub fn hold_setup(features: &[&str]) {
    *HELD.lock().unwrap_or_else(|e| e.into_inner()) = features.iter().map(|s| s.to_string()).collect();
}

pub fn release_setup(host: &Host) {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).clear();
    spawn_apply(host);
}

fn held(feature: &str) -> bool {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|f| f == feature)
}

/// One timer at a time: an earlier deadline replaces a later one.
fn schedule(host: &Host, after: Duration) {
    let at = Instant::now() + after;
    {
        let mut r = RETRY_AT.lock().unwrap_or_else(|e| e.into_inner());
        if r.is_some_and(|p| p <= at) {
            return;
        }
        *r = Some(at);
    }
    let host = host.clone();
    let _ = std::thread::Builder::new().name("cards-retry".into()).spawn(move || {
        std::thread::sleep(after);
        {
            let mut r = RETRY_AT.lock().unwrap_or_else(|e| e.into_inner());
            if *r != Some(at) {
                // replaced by an earlier one, which already ran or will
                return;
            }
            *r = None;
        }
        apply(&host);
    });
}

/// Brings every card feature to its card: stops a row that is off or the wrong variant, starts the
/// wanted row when the link gate allows. A row that exited or crashed restarts at most once per
/// [`RETRY`]. Serialized, and every start returns before the next look, so runs never race.
/// Blocking; run off the UI thread.
pub fn apply(host: &Host) {
    // Close is stopping every row: one started now (the link's bye changes the gates, a stopped
    // row asks for its retry) would run on into the exit
    if crate::app::shutting_down() {
        return;
    }
    let _g = APPLYING.lock().unwrap_or_else(|e| e.into_inner());
    let c = cards();
    let mut retry: Option<Duration> = None;
    let mut later = |d: Duration| retry = Some(retry.map_or(d, |r| r.min(d)));
    for f in &FEATURES {
        // setup's own probe of this feature runs: neither started nor stopped for the cards
        if crate::featuregate::probing(f.id) {
            continue;
        }
        // before setup is complete nothing runs: a row still up (a probe that ended, a bond
        // that went away) is stopped
        let wanted = wanted_row(&c, f.id).filter(|r| host.usable_row(r)).filter(|_| !crate::featuregate::setup_held(f.id));
        if host.tool_busy(f.id) {
            later(RETRY);
            continue;
        }
        let live = live_row(host, f);
        let ended = wanted.and_then(|w| {
            let st = host.status(w).ok()?.state;
            matches!(st, RowState::Exited { .. } | RowState::Crashed { .. })
                .then(|| STARTED.lock().unwrap_or_else(|e| e.into_inner()).get(w).map(Instant::elapsed))
        });
        // a gate that refuses keeps the row stopped until `features://gate` says otherwise;
        // a running row is never stopped for it (it reopens through the link)
        let startable = !held(f.id) && crate::featuregate::check(f.id).allowed;
        let p = decide(wanted, live.as_ref().map(|(r, s)| (*r, s)), ended);
        if let Some(d) = p.retry {
            later(d);
        }
        if let Some(row) = p.stop {
            let _ = host.stop(row);
            if live_row(host, f).is_some() {
                later(RETRY);
                continue;
            }
        }
        // Close may have begun since this run started
        let Some(row) = p.start.filter(|_| startable && !crate::app::shutting_down()) else { continue };
        STARTED.lock().unwrap_or_else(|e| e.into_inner()).insert(row, Instant::now());
        if let Err(e) = host.start(row) {
            eprintln!("card {row}: {e}");
            later(RETRY);
        }
    }
    drop(_g);
    if let Some(d) = retry {
        schedule(host, d);
    }
}

pub fn spawn_apply(host: &Host) {
    let host = host.clone();
    let _ = std::thread::Builder::new().name("cards-apply".into()).spawn(move || apply(&host));
}

/// From the gate watcher: a link came or went.
pub fn on_gates(app: &App) {
    if let Some(host) = app.host() {
        spawn_apply(&host);
    }
}

/// From the host's sink: a row changed state. A card row that ended gets the background retry;
/// nothing runs on the caller's thread (the host may hold its locks).
pub fn on_state(app: &App, row: &str, state: &RowState) {
    if !card_row(row) || is_live(state) {
        return;
    }
    if let Some(host) = app.host() {
        schedule(&host, RETRY);
    }
}

pub fn cards_get() -> Cards {
    cards()
}

pub async fn cards_set(app: App, host: Host, card: String, on: bool) -> Result<Cards, String> {
    let mut c = cards();
    match card.as_str() {
        "notifications" => c.notifications = on,
        "media" => c.media = on,
        "clipboard" => c.clipboard = on,
        "files" => c.files = on,
        "camera" => c.camera = on,
        "microphone" => c.microphone = on,
        "speaker" => c.speaker = on,
        _ => return Err(format!("unknown card {card}")),
    }
    save_cards(&c)?;
    let _ = app.emit("ui://cards", &c);
    // its routes belong to three features (`crate::speakerpolicy`), not one card row
    if card == "speaker" {
        crate::speakerpolicy::spawn_apply(&app);
    }
    crate::rt::spawn_blocking(move || apply(&host)).await.map_err(|e| e.to_string())?;
    Ok(c)
}

/// "Don't show again" on a card's help popup: kept in `cards.json` with the cards, for that card only.
pub fn card_help_hide(app: &App, card: &str) -> Result<Cards, String> {
    let mut c = cards();
    if c.help_hidden.insert(card.to_string()) {
        save_cards(&c)?;
        let _ = app.emit("ui://cards", &c);
    }
    Ok(c)
}

// phone identity

/// The phone named in the main window's status bar. `name` and the models stick from the last
/// snapshot that had them (Wi-Fi gives none) and survive restarts; `connected` is live.
///
/// `name` is the one set in Settings > General > About > Name. iOS 16+ hands apps (and so the
/// app's own GATT name) a generic "iPhone", so a generic name never replaces a real one. Real
/// names come from lockdown `DeviceName` over the cable, from the phone's GAP Device Name
/// (0x2A00) read live over Bluetooth LE (`gapName` in the snapshot; iOS serves the user-assigned
/// name there, checked on a test phone), and from the paired classic record. Never from
/// Windows' name for the LE record: that can be junk (a test phone's was once "4"), and
/// Windows' classic record name can stay a stale "iPhone" (it is only a fallback).
/// `display` is what every window shows (see [`display_name`]): the real name, else one cached
/// for this phone, else the model's marketing name, else "iPhone".
///
/// Whichever real name arrives first wins and a later real one replaces it. Names are also kept
/// per phone in `names`, keyed `udid:<UniqueDeviceID>` and `bt:<BR/EDR address>` (both point at
/// the same name once the cable gave both), so either path finds the phone's name, and the last
/// one shows at launch with no link up. `pair_remove_iphone` clears it all (`forget_identity`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub name: Option<String>,
    pub model: Option<String>,
    pub model_number: Option<String>,
    /// The current phone's lockdown UDID and BR/EDR address (`00:11:22:33:44:55`), once known.
    #[serde(default)]
    pub udid: Option<String>,
    #[serde(default)]
    pub bt_address: Option<String>,
    #[serde(default)]
    pub names: BTreeMap<String, String>,
    #[serde(skip_deserializing)]
    pub connected: bool,
    #[serde(skip_deserializing)]
    pub display: String,
}

fn udid_key(u: &str) -> String {
    format!("udid:{}", u.trim().to_ascii_uppercase())
}

fn bt_key(a: &str) -> String {
    format!("bt:{a}")
}

/// `001122334455`, `00-11-...` or `00:11:...` as `00:11:22:33:44:55`; None if not 6 bytes.
fn norm_bt(a: &str) -> Option<String> {
    let hex: String = a.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_ascii_lowercase();
    (hex.len() == 12 && hex != "000000000000").then(|| hex.as_bytes().chunks(2).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(":"))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn bt_text(addr: u64) -> String {
    let b = addr.to_be_bytes();
    format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", b[2], b[3], b[4], b[5], b[6], b[7])
}

impl Identity {
    fn keys(&self) -> Vec<String> {
        self.udid.iter().map(|u| udid_key(u)).chain(self.bt_address.iter().map(|a| bt_key(a))).collect()
    }

    /// The current phone's name, kept under each of its keys.
    fn set_name(&mut self, n: &str) {
        let n = n.trim().to_string();
        for k in self.keys() {
            self.names.insert(k, n.clone());
        }
        self.name = Some(n);
    }

    /// A name cached under one of the current phone's keys.
    fn cached_name(&self) -> Option<String> {
        self.keys().iter().find_map(|k| self.names.get(k).filter(|n| !generic_name(n)).cloned())
    }

    /// Drops generic names an older build kept (a junk LE name like "4" among them): a real one
    /// (the classic record's, or the cable's) takes their place when it is read next.
    fn drop_generic(&mut self) -> bool {
        let before = self.names.len();
        self.names.retain(|_, n| !generic_name(n));
        let mut changed = self.names.len() != before;
        if self.name.as_deref().is_some_and(generic_name) {
            self.name = self.cached_name();
            changed = true;
        }
        changed
    }
}

static IDENTITY: Mutex<Option<Identity>> = Mutex::new(None);

fn with_identity<T>(f: impl FnOnce(&mut Identity) -> T) -> T {
    let mut g = IDENTITY.lock().unwrap_or_else(|e| e.into_inner());
    let id = g.get_or_insert_with(|| {
        let mut id: Identity =
            std::fs::read_to_string(app_data("identity.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        // a generic name cached by an older build: gone from the file too
        if id.drop_generic() {
            save_identity(&shown(&id));
        }
        id
    });
    f(id)
}

/// A copy for the page, with `display` filled in.
fn shown(id: &Identity) -> Identity {
    Identity { display: display_name(id), ..id.clone() }
}

/// What iOS reports when the app is not allowed the user-assigned name, or a name too short or
/// bare to be one a user set (an iPhone's LE record can carry a junk GAP name like "4").
fn generic_name(n: &str) -> bool {
    let n = n.trim().to_ascii_lowercase();
    n.chars().count() <= 2 || n.chars().all(|c| c.is_ascii_digit()) || ["iphone", "ipad", "ipod", "ipod touch", "apple device"].contains(&n.as_str())
}

/// The real name a snapshot carries: lockdown's `DeviceName` over the cable first, else the GAP
/// Device Name read live from the phone over Bluetooth LE (`gapName`). Never the snapshot's
/// Bluetooth `name`: that falls back to Windows' LE record name (see [`Identity`]).
fn snapshot_name(snap: &serde_json::Value) -> Option<String> {
    let real = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).map(str::trim).filter(|n| !generic_name(n)).map(str::to_string);
    let from = snap.get("sources").and_then(|s| s.get("name")).and_then(|v| v.as_str());
    let cable = if from == Some(tetherly_ios::FROM_BLUETOOTH) { None } else { real(snap.get("name")) };
    cable.or_else(|| real(snap.get("gapName")))
}

/// The one name every window shows for the phone. A real name (lockdown's `DeviceName`, the GAP
/// Device Name or the classic record's) always wins, live or cached; the model's marketing name ("iPhone 14 Plus")
/// only when no real name was ever learned; a bare "iPhone" only when not even the model is known.
fn display_name(id: &Identity) -> String {
    if let Some(n) = id.name.as_deref().filter(|n| !generic_name(n)).map(str::to_string).or_else(|| id.cached_name()) {
        return n;
    }
    [&id.model, &id.model_number]
        .into_iter()
        .flatten()
        .find_map(|m| mirror_window::outline::lookup(m))
        .map(|m| m.name.to_string())
        .unwrap_or_else(|| "iPhone".to_string())
}

/// The phone's name as every window shows it (the status bar's `display`).
pub fn phone_name() -> String {
    with_identity(|id| display_name(id))
}

/// Setup paired (or found) the phone's classic record at `addr`: it is this phone's, so its name
/// is read from it now (Windows names a classic record with the user-assigned name), and on every
/// later run, connected or not.
pub fn learn_classic_address(addr: u64) {
    let a = bt_text(addr);
    let changed = with_identity(|id| learn_address(id, &a).then(|| shown(id)));
    if let Some(now) = changed {
        save_identity(&now);
        // the name cached for this address shows at once, not at the next general info
        if let Some(app) = crate::pairflow::app_handle() {
            let _ = app.emit("ui://identity", &now);
        }
    }
    *CLASSIC_TRIED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Returns true when the address is new. Another phone's address starts from that phone's cache.
fn learn_address(id: &mut Identity, addr: &str) -> bool {
    if id.bt_address.as_deref() == Some(addr) {
        return false;
    }
    if id.bt_address.is_some() {
        *id = Identity { names: std::mem::take(&mut id.names), ..Identity::default() };
    }
    id.bt_address = Some(addr.to_string());
    match id.cached_name() {
        Some(n) => id.set_name(&n),
        None => {
            if let Some(n) = id.name.clone().filter(|n| !generic_name(n)) {
                id.set_name(&n);
            }
        }
    }
    true
}

/// The current phone as `identity.json` knows it, for removing its Bluetooth records: its classic
/// address and its real names (the current one and those cached under its own keys).
pub fn known_phone() -> bluetooth::bond::KnownPhone {
    with_identity(|id| known_phone_of(id))
}

/// The current phone's classic address from `identity.json`, for the auth guard.
pub fn phone_bt_address() -> Option<u64> {
    known_phone().classic.first().copied()
}

fn known_phone_of(id: &Identity) -> bluetooth::bond::KnownPhone {
    let classic = id.bt_address.as_deref().and_then(norm_bt).and_then(|a| u64::from_str_radix(&a.replace(':', ""), 16).ok()).into_iter().collect();
    let mut names: Vec<String> = id.name.iter().chain(id.keys().iter().filter_map(|k| id.names.get(k))).map(|n| n.trim().to_string()).filter(|n| !generic_name(n)).collect();
    names.dedup();
    bluetooth::bond::KnownPhone { classic, names }
}

/// From the paired classic records that are phones (address, Windows' name for it, connected):
/// the phone's own record when its address is known (from the cable or an earlier pick), else
/// the one connected now with a real name. A record that is only paired may be an earlier iPhone
/// (re-pairing leaves Windows' pairings). The name Windows keeps for a classic record is the one
/// the phone answered the remote name request with: the user-assigned name.
fn pick_classic(phones: &[(String, String, bool)], known: Option<&str>) -> Option<(String, String)> {
    let real = |n: &str| !generic_name(n);
    if let Some(k) = known {
        return phones.iter().find(|(a, n, _)| a == k && real(n)).map(|(a, n, _)| (a.clone(), n.trim().to_string()));
    }
    match phones.iter().filter(|(_, n, c)| *c && real(n)).collect::<Vec<_>>().as_slice() {
        [(a, n, _)] => Some((a.clone(), n.trim().to_string())),
        _ => None,
    }
}

/// Folds a classic pick in. Returns true when something changed.
fn fold_classic(id: &mut Identity, addr: &str, name: &str) -> bool {
    if generic_name(name) || id.bt_address.as_deref().is_some_and(|a| a != addr) {
        return false;
    }
    let before = id.clone();
    id.bt_address = Some(addr.to_string());
    id.set_name(name);
    *id != before
}

static CLASSIC_TRIED: Mutex<Option<Instant>> = Mutex::new(None);

/// How often the classic record's name is read: soon while no real name is known (a record
/// bridged from the LE pairing is named "iPhone" until Windows asks the phone for its name),
/// once a minute after.
fn classic_every(named: bool) -> Duration {
    Duration::from_secs(if named { 60 } else { 10 })
}

/// When a snapshot last carried a live real name (lockdown's or the GAP Device Name).
static LIVE_NAME: Mutex<Option<Instant>> = Mutex::new(None);

/// A live name heard this recently outranks Windows' classic record name, which is cached and can
/// be stale (a renamed phone's record keeps the old name until Windows asks it again).
const LIVE_NAME_HOLDS: Duration = Duration::from_secs(30);

fn classic_wanted(live: Option<Instant>, now: Instant) -> bool {
    live.is_none_or(|t| now.saturating_duration_since(t) >= LIVE_NAME_HOLDS)
}

/// The fallback while no live name is heard: reads the phone's classic record name from Windows,
/// off the caller's thread.
fn name_from_classic(app: &App) {
    if !classic_wanted(*LIVE_NAME.lock().unwrap_or_else(|e| e.into_inner()), Instant::now()) {
        return;
    }
    let named = with_identity(|id| id.name.as_deref().is_some_and(|n| !generic_name(n)));
    {
        let mut t = CLASSIC_TRIED.lock().unwrap_or_else(|e| e.into_inner());
        if t.is_some_and(|t| t.elapsed() < classic_every(named)) {
            return;
        }
        *t = Some(Instant::now());
    }
    #[cfg(windows)]
    {
        let app = app.clone();
        let _ = std::thread::Builder::new().name("phone-name".into()).spawn(move || {
            let phones: Vec<_> = bluetooth::classic::paired_phones().into_iter().map(|s| (bt_text(s.addr), s.name, s.connected)).collect();
            let known = with_identity(|id| id.bt_address.clone());
            let Some((addr, n)) = pick_classic(&phones, known.as_deref()) else { return };
            let now = with_identity(|id| fold_classic(id, &addr, &n).then(|| shown(id)));
            if let Some(now) = now {
                save_identity(&now);
                let _ = app.emit("ui://identity", &now);
            }
        });
    }
    #[cfg(not(windows))]
    let _ = app;
}

fn save_identity(id: &Identity) {
    if let Ok(t) = serde_json::to_string_pretty(id) {
        let _ = write_atomic(&app_data("identity.json"), &t);
    }
}

/// The phone's model (ProductType) from the last general info that had it, kept across restarts.
pub fn known_model() -> Option<String> {
    with_identity(|id| id.model.clone())
}

/// Folds a general info `status` snapshot in. Returns (changed, names changed).
fn fold(id: &mut Identity, snap: &serde_json::Value) -> (bool, bool) {
    let before = id.clone();
    let text = |v: &serde_json::Value, k: &str| v.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    // the cable's lockdown values name the phone for sure: another phone starts from its own cache
    let info = snap.get("info").unwrap_or(&serde_json::Value::Null);
    let udid = text(info, "uniqueDeviceId");
    let bt = text(info, "bluetoothAddress").and_then(|a| norm_bt(&a));
    let other = |mine: &Option<String>, now: &Option<String>| matches!((mine, now), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b));
    if other(&id.udid, &udid) || other(&id.bt_address, &bt) {
        id.udid = None;
        id.bt_address = None;
        id.name = None;
        id.model = None;
        id.model_number = None;
    }
    if udid.is_some() {
        id.udid = udid;
    }
    if bt.is_some() {
        id.bt_address = bt;
    }
    match snapshot_name(snap) {
        Some(v) => id.set_name(&v),
        None => {
            if let Some(n) = id.cached_name() {
                id.name = Some(n);
            }
            // a name known before a key: kept under the key too
            if let Some(n) = id.name.clone() {
                id.set_name(&n);
            }
        }
    }
    if let Some(v) = text(snap, "model") {
        id.model = Some(v);
    }
    if let Some(v) = text(snap, "modelNumber") {
        id.model_number = Some(v);
    }
    id.connected = snap.get("connected").and_then(|v| v.as_bool()).unwrap_or(false);
    let names = Identity { connected: false, ..id.clone() } != Identity { connected: false, ..before.clone() };
    (*id != before, names)
}

/// Feeds the user-assigned name to the status bar from setup on: the GAP Device Name read over LE
/// after pairing and on every reconnect, and the install step's lockdown `DeviceName` reads.
/// Call once at start.
pub fn watch_live_name(app: &App) {
    // the install step's lockdown reads, before general info runs
    let cable = app.clone();
    sideload::devices::on_name(move |udid, name| learn_cable_name(Some(&cable), Some(udid), name));
    let app = app.clone();
    bluetooth::ancs::ams_gatt::on_live_name(move |name| {
        if generic_name(&name) {
            return;
        }
        *LIVE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let now = with_identity(|id| {
            (id.name.as_deref() != Some(name.trim())).then(|| {
                id.set_name(&name);
                shown(id)
            })
        });
        if let Some(now) = now {
            save_identity(&now);
            let _ = app.emit("ui://identity", &now);
        }
    });
}

/// lockdown's `DeviceName` (and `UniqueDeviceID` when read) from any cable read, including those
/// before general info runs. Folded in like a cable snapshot, so the cached name and this one meet
/// under the phone's UDID.
pub fn learn_cable_name(app: Option<&App>, udid: Option<&str>, name: &str) {
    let real = !generic_name(name);
    if !real && udid.is_none() {
        return;
    }
    if real {
        *LIVE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }
    let now = with_identity(|id| {
        let snap = cable_snapshot(id.connected, udid, name);
        let (changed, names) = fold(id, &snap);
        (changed || names).then(|| shown(id))
    });
    if let Some(now) = now {
        save_identity(&now);
        if let Some(app) = app.cloned().or_else(crate::pairflow::app_handle) {
            let _ = app.emit("ui://identity", &now);
        }
    }
}

/// A lockdown read as the snapshot [`fold`] takes; `connected` stays what it was.
fn cable_snapshot(connected: bool, udid: Option<&str>, name: &str) -> serde_json::Value {
    serde_json::json!({
        "connected": connected,
        "name": name.trim(),
        "sources": {"name": "lockdown"},
        "info": {"uniqueDeviceId": udid},
    })
}

/// From the host's sink: general info's `status` event. Emits `ui://identity` on change.
pub fn on_status(app: &App, json: &str) {
    let Ok(snap) = serde_json::from_str::<serde_json::Value>(json) else { return };
    if snapshot_name(&snap).is_some() {
        *LIVE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }
    let (changed, names, now) = with_identity(|id| {
        let (c, n) = fold(id, &snap);
        (c, n, shown(id))
    });
    if names {
        save_identity(&now);
    }
    if changed {
        let _ = app.emit("ui://identity", &now);
    }
    // connected, or no real name yet: the classic record's name (read at most once a minute, and
    // not while a live name is heard)
    if now.connected || with_identity(|id| id.name.is_none()) {
        name_from_classic(app);
    }
}

/// The phone was removed from this PC: its name and model go (memory and `identity.json`), and
/// the main window hears `ui://identity` with nothing.
pub fn forget_identity(app: &App) {
    // the names learned per hardware key (UDID, classic address) stay: they never change with a
    // pairing, so the same iPhone set up again shows its real name the moment its address is
    // known, not "iPhone" until a live read. A live read still replaces a stale one.
    let now = with_identity(|id| {
        forget(id);
        shown(id)
    });
    *CLASSIC_TRIED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LIVE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    save_identity(&now);
    let _ = app.emit("ui://identity", &now);
}

/// Drops the current phone (name, model, its keys) and keeps every phone's names under their
/// hardware keys: the same phone met again by UDID or classic address shows its name at once.
fn forget(id: &mut Identity) {
    *id = Identity { names: std::mem::take(&mut id.names), ..Identity::default() };
}

/// The clean re-pair: what was read from the phone's Bluetooth records goes (when the classic
/// record's name was last read, and when a live name was last heard), so the new pairing's names
/// are read afresh. The classic address stays: it is the phone's hardware address (lockdown's
/// `BluetoothAddress` over the cable), the same after any pairing, and the auth guard answers the
/// new pairing's classic half on it.
pub fn forget_bluetooth_identity() {
    *CLASSIC_TRIED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LIVE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Also when general info is not running: `connected` is then false.
pub fn phone_identity(host: &Host) -> Identity {
    let running = host.status("device-status").is_ok_and(|s| s.state == RowState::Running);
    with_identity(|id| {
        if !running {
            id.connected = false;
        }
        shown(id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_rows_follow_both_cards() {
        let mut c = Cards::default();
        assert_eq!(notifications_row(&c), Some("notifications-media"));
        c.media = false;
        assert_eq!(notifications_row(&c), Some("notifications"));
        c.notifications = false;
        assert_eq!(notifications_row(&c), None);
        c.media = true;
        assert_eq!(notifications_row(&c), Some("media-controls"));
        assert!(wanted_rows(&c).contains(&"device-status"));
    }

    #[test]
    fn help_hidden_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("tetherly-cards-test-{}", std::process::id()));
        let p = dir.join("cards.json");
        // a cards.json from before the field reads as nothing hidden
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, r#"{"notifications":false,"speaker":true}"#).unwrap();
        let mut c = read_cards(&p);
        assert!(c.help_hidden.is_empty() && !c.notifications && c.speaker);
        c.help_hidden.insert("clipboard".into());
        write_cards(&p, &c).unwrap();
        let back = read_cards(&p);
        assert_eq!(back, c);
        assert!(back.help_hidden.contains("clipboard") && !back.help_hidden.contains("files"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn card_rows_match_the_registry() {
        let specs: Vec<_> = crate::features::registry().iter().map(|f| f.spec()).collect();
        for f in &FEATURES {
            let s = specs.iter().find(|s| s.id == f.id).unwrap_or_else(|| panic!("{} not registered", f.id));
            let rows: Vec<_> = s.rows().iter().map(|v| v.id).collect();
            assert_eq!(rows, f.rows, "{}", f.id);
        }
        assert!(card_row("files") && card_row("media-controls") && card_row("device-status"));
        assert!(!card_row("airplay") && !card_row("files-windows"));
    }

    #[test]
    fn decide_keeps_starts_and_stops() {
        let run = RowState::Running;
        assert_eq!(decide(Some("clipboard"), Some(("clipboard", &run)), None), Plan::default());
        assert_eq!(decide(Some("clipboard"), None, None), Plan { start: Some("clipboard"), ..Plan::default() });
        assert_eq!(decide(None, Some(("clipboard", &run)), None), Plan { stop: Some("clipboard"), ..Plan::default() });
        assert_eq!(decide(None, None, None), Plan::default());
        // a start in flight counts as running
        assert_eq!(decide(Some("files"), Some(("files", &RowState::Starting)), None), Plan::default());
    }

    #[test]
    fn switching_variants_stops_one_then_starts_the_other() {
        let p = decide(Some("notifications"), Some(("notifications-media", &RowState::Running)), None);
        assert_eq!(p, Plan { stop: Some("notifications-media"), start: Some("notifications"), retry: None });
        // while the old variant is still stopping, wait
        let p = decide(Some("notifications"), Some(("notifications-media", &RowState::Stopping)), None);
        assert_eq!(p, Plan { retry: Some(RETRY), ..Plan::default() });
        let p = decide(Some("notifications"), Some(("notifications-media", &RowState::NotStopped)), None);
        assert_eq!(p.start, None);
    }

    #[test]
    fn a_row_that_ended_restarts_at_most_every_five_seconds() {
        let p = decide(Some("clipboard"), None, Some(Some(Duration::from_secs(1))));
        assert_eq!(p, Plan { retry: Some(Duration::from_secs(4)), ..Plan::default() });
        let p = decide(Some("clipboard"), None, Some(Some(Duration::from_secs(6))));
        assert_eq!(p.start, Some("clipboard"));
        // ended, never started by the cards (the old UI): start now
        assert_eq!(decide(Some("clipboard"), None, Some(None)).start, Some("clipboard"));
    }

    #[test]
    fn identity_sticks_names_and_follows_connected() {
        let mut id = Identity::default();
        let cable = serde_json::json!({"connected": true, "name": "Sam's iPhone", "model": "iPhone15,2", "modelNumber": "MQ4X3"});
        assert_eq!(fold(&mut id, &cable), (true, true));
        assert_eq!(fold(&mut id, &cable), (false, false));
        // Wi-Fi: no names in the snapshot, the last ones stay
        let wifi = serde_json::json!({"connected": true, "via": "wifi", "name": null});
        assert_eq!(fold(&mut id, &wifi), (false, false));
        assert_eq!(id.name.as_deref(), Some("Sam's iPhone"));
        assert_eq!(fold(&mut id, &serde_json::json!({"connected": false})), (true, false));
        assert!(!id.connected);
        let j = serde_json::to_value(&id).unwrap();
        assert_eq!(j["modelNumber"], "MQ4X3");
        assert_eq!(j["connected"], false);
    }

    #[test]
    fn a_generic_name_never_replaces_the_real_one() {
        let mut id = Identity::default();
        let ble = serde_json::json!({"connected": true, "name": "iPhone", "model": "iPhone15,2"});
        fold(&mut id, &ble);
        assert_eq!(id.name, None);
        // no real name yet: the model's marketing name, not plain "iPhone"
        assert_eq!(shown(&id).display, "iPhone 14 Pro");
        fold(&mut id, &serde_json::json!({"connected": true, "name": "Sam's iPhone"}));
        fold(&mut id, &ble);
        assert_eq!(shown(&id).display, "Sam's iPhone");
        assert_eq!(display_name(&Identity::default()), "iPhone");
    }

    #[test]
    fn no_name_from_bluetooth_le_and_junk_names_are_generic() {
        for n in ["4", "ab", "12345", " 7 ", "", "iPhone"] {
            assert!(generic_name(n), "{n:?}");
        }
        for n in ["iPhone-sim", "Sam's iPhone", "Kim"] {
            assert!(!generic_name(n), "{n:?}");
        }
        let mut id = Identity::default();
        fold(&mut id, &serde_json::json!({"connected": true, "name": "iPhone-sim", "sources": {"name": "lockdown"}}));
        assert_eq!(id.name.as_deref(), Some("iPhone-sim"));
        // over Bluetooth LE the name is the GAP name or Windows' LE record name: never taken,
        // junk or not
        for n in ["4", "Old Name"] {
            fold(&mut id, &serde_json::json!({"connected": true, "via": "bluetooth", "name": n, "sources": {"name": "bluetooth"}}));
            assert_eq!(id.name.as_deref(), Some("iPhone-sim"), "{n}");
        }
        assert!(!fold_classic(&mut id, "f8:00:00:00:00:01", "4"), "a junk classic name changes nothing");
    }

    #[test]
    fn a_stored_junk_name_is_dropped_at_load_and_the_classic_name_replaces_it() {
        // an identity.json after the LE record's "4" got in
        let t = r#"{"name":"4","model":"iPhone14,8","modelNumber":"MQ3W3LL/A","udid":"00008110-0000000000000001","btAddress":"f8:00:00:00:00:01",
            "names":{"bt:f8:00:00:00:00:01":"4","udid:00008110-0000000000000001":"4"},"connected":true,"display":"4"}"#;
        let mut id: Identity = serde_json::from_str(t).unwrap();
        assert!(id.drop_generic());
        assert_eq!(id.name, None);
        assert!(id.names.is_empty());
        assert_eq!(shown(&id).display, "iPhone 14 Plus", "the model until a real name is read");
        assert!(fold_classic(&mut id, "f8:00:00:00:00:01", "iPhone-sim"));
        assert_eq!(shown(&id).display, "iPhone-sim");
        assert_eq!(id.names.get("udid:00008110-0000000000000001").map(String::as_str), Some("iPhone-sim"));
        // a real name kept under a key comes back at load
        let mut id: Identity = serde_json::from_str(r#"{"name":"4","btAddress":"f8:00:00:00:00:01","names":{"bt:f8:00:00:00:00:01":"iPhone-sim"}}"#).unwrap();
        assert!(id.drop_generic());
        assert_eq!(id.name.as_deref(), Some("iPhone-sim"));
        assert!(!id.drop_generic(), "nothing more to drop");
    }

    #[test]
    fn the_known_phone_carries_identity_s_classic_address_and_real_names() {
        let id: Identity = serde_json::from_str(r#"{"name":"4","btAddress":"f8:00:00:00:00:01","names":{"bt:f8:00:00:00:00:01":"iPhone-sim"}}"#).unwrap();
        let k = known_phone_of(&id);
        assert_eq!(k.classic, vec![0xf80000000001]);
        assert_eq!(k.names, vec!["iPhone-sim".to_string()], "the junk LE name never matches a record");
        assert_eq!(known_phone_of(&Identity::default()), bluetooth::bond::KnownPhone::default());
    }

    #[test]
    fn classic_name_from_the_known_address_else_the_connected_phone() {
        let s = |a: &str, n: &str, c: bool| (a.to_string(), n.to_string(), c);
        let name = |p: Option<(String, String)>| p.map(|(_, n)| n);
        let list = [s("aa", "Old iPhone", false), s("bb", "Sam's iPhone", true)];
        assert_eq!(name(pick_classic(&list, None)).as_deref(), Some("Sam's iPhone"));
        assert_eq!(name(pick_classic(&list, Some("aa"))).as_deref(), Some("Old iPhone"));
        assert_eq!(pick_classic(&[s("aa", "Old iPhone", false)], None), None);
        assert_eq!(pick_classic(&[s("aa", "iPhone", true)], None), None);
        assert_eq!(pick_classic(&[s("aa", "A", true), s("bb", "B", true)], None), None);
        assert_eq!(bt_text(0xF80000000001), "f8:00:00:00:00:01");
        assert_eq!(norm_bt("F8:00:00:00:00:01").as_deref(), Some("f8:00:00:00:00:01"));
    }

    #[test]
    fn display_name_order_real_then_cached_then_model_then_iphone() {
        let mut id = Identity::default();
        assert_eq!(display_name(&id), "iPhone", "nothing known: the last resort");
        id.model = Some("iPhone14,8".into());
        assert_eq!(display_name(&id), "iPhone 14 Plus", "no real name ever learned: the model");
        id.bt_address = Some("f8:00:00:00:00:01".into());
        id.names.insert("bt:f8:00:00:00:00:01".into(), "iPhone-sim".into());
        assert_eq!(display_name(&id), "iPhone-sim", "a cached real name beats the model");
        id.name = Some("iPhone".into());
        assert_eq!(display_name(&id), "iPhone-sim", "and a generic one");
        id.name = Some("Renamed".into());
        assert_eq!(display_name(&id), "Renamed", "the live real name first");
    }

    #[test]
    fn the_bluetooth_name_is_cached_and_shown_on_wifi_and_after_a_restart() {
        // an identity.json after setup over Bluetooth: the model from the LE record only
        let mut id: Identity = serde_json::from_str(r#"{"name":null,"model":"iPhone14,8","modelNumber":null,"udid":null,"btAddress":null,"names":{},"connected":true,"display":"iPhone 14 Plus"}"#).unwrap();
        assert_eq!(shown(&id).display, "iPhone 14 Plus");
        // setup's classic step names the record; Windows still calls it "iPhone"
        assert!(learn_address(&mut id, "f8:00:00:00:00:01"));
        assert!(!learn_address(&mut id, "f8:00:00:00:00:01"), "same address: nothing new");
        assert_eq!(pick_classic(&[("f8:00:00:00:00:01".into(), "iPhone".into(), true)], id.bt_address.as_deref()), None);
        // then the remote name arrives, connected or not
        let (a, n) = pick_classic(&[("f8:00:00:00:00:01".into(), "iPhone-sim".into(), false)], id.bt_address.as_deref()).unwrap();
        assert!(fold_classic(&mut id, &a, &n));
        assert_eq!(id.names.get("bt:f8:00:00:00:00:01").map(String::as_str), Some("iPhone-sim"));
        // Wi-Fi gives no name, and Bluetooth LE's never counts
        fold(&mut id, &serde_json::json!({"connected": true, "via": "wifi"}));
        fold(&mut id, &serde_json::json!({"connected": true, "via": "bluetooth", "name": "iPhone", "model": "iPhone14,8", "sources": {"name": "bluetooth"}}));
        assert_eq!(shown(&id).display, "iPhone-sim");
        let back: Identity = serde_json::from_str(&serde_json::to_string(&shown(&id)).unwrap()).unwrap();
        assert_eq!(display_name(&back), "iPhone-sim");
        // a name lost from `name` comes back from the cache
        let mut lost = back.clone();
        lost.name = None;
        assert_eq!(display_name(&lost), "iPhone-sim");
    }

    #[test]
    fn a_new_classic_address_starts_from_that_phone_s_cache() {
        let mut id = Identity::default();
        fold(&mut id, &serde_json::json!({"connected": true, "name": "Sam's iPhone", "model": "iPhone15,2", "info": {"bluetoothAddress": "aa:aa:aa:aa:aa:aa"}}));
        assert!(learn_address(&mut id, "bb:bb:bb:bb:bb:bb"));
        assert_eq!(id.name, None, "another phone is not Sam's");
        assert_eq!(id.model, None);
        assert_eq!(display_name(&id), "iPhone");
        assert!(learn_address(&mut id, "aa:aa:aa:aa:aa:aa"));
        assert_eq!(display_name(&id), "Sam's iPhone", "back to Sam's: its cached name");
        // a real name known before any address is kept under the address
        let mut id = Identity { name: Some("Kim".into()), ..Identity::default() };
        learn_address(&mut id, "cc:cc:cc:cc:cc:cc");
        assert_eq!(id.names.get("bt:cc:cc:cc:cc:cc:cc").map(String::as_str), Some("Kim"));
    }

    #[test]
    fn the_gap_name_names_the_phone_over_bluetooth() {
        // an identity.json: classic address known, Windows' records both say "iPhone"
        let mut id: Identity = serde_json::from_str(r#"{"name":null,"model":"iPhone14,8","btAddress":"f8:00:00:00:00:01","names":{}}"#).unwrap();
        assert_eq!(shown(&id).display, "iPhone 14 Plus");
        // Bluetooth only: `name` is Windows' LE record name, `gapName` the phone's own answer
        let ble = serde_json::json!({"connected": true, "via": "bluetooth", "name": "iPhone", "gapName": "iPhone-sim", "model": "iPhone14,8", "sources": {"name": "bluetooth"}});
        assert_eq!(snapshot_name(&ble).as_deref(), Some("iPhone-sim"));
        assert_eq!(fold(&mut id, &ble), (true, true));
        assert_eq!(shown(&id).display, "iPhone-sim");
        assert_eq!(id.names.get("bt:f8:00:00:00:00:01").map(String::as_str), Some("iPhone-sim"));
        assert_eq!(fold(&mut id, &ble), (false, false), "the same name again saves nothing");
        // the data link on Wi-Fi with LE still up: the GAP name still comes
        let wifi = serde_json::json!({"connected": true, "via": "wifi", "gapName": "Renamed"});
        fold(&mut id, &wifi);
        assert_eq!(id.name.as_deref(), Some("Renamed"));
        // a generic or junk GAP name never counts
        for n in ["iPhone", "4", ""] {
            fold(&mut id, &serde_json::json!({"connected": true, "via": "bluetooth", "gapName": n}));
            assert_eq!(id.name.as_deref(), Some("Renamed"), "{n:?}");
        }
        // the cable's DeviceName wins over the GAP name in the same snapshot
        let both = serde_json::json!({"connected": true, "via": "usb", "name": "Cable Name", "gapName": "Renamed", "sources": {"name": "lockdown"}});
        assert_eq!(snapshot_name(&both).as_deref(), Some("Cable Name"));
        // a generic cable name falls back to the GAP name
        let generic = serde_json::json!({"connected": true, "name": "iPhone", "gapName": "Renamed", "sources": {"name": "lockdown"}});
        assert_eq!(snapshot_name(&generic).as_deref(), Some("Renamed"));
    }

    #[test]
    fn pair_a_new_iphone_keeps_the_same_phones_name() {
        // the owner's case: named "iPhone-sim" over the cable and the classic record
        let udid = "00008110-0000000000000001";
        let mut id = Identity::default();
        fold(&mut id, &cable_snapshot(true, Some(udid), "iPhone-sim"));
        learn_address(&mut id, "f8:7d:76:ae:40:6b");
        assert_eq!(shown(&id).display, "iPhone-sim");
        // "Pair a New iPhone": the current phone goes, its names stay
        forget(&mut id);
        assert_eq!(id.name, None);
        assert_eq!(id.names.get(&udid_key(udid)).map(String::as_str), Some("iPhone-sim"));
        assert_eq!(id.names.get("bt:f8:7d:76:ae:40:6b").map(String::as_str), Some("iPhone-sim"));
        // the re-pair's bond is named "iPhone" by Windows: never shown over the cached name, and
        // the first key heard brings the name back, whichever path names the phone first
        let mut by_cable = id.clone();
        fold(&mut by_cable, &cable_snapshot(false, Some(udid), "iPhone"));
        assert_eq!(shown(&by_cable).display, "iPhone-sim", "the install step's lockdown read, generic name");
        let mut by_classic = id.clone();
        assert!(learn_address(&mut by_classic, "f8:7d:76:ae:40:6b"));
        assert_eq!(shown(&by_classic).display, "iPhone-sim");
        // another phone on the cable starts from its own name, not this one's
        let mut other = id.clone();
        fold(&mut other, &cable_snapshot(false, Some("00008110-0000000000000002"), "Work Phone"));
        assert_eq!(shown(&other).display, "Work Phone");
        assert_eq!(other.names.get(&udid_key(udid)).map(String::as_str), Some("iPhone-sim"));
    }

    #[test]
    fn a_cable_read_names_the_phone_before_setup_is_complete() {
        let mut id = Identity::default();
        assert_eq!(shown(&id).display, "iPhone");
        // the sideload device check: DeviceName and UDID, no general info yet
        let (changed, names) = fold(&mut id, &cable_snapshot(false, Some("00008110-0000000000000001"), "iPhone-sim"));
        assert!(changed && names);
        assert_eq!(shown(&id).display, "iPhone-sim");
        assert!(!id.connected, "a cable read says nothing about the data link");
        // a later Bluetooth snapshot with only Windows' "iPhone" keeps it
        fold(&mut id, &serde_json::json!({"connected": true, "via": "bluetooth", "name": "iPhone", "sources": {"name": "bluetooth"}}));
        assert_eq!(shown(&id).display, "iPhone-sim");
    }

    #[test]
    fn a_live_name_holds_off_the_cached_classic_name() {
        let t0 = Instant::now();
        assert!(classic_wanted(None, t0), "no live name: the classic record is read");
        assert!(!classic_wanted(Some(t0), t0 + Duration::from_secs(5)));
        assert!(classic_wanted(Some(t0), t0 + LIVE_NAME_HOLDS), "the live source went quiet");
    }

    #[test]
    fn the_cable_names_the_phone_from_a_real_snapshot() {
        // the line general info emits on the cable (crates/ios State::snapshot, via usb)
        let line = r#"{"connected":true,"via":"usb","name":"iPhone-sim","model":"iPhone14,8","modelNumber":"MQ3W3LL/A",
            "info":{"name":"iPhone-sim","productType":"iPhone14,8","uniqueDeviceId":"00008110-0000000000000001","bluetoothAddress":"F8:00:00:00:00:01"},
            "gapName":null,"sources":{"name":"lockdown","model":"lockdown","modelNumber":"lockdown"}}"#;
        let snap: serde_json::Value = serde_json::from_str(line).unwrap();
        let mut id = Identity::default();
        assert_eq!(fold(&mut id, &snap), (true, true));
        assert_eq!(id.name.as_deref(), Some("iPhone-sim"));
        assert_eq!(id.bt_address.as_deref(), Some("f8:00:00:00:00:01"));
        assert_eq!(id.names.get("udid:00008110-0000000000000001").map(String::as_str), Some("iPhone-sim"));
        assert_eq!(id.names.get("bt:f8:00:00:00:00:01").map(String::as_str), Some("iPhone-sim"));
        assert_eq!(shown(&id).display, "iPhone-sim");
    }

    #[test]
    fn the_classic_name_is_read_soon_until_a_real_one_is_known() {
        assert!(classic_every(false) < classic_every(true));
        assert!(classic_every(false) <= Duration::from_secs(10));
    }

    #[test]
    fn names_are_kept_per_phone_by_udid_and_address() {
        let mut id = Identity::default();
        let cable = |udid: &str, bt: &str, name: &str| {
            serde_json::json!({"connected": true, "name": name, "info": {"uniqueDeviceId": udid, "bluetoothAddress": bt}})
        };
        fold(&mut id, &cable("00008110-AAA", "F8:00:00:00:00:01", "Sam's iPhone"));
        assert_eq!(id.names.get("bt:f8:00:00:00:00:01").map(String::as_str), Some("Sam's iPhone"));
        assert_eq!(id.names.get("udid:00008110-AAA").map(String::as_str), Some("Sam's iPhone"));
        // renamed, heard over Bluetooth: the later real name wins, under both keys
        assert!(fold_classic(&mut id, "f8:00:00:00:00:01", "Sam's 17 Pro"));
        assert_eq!(id.names.get("udid:00008110-AAA").map(String::as_str), Some("Sam's 17 Pro"));
        // another phone's classic record is not this phone
        assert!(!fold_classic(&mut id, "11:22:33:44:55:66", "Other"));
        // another phone on the cable starts from its own name
        fold(&mut id, &cable("00008110-BBB", "11:22:33:44:55:66", "Kim's iPhone"));
        assert_eq!(id.name.as_deref(), Some("Kim's iPhone"));
        // back to the first, with no name in the snapshot: the cache names it
        fold(&mut id, &cable("00008110-AAA", "f8:00:00:00:00:01", "iPhone"));
        assert_eq!(id.name.as_deref(), Some("Sam's 17 Pro"));
        // survives a restart
        let back: Identity = serde_json::from_str(&serde_json::to_string(&id).unwrap()).unwrap();
        assert_eq!(shown(&back).display, "Sam's 17 Pro");
    }
}

