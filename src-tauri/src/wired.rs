//! The iPhone's USB driver on this PC.
//!
//! By default the phone always stays on Apple's driver and every cable feature goes through
//! Apple's usbmux service (Apple Mobile Device Service / AppleMobileDeviceProcess on
//! 127.0.0.1:27015, from the Apple Devices app or iTunes). Nothing switches the phone at plug-in
//! or at startup.
//!
//! Who serves usbmux follows the driver the phone is actually on ([`route`],
//! [`usb::usbmux::set_route`]): on libusb0 csmuxd serves it on 127.0.0.1:27016, on Apple's driver
//! Apple's usbmux does. So the cable (and the data link through it) works whichever serves it.
//!
//! Wired screen mirroring switches the phone to libusb0 for its session ([`mirror_begin`], the
//! mirror's `before_start`). When it stops, or the app exits ([`on_exit`]), the phone goes
//! straight back to Apple's driver ([`restore`], through the elevated helper's
//! `RestoreAppleDriver`). After a crash the next startup batch gives it back
//! ([`startup_restore_need`]).
//!
//! When Apple's usbmux is down with the phone on Apple's driver (at startup, after a restore, on
//! device events and the 5 s re-check), it is started in the background ([`apple_check`]): a
//! stopped Apple Mobile Device Service through the helper's `StartAppleService`, else the Apple
//! Devices app's launcher inside its package, no window; at most once every [`LAUNCH_GAP`]. Only
//! when that is not possible does an in-app prompt ([`DriverView`], event [`EVENT`]) offer to open
//! the Apple Devices app, install it from the Store, or "Continue Anyways": this PC uses
//! Tetherly's own driver, the phone on libusb0 with csmuxd. The choice is remembered
//! ([`usb::usbmux::set_mode`]) and undone from the status bar ([`usb_driver_use_apple`]). The
//! Apple Devices app's window is opened only by "Launch App" and never closed here.
//!
//! A phone shared with WSL (usbipd) keeps its driver, and csmuxd lets go of it so `usbipd attach`
//! can take it ([`wsl_hold`]).
//!
//! The status's cable ([`cable_present`]) is the phone on USB under either driver, held over a
//! driver switch's re-plug ([`SWITCH_GRACE`]): the data link's cable drops at every switch, the
//! phone does not leave. csmuxd keeps running over such a re-plug ([`csmuxd_wanted`]).
//!
//! Every decision and its reason goes to `connectivity.log` as `{"wired": {plan, reason}}`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use linkprobe::watch::Trigger;
use screen_mirror_windows::setup::{apple, driver};
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tetherly_windows::setup::pnp;
use usb::usbmux::Mode;

use crate::elevhelper::proto::{APPLE_SERVICE_START, DRIVER_UNINSTALL};
use crate::host::{Host, State as RowState};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub phone: bool,
    /// usbipd-win holds the phone for WSL (an install or a log capture runs there).
    pub shared: bool,
    /// The phone is on the libusb0 driver.
    pub bound: bool,
    /// "Continue Anyways": this PC uses Tetherly's own driver and csmuxd for every cable feature.
    pub own_driver: bool,
    /// Wired screen mirroring holds the phone on libusb0 (switching, running, or stopping).
    pub mirroring: bool,
    /// Apple's usbmux listens on 127.0.0.1:27015.
    pub apple_usbmux: bool,
    /// The bundled libusb-win32 package is there to bind.
    pub package: bool,
    /// An automatic switch (to libusb0, or back) for this phone already ran in this run.
    pub tried: bool,
    /// Installing the iPhone app (crate sideload) holds the phone on Apple's driver
    /// ([`sideload_prepare`]): the own driver's bind waits.
    pub sideloading: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    NoPhone,
    /// The phone on Apple's driver, served by Apple's usbmux.
    Apple,
    /// The phone on Apple's driver but Apple's usbmux does not run (the startup prompt asks).
    NoAppleService,
    /// csmuxd serves the phone on libusb0 (own driver, or the screen mirror's session).
    Csmuxd,
    /// Wait for an event (the phone back from WSL, a replug after a try that failed).
    Wait(String),
    /// Switch the phone to libusb0 (own driver only).
    Bind,
    /// Give the phone back to Apple's driver.
    Restore,
}

impl Plan {
    fn name(&self) -> &'static str {
        match self {
            Plan::NoPhone => "no_phone",
            Plan::Apple => "apple",
            Plan::NoAppleService => "no_apple_service",
            Plan::Csmuxd => "csmuxd",
            Plan::Wait(_) => "wait",
            Plan::Bind => "bind",
            Plan::Restore => "restore",
        }
    }
}

/// Pure: the plan and its reason.
pub fn decide(f: &Facts) -> (Plan, String) {
    let wait = |why: &str| (Plan::Wait(why.into()), why.to_string());
    if !f.phone {
        return (Plan::NoPhone, "no iPhone on USB".into());
    }
    if f.shared {
        return wait("the phone is shared with WSL (usbipd): its driver is left alone until it comes back");
    }
    if f.own_driver {
        if f.bound {
            return (Plan::Csmuxd, "this PC uses Tetherly's own driver: the phone is on libusb0 and csmuxd serves usbmux".into());
        }
        if !f.package {
            return wait("this PC uses Tetherly's own driver but libusb-win32 is not bundled next to the app: the cable is not served");
        }
        if f.tried {
            return wait("the switch to libusb0 already ran for this phone and it is still on Apple's driver; replug or restart the app to try again");
        }
        if f.sideloading {
            return wait(SIDELOAD_WAIT);
        }
        return (Plan::Bind, "this PC uses Tetherly's own driver: switching the phone to libusb0 so csmuxd serves it".into());
    }
    if f.mirroring {
        if f.bound {
            return (Plan::Csmuxd, "wired screen mirroring holds the phone on libusb0: csmuxd serves the mirror and the data link until it stops".into());
        }
        return wait(MIRROR_SWITCHING);
    }
    if f.bound {
        if f.tried {
            return wait("giving the phone back to Apple's driver already ran and it is still on libusb0; replug or restart the app to try again");
        }
        return (Plan::Restore, "the phone is on libusb0 with no screen mirror running: giving it back to Apple's driver".into());
    }
    if f.apple_usbmux {
        return (Plan::Apple, "the phone is on Apple's driver: Apple's usbmux serves it".into());
    }
    (Plan::NoAppleService, "the phone is on Apple's driver but Apple's usbmux is not running (Apple Devices app or iTunes)".into())
}

/// Instance ids an automatic switch ran for in this run (a failure is not retried in a loop: the
/// switch itself re-plugs the phone).
static TRIED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn tried(id: &str) -> bool {
    TRIED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&id.to_ascii_uppercase()))
}

fn mark_tried(id: &str, on: bool) {
    let mut g = TRIED.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.get_or_insert_with(HashSet::new);
    if on {
        s.insert(id.to_ascii_uppercase());
    } else {
        s.remove(&id.to_ascii_uppercase());
    }
}

fn own_driver() -> bool {
    usb::usbmux::mode() == Mode::Csmuxd
}

/// The facts now (PnP reads and a TCP table, a few ms) and the phone's instance id.
pub fn facts() -> (Facts, Option<String>) {
    let phone = driver::present_phone();
    let id = phone.as_ref().map(|(d, _)| d.instance_id.clone());
    let f = Facts {
        phone: phone.is_some(),
        shared: phone.as_ref().is_some_and(|(d, _)| driver::shared_with_wsl(d)),
        bound: phone.as_ref().is_some_and(|(d, _)| driver::bound(d)),
        own_driver: own_driver(),
        mirroring: MIRROR.load(Ordering::SeqCst),
        apple_usbmux: apple::usbmux_running(),
        package: driver::libusb_dir().is_some(),
        tried: id.as_deref().is_some_and(tried),
        sideloading: sideloading(),
    };
    sync_route(&f);
    if f.phone {
        LAST_BOUND.store(f.bound, Ordering::SeqCst);
    }
    set_on_usb(f.phone && !f.shared);
    (f, id)
}

// ---- the cable as the status shows it ----

/// The phone is on USB now (Apple's driver or libusb0) and not shared with WSL: the last facts.
static ON_USB: AtomicBool = AtomicBool::new(false);
/// What the status shows ([`cable_present`]): [`ON_USB`], held over a driver switch's re-plug.
static CABLE: AtomicBool = AtomicBool::new(false);
/// The phone was on libusb0 the last time it was on USB.
static LAST_BOUND: AtomicBool = AtomicBool::new(false);
/// When a driver switch last started or ended (the mirror's, a restore, Apple's usbmux start).
static SWITCH_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// How long after a driver switch a phone missing from USB is its re-plug, not an unplug. The
/// re-plugs seen take 0.1 to 2.5 s; Apple's usbmux re-plugs the phone up to 5 s after it starts.
const SWITCH_GRACE: Duration = Duration::from_secs(10);

fn touch_switch() {
    *SWITCH_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// How much longer a phone gone from USB still counts as there: a driver switch runs, or one
/// started or ended less than [`SWITCH_GRACE`] ago. None: an absence is an unplug.
fn switch_hold() -> Option<Duration> {
    if RESTORE_RUNNING.load(Ordering::SeqCst) || (MIRROR.load(Ordering::SeqCst) && mirror_switch_left().is_some()) {
        return Some(SWITCH_GRACE);
    }
    let at = (*SWITCH_AT.lock().unwrap_or_else(|e| e.into_inner()))?;
    SWITCH_GRACE.checked_sub(at.elapsed()).filter(|d| !d.is_zero())
}

/// Pure: the cable the status shows. On USB (either driver) it is connected; gone from USB it
/// stays connected only while a driver switch holds it (`hold`) and it was connected before.
pub fn cable_shown(on_usb: bool, shown: bool, hold: bool) -> bool {
    on_usb || (shown && hold)
}

fn set_on_usb(on: bool) {
    ON_USB.store(on, Ordering::SeqCst);
    publish_cable();
}

/// Recomputes [`CABLE`]; on a change the gates (and so the status, the cards and the mirror
/// window) are sent again. A held absence is looked at again when the hold ends.
fn publish_cable() {
    let on = ON_USB.load(Ordering::SeqCst);
    let hold = if on { None } else { switch_hold() };
    let v = cable_shown(on, CABLE.load(Ordering::SeqCst), hold.is_some());
    if CABLE.swap(v, Ordering::SeqCst) != v {
        crate::featuregate::cable_changed();
    }
    if let (true, false, Some(left)) = (v, on, hold) {
        recheck_cable_after(left);
    }
}

/// One timer: the facts again once a switch's hold is over (an unplug during it shows then).
fn recheck_cable_after(left: Duration) {
    static PENDING: AtomicBool = AtomicBool::new(false);
    if PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("wired-cable-hold".into()).spawn(move || {
        std::thread::sleep(left + Duration::from_millis(50));
        PENDING.store(false, Ordering::SeqCst);
        let _ = facts();
    });
    if spawned.is_err() {
        PENDING.store(false, Ordering::SeqCst);
    }
}

/// The phone is on the cable for the status (the chips, "Connected to", the mirror window): on
/// USB under Apple's driver or libusb0, whichever usbmux serves it and whether the data link is
/// up on it, a driver switch's re-plug included. The setup gate is the caller's
/// ([`crate::featuregate`] asks the data link whether the cable may be used).
pub fn cable_present() -> bool {
    CABLE.load(Ordering::SeqCst)
}

/// uiwin's csmuxd card: csmuxd runs while the phone is on libusb0, and stays running while the
/// phone is gone from USB after being there (a re-plug: stopping csmuxd for it and starting it
/// again took the cable down for 17 s). Not while [`restore`] gives the phone back.
pub fn csmuxd_wanted() -> bool {
    if !csmuxd_serves() {
        return false;
    }
    match driver::present_phone() {
        Some((d, _)) => {
            let bound = d.filters().is_empty() && driver::bound(&d);
            LAST_BOUND.store(bound, Ordering::SeqCst);
            bound
        }
        None => LAST_BOUND.load(Ordering::SeqCst),
    }
}

/// Pure: who serves usbmux for the phone, from the driver it is on now. On libusb0 only csmuxd
/// sees it (Continue Anyways, a screen mirror session, a phone left there); on Apple's driver only
/// Apple's usbmux does, whatever the PC's mode says. None (no phone, or shared with WSL): the
/// mode decides.
pub fn route(f: &Facts) -> Option<Mode> {
    if !f.phone || f.shared {
        return None;
    }
    Some(if f.bound { Mode::Csmuxd } else { Mode::Apple })
}

/// Keeps [`usb::usbmux::port`] on the daemon that sees the phone: on a change the cable's
/// `Listen` sessions move to it and the cable is tried through it at once.
fn sync_route(f: &Facts) {
    let r = route(f);
    // a driver switch's re-plug: the route stays on the usbmux that had the phone, so the
    // `Listen` sessions do not hop to the other one and back
    if r.is_none() && !f.phone && switch_hold().is_some() {
        return;
    }
    if !usb::usbmux::set_route(r) {
        return;
    }
    note(
        "route",
        match r {
            Some(Mode::Csmuxd) => "the phone is on libusb0: the data link and every cable feature go through csmuxd (127.0.0.1:27016)",
            Some(Mode::Apple) => "the phone is on Apple's driver: the data link and every cable feature go through Apple's usbmux (127.0.0.1:27015)",
            None => "no phone to judge by: the cable goes through the usbmux of the PC's driver mode",
        },
    );
    crate::connectivity::usbmux_moved();
    nudge_when_listening();
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WslHold {
    /// No phone to judge by: csmuxd's hold stays as it is (usbipd's attach re-plugs the phone).
    Unchanged,
    /// csmuxd releases the phone with this serial (`*`: any Apple device) and keeps off it.
    Hold(String),
    /// The phone is back, not shared: csmuxd serves it again.
    Release,
}

/// Pure: what csmuxd does about the phone `id` (its instance id) given the facts.
pub fn wsl_hold(f: &Facts, id: Option<&str>) -> WslHold {
    if !f.phone {
        return WslHold::Unchanged;
    }
    if !f.shared {
        return WslHold::Release;
    }
    // USB\VID_05AC&PID_xxxx\<serial>; a generated id (with '&') names no serial
    let serial = id
        .and_then(|i| i.rsplit('\\').next())
        .filter(|s| !s.is_empty() && !s.contains('&') && !s.to_ascii_uppercase().starts_with("VID_"))
        .map(str::to_string);
    WslHold::Hold(serial.unwrap_or_else(|| "*".into()))
}

/// Applies [`wsl_hold`] to csmuxd; on a change, notes why and re-checks the links (the cable's
/// usbmux session dropped, as on unplug). True when the hold was released just now.
fn sync_wsl_hold(cause: &str, f: &Facts, id: Option<&str>) -> bool {
    let (want, released) = match wsl_hold(f, id) {
        WslHold::Unchanged => return false,
        WslHold::Hold(s) => (Some(s), false),
        WslHold::Release => (None, true),
    };
    if !usb::csmuxd::set_wsl_hold(want.clone()) {
        return false;
    }
    match &want {
        Some(s) => note(
            cause,
            &format!("the phone ({s}) is shared with WSL (usbipd): csmuxd lets go of it and keeps off it while it stays shared"),
        ),
        None => note(cause, "the phone is back from WSL, not shared: csmuxd serves it again once it is on libusb0"),
    }
    crate::connectivity::trigger(Trigger::Usb);
    released
}

static LAST: Mutex<Option<(String, String)>> = Mutex::new(None);

/// One line per decision, repeats of the last one left out.
fn log(plan: &Plan, reason: &str, cause: &str) {
    let key = (plan.name().to_string(), reason.to_string());
    {
        let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref() == Some(&key) {
            return;
        }
        *g = Some(key);
    }
    crate::connectivity::log_line(serde_json::json!({ "wired": { "plan": plan.name(), "reason": reason, "on": cause } }));
}

/// Free-form wired note in `connectivity.log`.
pub fn note(cause: &str, text: &str) {
    crate::connectivity::log_line(serde_json::json!({ "wired": { "note": text, "on": cause } }));
}

/// The startup batch's question: does `screen-mirror` (the libusb0 bind, own driver only) belong
/// in it? Marks the phone as tried when it does.
pub fn startup_need() -> bool {
    let (f, id) = facts();
    let (plan, reason) = decide(&f);
    log(&plan, &reason, "startup");
    if plan == Plan::Bind && !bluetooth::gate::complete() {
        // the switch and its prompt wait for setup; [`on_setup_complete`] runs it then
        log(&Plan::Wait(SETUP_FIRST.into()), SETUP_FIRST, "startup");
        return false;
    }
    if plan == Plan::Bind {
        if let Some(id) = &id {
            mark_tried(id, true);
        }
        return true;
    }
    false
}

/// The startup batch's other question: was the phone left on libusb0 (a crash during wired
/// screen mirroring) without the own-driver choice? Then `apple-driver` gives it back.
pub fn startup_restore_need() -> bool {
    let (f, id) = facts();
    if decide(&f).0 != Plan::Restore {
        return false;
    }
    note("startup", "the phone was left on libusb0 (a screen mirror session that did not end): giving it back to Apple's driver");
    if let Some(id) = &id {
        mark_tried(id, true);
    }
    true
}

/// After the startup batch: a switch that worked may run again later if Windows reverts it, and
/// Apple's usbmux is checked (the prompt shows when it does not run).
pub fn startup_done(host: &Host) {
    if let (f, Some(id)) = facts() {
        if f.bound == f.own_driver {
            mark_tried(&id, false);
        }
    }
    let h = host.clone();
    let _ = std::thread::Builder::new().name("wired-apple-check".into()).spawn(move || {
        apple_check(&h, "startup");
    });
}

const SETUP_FIRST: &str = "the switch to libusb0 waits for setup to complete";
const MIRROR_SWITCHING: &str = "the screen mirror is switching the phone's driver itself: looking again after it";

/// How long a screen mirror's own driver switch may take (the tool's re-plug and Apple's service
/// stopping); the cable watcher keeps out of its way that long.
const MIRROR_SWITCH: Duration = Duration::from_secs(60);
static MIRROR_SWITCH_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// From the screen mirror's `before_start`, right before its own switch: no second one here.
pub fn mirror_switch_started() {
    *MIRROR_SWITCH_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    touch_switch();
}

fn mirror_switch_left() -> Option<Duration> {
    let at = (*MIRROR_SWITCH_AT.lock().unwrap_or_else(|e| e.into_inner()))?;
    MIRROR_SWITCH.checked_sub(at.elapsed()).filter(|d| !d.is_zero())
}

/// Wired screen mirroring holds the phone on libusb0 (Apple's driver mode only).
static MIRROR: AtomicBool = AtomicBool::new(false);
/// Counts mirror sessions, so an end seen for one session never restores under the next.
static SESSION: AtomicU64 = AtomicU64::new(0);
/// One restore at a time (the mirror's end, the exit, a leftover switch).
static RESTORING: Mutex<()> = Mutex::new(());

const MIRROR_ROWS: [&str; 2] = ["screen-mirror", "screen-audio"];

/// The screen mirror's `before_start`: on Apple's driver this session takes the phone to libusb0
/// and gives it back when it ends. With the own driver nothing changes at the end.
pub fn mirror_begin() {
    if own_driver() {
        return;
    }
    SESSION.fetch_add(1, Ordering::SeqCst);
    APPLE_PENDING.store(false, Ordering::SeqCst);
    if !MIRROR.swap(true, Ordering::SeqCst) {
        note("mirror_start", "wired screen mirroring takes the phone to libusb0 for its session; the cable reconnects through csmuxd once the phone is there");
        gates_changed();
    }
}

/// The mirror's session started or ended: the cable's hold over the switch follows.
fn gates_changed() {
    publish_cable();
}

/// The mirror's start failed after [`mirror_begin`] (declined, the switch failed): give the
/// phone back now.
pub fn mirror_start_failed() {
    if let Some(h) = HOST.get() {
        mirror_ended(h, "mirror_start_failed");
    }
}

/// csmuxd serves a phone on libusb0 (the caller checks the driver), whatever put it there: the
/// own driver, a screen mirror session, or a phone left there. Not while [`restore`] gives the
/// phone back to Apple's driver: csmuxd would hold it open.
pub fn csmuxd_serves() -> bool {
    !RESTORE_RUNNING.load(Ordering::SeqCst)
}

/// [`restore`] runs: csmuxd keeps off the phone meanwhile.
static RESTORE_RUNNING: AtomicBool = AtomicBool::new(false);

fn mirror_ended(host: &Host, cause: &'static str) {
    if !MIRROR.load(Ordering::SeqCst) {
        return;
    }
    let session = SESSION.load(Ordering::SeqCst);
    let h = host.clone();
    let _ = std::thread::Builder::new()
        .name("wired-mirror-end".into())
        .spawn(move || restore_after_mirror(&h, cause, Some(session)));
}

/// Back to Apple's driver once the mirror session `session` (None: any) is over. Idempotent.
fn restore_after_mirror(host: &Host, cause: &str, session: Option<u64>) {
    let _one = RESTORING.lock().unwrap_or_else(|e| e.into_inner());
    if !MIRROR.load(Ordering::SeqCst) || session.is_some_and(|s| s != SESSION.load(Ordering::SeqCst)) {
        return;
    }
    // started again meanwhile: its own end restores
    if session.is_some() && host.live().iter().any(|f| f == "screen-mirror") {
        return;
    }
    let Some(_busy) = take_busy(Duration::from_secs(120)) else {
        note(cause, "the phone's driver is still being switched: giving it back to Apple's driver at the next event");
        return;
    };
    MIRROR.store(false, Ordering::SeqCst);
    // the mirror's own switch is over with its session: a phone that comes back on libusb0
    // meanwhile (its re-plug as the capture ends) is given back at once, not after the rest of
    // the 60 s switch window (the restore waited 49 s for it)
    *MIRROR_SWITCH_AT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    touch_switch();
    gates_changed();
    // the route leaves csmuxd before csmuxd goes
    let (f, id) = facts();
    if own_driver() {
        return;
    }
    if f.bound {
        restore(host, cause, id.as_deref());
    }
    drop(_busy);
    after_driver_change(host);
}

/// Waits (bounded) for the app's exit: a screen mirror session gives the phone back first, while
/// the elevated helper still runs.
pub fn on_exit(host: &Host) {
    restore_after_mirror(host, "exit", None);
}

/// Gives the phone back to Apple's driver (one elevated step through the helper). Call with
/// [`BUSY`] held.
fn restore(host: &Host, cause: &str, id: Option<&str>) {
    if let Some(id) = id {
        mark_tried(id, true);
    }
    touch_switch();
    prestart_apple(host, cause);
    // csmuxd holds the phone open: it lets go first, and the card apply keeps it stopped
    RESTORE_RUNNING.store(true, Ordering::SeqCst);
    let _ = host.stop("csmuxd");
    let log = crate::host::tool_log_path("screen-mirror", DRIVER_UNINSTALL);
    match host.run_elevated_logged(&log, &["screen-mirror", DRIVER_UNINSTALL]) {
        Ok((code, text)) => note(cause, &format!("back to Apple's driver: exit {code}: {}", text.lines().last().unwrap_or(""))),
        Err(e) => note(cause, &format!("back to Apple's driver not run: {e}")),
    }
    RESTORE_RUNNING.store(false, Ordering::SeqCst);
    touch_switch();
    let (f, _) = facts();
    if !f.bound {
        if let Some(id) = id {
            mark_tried(id, false);
        }
        log_plan(&f, cause);
        restart_apple_usbmux(host, cause);
    }
}

/// Before a restore: Apple's usbmux is started in the background and waited for (bounded) while
/// csmuxd still serves the phone, so the data link keeps flowing until the switch itself, and
/// Apple's usbmux takes the phone the moment it is on Apple's driver. Started after the switch
/// instead, it listened 5 s later and re-plugged the phone once more.
fn prestart_apple(host: &Host, cause: &str) {
    if own_driver() || apple::usbmux_running() {
        return;
    }
    match launch_background(host, cause) {
        Ok(true) if wait_apple(APPLE_WAIT) => note(cause, "Apple's usbmux listens before the phone goes back to Apple's driver: it takes the phone at once"),
        Ok(true) => note(cause, "Apple's usbmux did not listen within 10 s: giving the phone back anyway"),
        Ok(false) => {}
        Err(e) => note(cause, &format!("Apple's usbmux not started before giving the phone back: {e}")),
    }
}

/// Set after a restore, until Apple's usbmux listens again: the cable reconnects the moment it
/// does ([`apple_check`]'s wait, device events, the 5 s re-check).
static APPLE_PENDING: AtomicBool = AtomicBool::new(false);

/// The phone is back on Apple's driver, but the switch stopped Apple's usbmux and the Apple
/// Devices app's process does not come back by itself (its startup task runs at sign-in only):
/// [`apple_check`] starts it in the background, and the prompt asks only when that fails.
fn restart_apple_usbmux(host: &Host, cause: &str) {
    if own_driver() || apple::usbmux_running() {
        return;
    }
    APPLE_PENDING.store(true, Ordering::SeqCst);
    note(cause, "the phone is back on Apple's driver: starting Apple's usbmux again in the background");
    let h = host.clone();
    let _ = std::thread::Builder::new().name("wired-apple-back".into()).spawn(move || apple_check(&h, "apple_restart"));
}

/// Apple's usbmux listens again after a restore: the cable reconnects through it at once.
fn apple_back(host: &Host, cause: &str) {
    if APPLE_PENDING.swap(false, Ordering::SeqCst) {
        note(cause, "Apple's usbmux listens again: the cable reconnects through it");
        after_driver_change(host);
    }
}

/// The links and the card features look again: they reconnect through the usbmux now in use.
fn after_driver_change(host: &Host) {
    crate::uiwin::spawn_apply(host);
    crate::connectivity::trigger(Trigger::Usb);
    nudge_when_listening();
    push_view();
}

fn log_plan(f: &Facts, cause: &str) {
    let (plan, reason) = decide(f);
    log(&plan, &reason, cause);
}

/// Setup completed: a switch held back for it runs now.
pub fn on_setup_complete(host: &Host) {
    let h = host.clone();
    let _ = std::thread::Builder::new().name("wired-setup-done".into()).spawn(move || evaluate(&h, "setup_complete", None));
}

static BUSY: AtomicBool = AtomicBool::new(false);

struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::SeqCst);
    }
}

fn take_busy(max: Duration) -> Option<Busy> {
    let end = Instant::now() + max;
    loop {
        if !BUSY.swap(true, Ordering::SeqCst) {
            return Some(Busy);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Waits (bounded) for a driver switch this module started to finish, so a second caller (the
/// screen mirror's own setup) checks the result instead of starting another switch. True when no
/// switch is running at return.
pub fn wait_idle(max: Duration) -> bool {
    let end = Instant::now() + max;
    while BUSY.load(Ordering::SeqCst) {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

static WATCH: OnceLock<Mutex<Option<pnp::Watch>>> = OnceLock::new();
static HOST: OnceLock<Host> = OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();

/// Subscribes to device events for the process. Call once from the app's setup.
pub fn start(app: &AppHandle, host: &Host) {
    let _ = HOST.set(host.clone());
    let _ = APP.set(app.clone());
    let h = host.clone();
    match pnp::watch(move |change, id| {
        if driver::is_apple_parent(id).is_none() {
            return;
        }
        let h = h.clone();
        let id = id.to_string();
        // the callback runs on a system thread that must return quickly
        let _ = std::thread::Builder::new().name("wired-usb".into()).spawn(move || on_device(&h, change, &id));
    }) {
        Ok(w) => {
            let _ = WATCH.set(Mutex::new(Some(w)));
        }
        Err(e) => note("start", &format!("device events unavailable: {e}")),
    }
    let h = host.clone();
    let _ = std::thread::Builder::new().name("wired-usbipd".into()).spawn(move || watch_usbipd(&h));
}

/// The re-check when no event came.
const USBIPD_RECHECK: Duration = Duration::from_secs(5);

/// Follows usbipd-win's bound list (`usbipd bind` / `unbind` change it before any device event)
/// and re-checks every [`USBIPD_RECHECK`]; keeps csmuxd's WSL hold in step with the phone, and
/// Apple's usbmux in step with the prompt while it shows.
fn watch_usbipd(host: &Host) {
    use windows::Win32::Foundation::{ERROR_SUCCESS, WAIT_OBJECT_0};
    use windows::Win32::System::Registry::*;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::HSTRING;
    let ev = unsafe { CreateEventW(None, false, false, None) }.ok();
    let mut key: Option<HKEY> = None;
    let mut armed = false;
    let mut cause = "usbipd_start";
    loop {
        let (f, id) = facts();
        if sync_wsl_hold(cause, &f, id.as_deref()) {
            // back unshared: decide as a device event would
            evaluate(host, cause, None);
        }
        recheck_apple(host, &f);
        if key.is_none() {
            let mut k = HKEY::default();
            let path = HSTRING::from(driver::USBIPD_KEY);
            if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &path, None, KEY_NOTIFY, &mut k) } == ERROR_SUCCESS {
                key = Some(k);
            }
        }
        if let (Some(k), Some(e), false) = (key, ev, armed) {
            // one notification per call: armed again after it fired
            armed = unsafe {
                RegNotifyChangeKeyValue(k, true, REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET, Some(e), true)
            } == ERROR_SUCCESS;
        }
        cause = match (ev, armed) {
            (Some(e), true) => {
                if unsafe { WaitForSingleObject(e, USBIPD_RECHECK.as_millis() as u32) } == WAIT_OBJECT_0 {
                    armed = false;
                    "usbipd_changed"
                } else {
                    "usbipd_recheck"
                }
            }
            _ => {
                std::thread::sleep(USBIPD_RECHECK);
                "usbipd_recheck"
            }
        };
    }
}

fn on_device(host: &Host, change: pnp::Change, id: &str) {
    let cause = match change {
        pnp::Change::Arrived => "usb_arrived",
        pnp::Change::Started => "usb_started",
        pnp::Change::Removed => "usb_removed",
    };
    // the usbmux route follows the driver first; csmuxd follows it too (uiwin's cards), usbmux
    // users follow the cable
    let (f, _) = facts();
    crate::uiwin::spawn_apply(host);
    crate::connectivity::trigger(Trigger::Usb);
    recheck_apple(host, &f);
    if change == pnp::Change::Removed {
        log(&Plan::NoPhone, "the iPhone left USB", cause);
        return;
    }
    if change == pnp::Change::Arrived {
        // Started follows once a driver runs; decide then
        return;
    }
    evaluate(host, cause, Some(id));
}

/// Decides for the phone now: binds it (own driver), gives it back to Apple's driver (a switch
/// with no mirror behind it), or only logs. One at a time; the batch's lock also keeps it behind
/// the startup batch.
pub fn evaluate(host: &Host, cause: &str, _id: Option<&str>) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let busy = Busy;
    let (f, id) = facts();
    sync_wsl_hold(cause, &f, id.as_deref());
    let (plan, reason) = decide(&f);
    let setup_done = bluetooth::gate::complete();
    let mirror_left = mirror_switch_left();
    match (&plan, mirror_left) {
        (Plan::Bind, _) if !setup_done => log(&Plan::Wait(SETUP_FIRST.into()), SETUP_FIRST, cause),
        (Plan::Bind | Plan::Restore, Some(left)) => {
            // the screen mirror's own switch re-plugs the phone: looking now would start a
            // second switch; look again once it is through
            log(&Plan::Wait(MIRROR_SWITCHING.into()), MIRROR_SWITCHING, cause);
            let h = host.clone();
            let _ = std::thread::Builder::new().name("wired-after-mirror".into()).spawn(move || {
                std::thread::sleep(left);
                evaluate(&h, "after_mirror_switch", None);
            });
        }
        _ => log(&plan, &reason, cause),
    }
    match plan {
        Plan::Csmuxd | Plan::Apple => nudge_when_listening(),
        Plan::Bind | Plan::Restore if mirror_left.is_some() => {}
        Plan::Bind if !setup_done => {}
        Plan::Bind => {
            let Some(id) = id else { return };
            mark_tried(&id, true);
            let r = crate::setup_batch::launch(host, "usb", &["screen-mirror"]);
            let (f2, _) = facts();
            match r {
                Ok(l) => {
                    let msg = l.report.results.first().map(|r| r.message.clone()).unwrap_or_default();
                    note(cause, &format!("libusb0 switch exit {}: {msg}", l.code));
                }
                Err(e) => note(cause, &format!("libusb0 switch not run: {e}")),
            }
            if f2.bound {
                mark_tried(&id, false);
                log(&Plan::Csmuxd, "the phone is on libusb0 now: csmuxd serves usbmux", cause);
                crate::uiwin::spawn_apply(host);
                nudge_when_listening();
            }
        }
        Plan::Restore => {
            restore(host, cause, id.as_deref());
            drop(busy);
            after_driver_change(host);
        }
        _ => {}
    }
}

/// Once the usbmux in use ([`usb::usbmux::port`]) listens, tells the watcher and the data link
/// (their usbmux `Listen` may sit in its backoff). Bounded: gives up after [`LISTEN_WAIT`].
fn nudge_when_listening() {
    static WAITING: AtomicBool = AtomicBool::new(false);
    if WAITING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("wired-listen".into()).spawn(|| {
        let end = Instant::now() + LISTEN_WAIT;
        while Instant::now() < end && usb::amds::muxd_pid() == 0 {
            std::thread::sleep(Duration::from_millis(200));
        }
        WAITING.store(false, Ordering::SeqCst);
        if usb::amds::muxd_pid() != 0 {
            crate::connectivity::trigger(Trigger::Usb);
        }
    });
}

const LISTEN_WAIT: Duration = Duration::from_secs(15);

/// From the host's state events: csmuxd came up, so the cable can be tried now; a screen mirror
/// session ended, so the phone goes back to Apple's driver.
pub fn on_state(host: &Host, row: &str, state: &RowState) {
    if row == "csmuxd" && matches!(state, RowState::Running) {
        nudge_when_listening();
    }
    if MIRROR_ROWS.contains(&row) && matches!(state, RowState::Stopped | RowState::Exited { .. } | RowState::Crashed { .. }) {
        mirror_ended(host, "mirror_stopped");
    }
}

// ---- Apple's usbmux and the startup prompt ----

pub const EVENT: &str = "usb-driver://status";

/// The prompt's state, for the main window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DriverView {
    /// Show the prompt: Apple's usbmux does not run and no choice was made.
    pub ask: bool,
    /// The Apple Devices Store app is installed ("Launch App"; else "Install App").
    pub store_app: bool,
    /// "Continue Anyways" was chosen for this PC (the status bar offers the undo).
    pub own_driver: bool,
    pub apple_usbmux: bool,
    /// An action of the prompt runs.
    pub busy: bool,
    /// A line for the prompt (what the last action did).
    pub note: String,
}

/// Set by the startup check when Apple's usbmux does not run; cleared once it runs or the owner
/// chooses the own driver.
static ASK: AtomicBool = AtomicBool::new(false);
static ACTING: AtomicBool = AtomicBool::new(false);
static VIEW_NOTE: Mutex<String> = Mutex::new(String::new());
static LAST_VIEW: Mutex<Option<DriverView>> = Mutex::new(None);

fn set_note(text: &str) {
    *VIEW_NOTE.lock().unwrap_or_else(|e| e.into_inner()) = text.to_string();
}

fn view() -> DriverView {
    let ask = ASK.load(Ordering::SeqCst);
    DriverView {
        ask,
        // a package query: only while the prompt shows
        store_app: ask && apple::store_app_installed(),
        own_driver: own_driver(),
        apple_usbmux: apple::usbmux_running(),
        busy: ACTING.load(Ordering::SeqCst),
        note: VIEW_NOTE.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    }
}

/// Sends the view when it changed.
fn push_view() {
    let v = view();
    {
        let mut g = LAST_VIEW.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref() == Some(&v) {
            return;
        }
        *g = Some(v.clone());
    }
    if let Some(app) = APP.get() {
        let _ = app.emit(EVENT, v);
    }
}

/// Bounded wait for Apple's usbmux to listen.
fn wait_apple(max: Duration) -> bool {
    let end = Instant::now() + max;
    loop {
        if apple::usbmux_running() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        // a TCP table read: cheap enough to notice the listener within 100 ms
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Apple's usbmux runs now (or the own driver was chosen): the prompt goes, the cable is tried.
fn apple_came_up(host: &Host, cause: &str) {
    APPLE_PENDING.store(false, Ordering::SeqCst);
    // its start may re-plug the phone (seen 4 s after it): a re-plug, not an unplug
    touch_switch();
    if ASK.swap(false, Ordering::SeqCst) {
        note(cause, "Apple's usbmux runs: the prompt is closed");
    }
    set_note("");
    after_driver_change(host);
}

/// At most one background start of Apple's usbmux in this long.
const LAUNCH_GAP: Duration = Duration::from_secs(30);
/// How long a background start may take to listen before the prompt asks.
const APPLE_WAIT: Duration = Duration::from_secs(10);
static LAST_LAUNCH: Mutex<Option<Instant>> = Mutex::new(None);

/// Starts Apple's usbmux in the background, never a window: an installed, stopped Apple Mobile
/// Device Service (iTunes) through the elevated helper, else the Apple Devices app's launcher
/// inside its package as the user ([`apple::start_store_usbmux`], as its sign-in task does).
/// Ok(true): started or on its way, worth waiting for. Ok(false): a start ran less than
/// [`LAUNCH_GAP`] ago, nothing done. Err: not possible (not installed, the start failed).
fn launch_background(host: &Host, cause: &str) -> Result<bool, String> {
    {
        let mut g = LAST_LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some_and(|t| t.elapsed() < LAUNCH_GAP) {
            return Ok(false);
        }
        *g = Some(Instant::now());
    }
    if apple::service_installed() {
        if !apple::service_stopped() {
            note(cause, "Apple Mobile Device Service is running or starting: waiting for it to listen");
            return Ok(true);
        }
        let log = crate::host::tool_log_path("screen-mirror", APPLE_SERVICE_START);
        return match host.run_elevated_logged(&log, &["screen-mirror", APPLE_SERVICE_START]) {
            Ok((0, _)) => {
                note(cause, "Apple Mobile Device Service was stopped: started it in the background");
                Ok(true)
            }
            Ok((code, text)) => Err(format!("starting Apple Mobile Device Service: exit {code}: {}", text.lines().last().unwrap_or(""))),
            Err(e) => Err(format!("starting Apple Mobile Device Service not run: {e}")),
        };
    }
    match apple::start_store_usbmux() {
        Ok(true) => note(cause, "Apple's usbmux was not running: started the Apple Devices app's launcher in the background, no window"),
        Ok(false) => note(cause, "Apple's usbmux process runs: waiting for it to listen"),
        Err(e) => return Err(e),
    }
    Ok(true)
}

/// Apple's usbmux is down with the phone on Apple's driver (or at startup): start it in the
/// background and wait for it ([`APPLE_WAIT`], 100 ms polls); the prompt shows only when that is
/// not possible or it never listens. One check at a time; the Apple Devices app's window is never
/// opened, closed or ended here.
fn apple_check(host: &Host, cause: &str) {
    static CHECKING: AtomicBool = AtomicBool::new(false);
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            CHECKING.store(false, Ordering::SeqCst);
        }
    }
    let stand_down = || own_driver() || MIRROR.load(Ordering::SeqCst);
    if stand_down() {
        ASK.store(false, Ordering::SeqCst);
        push_view();
        return;
    }
    if apple::usbmux_running() {
        apple_came_up(host, cause);
        return;
    }
    if CHECKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _done = Done;
    let why = match launch_background(host, cause) {
        Ok(true) if wait_apple(APPLE_WAIT) => return apple_came_up(host, cause),
        Ok(true) => "Apple's usbmux was started in the background but did not listen within 10 s".to_string(),
        Ok(false) if apple::usbmux_running() => return apple_came_up(host, cause),
        Ok(false) => {
            // started less than 30 s ago: the next re-check after that tries again before asking
            push_view();
            return;
        }
        Err(e) => e,
    };
    // the owner chose meanwhile (Continue Anyways, Launch App, a mirror)
    if stand_down() || ACTING.load(Ordering::SeqCst) {
        push_view();
        return;
    }
    if !ASK.swap(true, Ordering::SeqCst) {
        note(cause, &format!("Apple's usbmux cannot be started in the background ({why}): asking to launch or install the Apple Devices app, or to use Tetherly's own driver"));
    }
    if apple::service_installed() || apple::apple_devices_family().is_some() {
        set_note(i18n::t("main.usbDriver.backend.couldNotStartService"));
    }
    push_view();
}

/// Pure: Apple's usbmux should be started in the background now: the phone is on USB on Apple's
/// driver, not shared with WSL, with no own driver, mirror, or driver switch in the way.
pub fn wants_apple(f: &Facts) -> bool {
    f.phone && !f.shared && !f.bound && !f.own_driver && !f.mirroring && !f.apple_usbmux
}

/// The background re-check (device events and every 5 s): Apple's usbmux is started in the
/// background when the phone needs it ([`wants_apple`], at most every [`LAUNCH_GAP`]), and the
/// prompt closes once it runs.
fn recheck_apple(host: &Host, f: &Facts) {
    if APPLE_PENDING.load(Ordering::SeqCst) && (own_driver() || apple::usbmux_running()) {
        apple_back(host, "apple_recheck");
    }
    if ASK.load(Ordering::SeqCst) && (own_driver() || apple::usbmux_running()) {
        apple_came_up(host, "apple_recheck");
        return;
    }
    let busy = ACTING.load(Ordering::SeqCst)
        || BUSY.load(Ordering::SeqCst)
        || RESTORE_RUNNING.load(Ordering::SeqCst)
        || mirror_switch_left().is_some();
    if wants_apple(f) && !busy {
        let h = host.clone();
        let _ = std::thread::Builder::new().name("wired-apple-check".into()).spawn(move || apple_check(&h, "apple_recheck"));
        return;
    }
    if ASK.load(Ordering::SeqCst) {
        push_view();
    }
}

// ---- installing the iPhone app (crate sideload) ----

const SIDELOAD_WAIT: &str = "the iPhone app is being installed through Apple's usbmux: the phone stays on Apple's driver until that is over";
/// Until when a sideload call holds the phone on Apple's driver ([`Facts::sideloading`]).
static SIDELOAD_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
/// How long after a sideload call the hold lasts: the install screen's next step comes within it.
const SIDELOAD_HOLD: Duration = Duration::from_secs(600);

fn sideloading() -> bool {
    SIDELOAD_UNTIL.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| Instant::now() < t)
}

/// Starts or extends the hold; once it lapses the phone is looked at again (with the own driver
/// it goes back to libusb0).
fn hold_for_sideload() {
    *SIDELOAD_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + SIDELOAD_HOLD);
    static TIMER: AtomicBool = AtomicBool::new(false);
    if TIMER.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("wired-sideload-hold".into()).spawn(|| {
        loop {
            let until = *SIDELOAD_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
            match until.and_then(|t| t.checked_duration_since(Instant::now())) {
                Some(left) if !left.is_zero() => std::thread::sleep(left + Duration::from_millis(50)),
                _ => break,
            }
        }
        TIMER.store(false, Ordering::SeqCst);
        if let Some(h) = HOST.get() {
            evaluate(h, "sideload_done", None);
        }
    });
    if spawned.is_err() {
        TIMER.store(false, Ordering::SeqCst);
    }
}

/// What a sideload call needs done first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideloadStep {
    /// No phone on USB, or shared with WSL: nothing to switch.
    NoPhone,
    /// Wired screen mirroring holds the phone on libusb0: stop it, then back to Apple's driver.
    StopMirror,
    /// The phone is on libusb0 (own driver, or left there): back to Apple's driver.
    Restore,
    /// On Apple's driver, but Apple's usbmux does not listen.
    StartApple,
    Ready,
}

/// Pure: the next step before a sideload call. Installs only ever use Apple's usbmux.
pub fn sideload_step(f: &Facts) -> SideloadStep {
    if !f.phone || f.shared {
        SideloadStep::NoPhone
    } else if f.mirroring {
        SideloadStep::StopMirror
    } else if f.bound {
        SideloadStep::Restore
    } else if !f.apple_usbmux {
        SideloadStep::StartApple
    } else {
        SideloadStep::Ready
    }
}

/// Bounded wait for the phone back on USB under Apple's driver after a switch (its re-plug).
fn wait_on_apple_driver(max: Duration) {
    let end = Instant::now() + max;
    while Instant::now() < end {
        let (f, _) = facts();
        if f.phone && !f.bound {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Before a sideload call (install, refresh, uninstall, the phone list): the phone on Apple's
/// driver and Apple's usbmux listening, so the install goes through Apple Mobile Device Service
/// and never csmuxd. A phone on libusb0 goes back through [`restore`] (which starts Apple's
/// usbmux first); `stop_mirror` also stops wired screen mirroring when it holds the phone (else
/// that is an error). Blocking: a switch takes up to a minute. Ok(true): a phone is on USB for
/// Apple's usbmux; Ok(false): no phone on USB. The caller then waits for Apple's usbmux to list it.
pub fn sideload_prepare(stop_mirror: bool) -> Result<bool, String> {
    let host = the_host()?;
    hold_for_sideload();
    let mut seen = false;
    let mut switched = false;
    const STILL_BOUND: &str = "The iPhone is still on Tetherly's USB driver. Unplug it, plug it in again and retry";
    for _ in 0..5 {
        let (f, id) = facts();
        seen |= f.phone && !f.shared;
        match sideload_step(&f) {
            SideloadStep::NoPhone => return Ok(seen),
            SideloadStep::Ready => return Ok(true),
            SideloadStep::StopMirror if !stop_mirror => {
                return Err("Wired screen mirroring is using the iPhone's cable. Stop it to install the app".into());
            }
            SideloadStep::StopMirror | SideloadStep::Restore if switched => return Err(STILL_BOUND.into()),
            SideloadStep::StopMirror => {
                switched = true;
                note("sideload", "installing the iPhone app needs Apple's driver: stopping wired screen mirroring");
                for r in MIRROR_ROWS {
                    let _ = host.stop(r);
                }
                restore_after_mirror(&host, "sideload", None);
                wait_on_apple_driver(Duration::from_secs(15));
            }
            SideloadStep::Restore => {
                let Some(busy) = take_busy(Duration::from_secs(120)) else {
                    return Err("The iPhone's USB driver is still being switched. Try again in a minute".into());
                };
                switched = true;
                note("sideload", "installing the iPhone app needs Apple's driver: giving the phone back to it");
                restore(&host, "sideload", id.as_deref());
                drop(busy);
                after_driver_change(&host);
                wait_on_apple_driver(Duration::from_secs(15));
            }
            SideloadStep::StartApple => {
                launch_background(&host, "sideload").map_err(|e| format!("Apple's iPhone service could not be started: {e}"))?;
                if !wait_apple(Duration::from_secs(30)) {
                    return Err("Apple's iPhone service did not start. Open the Apple Devices app (or iTunes) and try again".into());
                }
                apple_came_up(&host, "sideload");
            }
        }
    }
    Err(STILL_BOUND.into())
}

/// The install screen's phone poll: a phone left on libusb0 (no mirror running) goes back to
/// Apple's driver in the background, so Apple's usbmux can list it. One at a time.
pub fn sideload_nudge() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.load(Ordering::SeqCst) {
        return;
    }
    let (f, _) = facts();
    if !matches!(sideload_step(&f), SideloadStep::Restore | SideloadStep::StartApple) || RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("wired-sideload-nudge".into()).spawn(|| {
        if let Err(e) = sideload_prepare(false) {
            note("sideload", &e);
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

fn the_host() -> Result<Host, String> {
    HOST.get().cloned().ok_or_else(|| "the app is still starting".to_string())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn usb_driver_status() -> Result<DriverView, String> {
    blocking(|| {
        let v = view();
        *LAST_VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some(v.clone());
        Ok(v)
    })
    .await
}

/// "Launch App": opens the Apple Devices app, its window included (the owner asked for it); its
/// usbmux follows, and the prompt closes when Apple's usbmux listens (looked for here for a
/// minute, then by the background re-check).
#[tauri::command]
pub async fn usb_driver_launch_app() -> Result<DriverView, String> {
    blocking(|| {
        let host = the_host()?;
        apple::launch_store_app().map_err(|e| i18n::tf("main.usbDriver.backend.appDidNotOpen", &[("error", &e)]))?;
        note("launch_app", "opened the Apple Devices app; its usbmux starts with it");
        set_note(i18n::t("main.usbDriver.backend.opening"));
        ACTING.store(true, Ordering::SeqCst);
        push_view();
        let _ = std::thread::Builder::new().name("wired-apple-launch".into()).spawn(move || {
            let up = wait_apple(Duration::from_secs(60));
            ACTING.store(false, Ordering::SeqCst);
            if up {
                apple_came_up(&host, "launch_app");
            } else {
                set_note(i18n::t("main.usbDriver.backend.serviceNotRunning"));
                push_view();
            }
        });
        Ok(view())
    })
    .await
}

/// "Install App": the Apple Devices app's Store page.
#[tauri::command]
pub async fn usb_driver_install_app() -> Result<DriverView, String> {
    blocking(|| {
        apple::open_store_page()?;
        note("install_app", "the Microsoft Store page of the Apple Devices app was opened");
        set_note(i18n::t("main.usbDriver.backend.installFromStore"));
        push_view();
        Ok(view())
    })
    .await
}

/// "Continue Anyways": this PC uses Tetherly's own driver from now on (remembered); the phone is
/// switched to libusb0 and csmuxd serves every cable feature.
#[tauri::command]
pub async fn usb_driver_continue() -> Result<DriverView, String> {
    blocking(|| {
        let host = the_host()?;
        usb::usbmux::set_mode(Mode::Csmuxd, true)?;
        ASK.store(false, Ordering::SeqCst);
        set_note("");
        note("continue_anyways", "this PC uses Tetherly's own driver now: the phone goes on libusb0 and csmuxd serves usbmux");
        push_view();
        let _ = std::thread::Builder::new().name("wired-own-driver".into()).spawn(move || {
            evaluate(&host, "own_driver_chosen", None);
            after_driver_change(&host);
        });
        Ok(view())
    })
    .await
}

/// The undo of "Continue Anyways": the phone goes back to Apple's driver (after a running screen
/// mirror stops) and Apple's usbmux serves the cable again.
#[tauri::command]
pub async fn usb_driver_use_apple() -> Result<DriverView, String> {
    blocking(|| {
        let host = the_host()?;
        usb::usbmux::set_mode(Mode::Apple, true)?;
        note("use_apple_driver", "this PC uses Apple's driver again");
        if host.live().iter().any(|f| f == "screen-mirror") {
            // the running mirror keeps the phone until it stops
            SESSION.fetch_add(1, Ordering::SeqCst);
            MIRROR.store(true, Ordering::SeqCst);
            gates_changed();
        }
        push_view();
        let _ = std::thread::Builder::new().name("wired-apple-driver".into()).spawn(move || {
            evaluate(&host, "apple_driver_chosen", None);
            apple_check(&host, "apple_driver_chosen");
            after_driver_change(&host);
        });
        Ok(view())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Facts {
        Facts {
            phone: true,
            shared: false,
            bound: false,
            own_driver: false,
            mirroring: false,
            apple_usbmux: true,
            package: true,
            tried: false,
            sideloading: false,
        }
    }

    #[test]
    fn sideload_gets_the_phone_on_apples_usbmux_first() {
        assert_eq!(sideload_step(&base()), SideloadStep::Ready);
        assert_eq!(sideload_step(&Facts { phone: false, ..base() }), SideloadStep::NoPhone);
        assert_eq!(sideload_step(&Facts { shared: true, bound: true, ..base() }), SideloadStep::NoPhone);
        assert_eq!(sideload_step(&Facts { apple_usbmux: false, ..base() }), SideloadStep::StartApple);
        // on Tetherly's driver: back to Apple's, the mirror stopped first when it holds the phone
        assert_eq!(sideload_step(&Facts { bound: true, ..base() }), SideloadStep::Restore);
        assert_eq!(sideload_step(&Facts { bound: true, own_driver: true, tried: true, ..base() }), SideloadStep::Restore);
        assert_eq!(sideload_step(&Facts { bound: true, mirroring: true, ..base() }), SideloadStep::StopMirror);
        assert_eq!(sideload_step(&Facts { mirroring: true, ..base() }), SideloadStep::StopMirror);
        // the own driver does not take the phone back to libusb0 under an install
        let o = Facts { own_driver: true, sideloading: true, ..base() };
        assert!(matches!(decide(&o).0, Plan::Wait(_)));
        assert_eq!(decide(&Facts { sideloading: false, ..o }).0, Plan::Bind);
    }

    #[test]
    fn apple_driver_by_default() {
        assert_eq!(decide(&base()).0, Plan::Apple);
        assert_eq!(decide(&Facts { phone: false, ..base() }).0, Plan::NoPhone);
        assert_eq!(decide(&Facts { apple_usbmux: false, ..base() }).0, Plan::NoAppleService);
        // never a switch to libusb0 at plug-in or startup, whatever runs
        for f in [base(), Facts { apple_usbmux: false, ..base() }, Facts { package: false, ..base() }] {
            assert_ne!(decide(&f).0, Plan::Bind);
        }
        // left on libusb0 with no mirror: back to Apple's driver, once
        assert_eq!(decide(&Facts { bound: true, ..base() }).0, Plan::Restore);
        assert_eq!(decide(&Facts { bound: true, apple_usbmux: false, ..base() }).0, Plan::Restore);
        assert!(matches!(decide(&Facts { bound: true, tried: true, ..base() }).0, Plan::Wait(_)));
    }

    #[test]
    fn wired_mirroring_is_the_only_switch() {
        let m = Facts { mirroring: true, ..base() };
        // switching: wait for it
        assert!(matches!(decide(&m).0, Plan::Wait(_)));
        // on libusb0: csmuxd serves the mirror, nothing is restored under it
        assert_eq!(decide(&Facts { bound: true, apple_usbmux: false, ..m.clone() }).0, Plan::Csmuxd);
        assert_eq!(decide(&Facts { bound: true, tried: true, ..m }).0, Plan::Csmuxd);
    }

    #[test]
    fn own_driver_binds_and_csmuxd_serves() {
        let o = Facts { own_driver: true, ..base() };
        assert_eq!(decide(&o).0, Plan::Bind);
        assert_eq!(decide(&Facts { apple_usbmux: false, ..o.clone() }).0, Plan::Bind);
        assert_eq!(decide(&Facts { bound: true, ..o.clone() }).0, Plan::Csmuxd);
        assert!(matches!(decide(&Facts { tried: true, ..o.clone() }).0, Plan::Wait(_)));
        assert!(matches!(decide(&Facts { package: false, ..o.clone() }).0, Plan::Wait(_)));
        // on libusb0 already: no package or earlier try is needed, and never restored
        assert_eq!(decide(&Facts { bound: true, package: false, tried: true, ..o }).0, Plan::Csmuxd);
    }

    #[test]
    fn the_route_follows_the_phones_driver() {
        // on libusb0 csmuxd serves, whatever put it there
        for f in [
            Facts { bound: true, mirroring: true, apple_usbmux: false, ..base() },
            Facts { bound: true, own_driver: true, ..base() },
            Facts { bound: true, ..base() },
        ] {
            assert_eq!(route(&f), Some(Mode::Csmuxd), "{f:?}");
        }
        // on Apple's driver Apple's usbmux serves, the own driver chosen or not
        for f in [base(), Facts { own_driver: true, ..base() }, Facts { mirroring: true, ..base() }] {
            assert_eq!(route(&f), Some(Mode::Apple), "{f:?}");
        }
        // gone or shared with WSL: the mode decides
        assert_eq!(route(&Facts { phone: false, ..base() }), None);
        assert_eq!(route(&Facts { shared: true, bound: true, ..base() }), None);
    }

    #[test]
    fn apple_usbmux_is_started_only_for_a_phone_on_apples_driver() {
        let down = Facts { apple_usbmux: false, ..base() };
        assert!(wants_apple(&down));
        for f in [
            base(),
            Facts { phone: false, ..down.clone() },
            Facts { shared: true, ..down.clone() },
            Facts { bound: true, ..down.clone() },
            Facts { own_driver: true, ..down.clone() },
            Facts { mirroring: true, ..down.clone() },
        ] {
            assert!(!wants_apple(&f), "{f:?}");
        }
    }

    #[test]
    fn a_phone_shared_with_wsl_keeps_its_driver() {
        for f in [
            Facts { shared: true, ..base() },
            Facts { shared: true, bound: true, ..base() },
            Facts { shared: true, own_driver: true, ..base() },
            Facts { shared: true, mirroring: true, bound: true, ..base() },
        ] {
            assert!(matches!(decide(&f).0, Plan::Wait(_)), "{f:?}");
        }
    }

    #[test]
    fn csmuxd_lets_go_of_a_phone_shared_with_wsl() {
        let id = r"USB\VID_05AC&PID_12A8\000081100000000000000002";
        let shared = Facts { shared: true, bound: true, ..base() };
        assert_eq!(wsl_hold(&shared, Some(id)), WslHold::Hold("000081100000000000000002".into()));
        // no serial in the id: any Apple device
        assert_eq!(wsl_hold(&shared, Some(r"USB\VID_05AC&PID_12A8\5&1A2B3C&0&7")), WslHold::Hold("*".into()));
        assert_eq!(wsl_hold(&shared, None), WslHold::Hold("*".into()));
        // back on libusb0 unshared (or on any driver, unshared): served again
        assert_eq!(wsl_hold(&Facts { bound: true, ..base() }, Some(id)), WslHold::Release);
        assert_eq!(wsl_hold(&base(), Some(id)), WslHold::Release);
        // gone from USB (usbipd's attach re-plugs it): the hold stays as it is
        assert_eq!(wsl_hold(&Facts { phone: false, shared: false, ..base() }, None), WslHold::Unchanged);
        // the plan leaves its driver alone meanwhile
        assert!(matches!(decide(&shared).0, Plan::Wait(_)));
    }

    #[test]
    fn a_mirror_switch_keeps_the_watcher_out_for_a_while() {
        assert!(mirror_switch_left().is_none());
        mirror_switch_started();
        assert!(mirror_switch_left().is_some_and(|d| d <= MIRROR_SWITCH));
        *MIRROR_SWITCH_AT.lock().unwrap() = Instant::now().checked_sub(MIRROR_SWITCH + Duration::from_secs(1));
        assert!(mirror_switch_left().is_none());
    }

    #[test]
    fn reasons_are_plain_text() {
        for r in [SETUP_FIRST, MIRROR_SWITCHING] {
            assert!(!r.contains('\u{2014}') && !r.contains('\u{2013}'));
        }
        let mut all = Vec::new();
        for own_driver in [false, true] {
            for mirroring in [false, true] {
                for f in [
                    base(),
                    Facts { phone: false, ..base() },
                    Facts { shared: true, ..base() },
                    Facts { bound: true, ..base() },
                    Facts { bound: true, tried: true, ..base() },
                    Facts { apple_usbmux: false, ..base() },
                    Facts { package: false, ..base() },
                    Facts { tried: true, ..base() },
                ] {
                    all.push(Facts { own_driver, mirroring, ..f });
                }
            }
        }
        for f in all {
            let (_, r) = decide(&f);
            assert!(!r.is_empty() && !r.contains('\u{2014}') && !r.contains('\u{2013}'), "{f:?}");
        }
    }
}
