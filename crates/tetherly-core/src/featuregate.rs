//! The one place that decides whether a feature may start, from the data link (`datalink`
//! crate): which transports are up, which is active, and the `availability` set.
//! Features never look at the cable, Bluetooth or bandwidth themselves; the host asks [`check`]
//! at Start (before any `before_start` step) and every row carries the result.
//!
//! Gates are per feature, so a feature's rows share one: Screen audio is a row of screen-mirror
//! (the same QuickTime capture, audio only) and AirPlay audio a row of airplay.
//!
//! Requirements: screen mirror and screen audio need the phone on USB (the link's cable up, or
//! the phone on Apple's driver or Tetherly's, [`crate::wired::cable_present`]; whatever is active:
//! picture and sound are Apple's USB capture, not the link); AirPlay (both rows) needs Wi-Fi up;
//! neither needs Bluetooth, which only adds remote control. Phone needs any of Bluetooth, the
//! cable or Wi-Fi; without the phone on Bluetooth it is contacts only (`Gate::limited`). Camera
//! is refused while Bluetooth is the only link; the
//! rest start with anything, nothing up included (a link feature then reports `no_transport` on
//! its row). A running row is never stopped from here: its channel ends `moved` and the feature
//! reopens through the link.
//!
//! Before setup is complete every feature but the helpers is held ("Finish setup first"), except
//! the one setup itself starts for its own grant check while that step runs ([`setup_probe`]).
//!
//! Event `features://gate` (payload: `Vec<Gate>`, one per feature) whenever any gate
//! changes.

use crate::ui::App;
use std::sync::RwLock;

use datalink::{Event, Kind, Link, TransportId};
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;

/// Feature id to the data link service it opens. Features not listed talk to iOS's own services
/// (ANCS/AMS, HFP, HID over GATT, A2DP over Bluetooth; AirPlay over Wi-Fi), not to the Tetherly
/// app, so they are `native`.
const SERVICES: &[(&str, &str)] = &[
    ("camera", "camera"),
    ("screen-mirror", "screen"),
    ("microphone", "microphone"),
    ("clipboard", "clipboard"),
    ("files-windows", "files"),
    ("device-status", "status"),
    ("contacts", "contacts"),
    ("photos", "photos"),
];

/// What a feature needs, from the feature table ("bluetooth" is this PC's radio on, or the link
/// on Bluetooth; "wired" and "wifi" are those link transports up):
/// screen wired or wifi (remote control in it BT and (wired or wifi)), notifications and media
/// BT, phone BT or wired or wifi (calls only with BT), clipboard and general info any of the
/// three, camera, files, photos and microphone wired or wifi.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement {
    /// Always allowed (helpers such as csmuxd, and the hosted network, which needs no phone).
    Any,
    /// This PC's Bluetooth radio on.
    Bluetooth,
    /// Bluetooth and (wired or wifi).
    BluetoothAndFast,
    /// Bluetooth, or wired or wifi. Starting still needs the radio: the row is the calls.
    BluetoothOrFast,
    /// The cable up: QuickTime capture is Apple's USB protocol.
    Wired,
    /// Wi-Fi up: AirPlay is the phone's own Wi-Fi protocol.
    Wifi,
    /// Any link up (bluetooth, wired or wifi).
    AnyLink,
    /// Wired or wifi up; refused while Bluetooth is the only link.
    Fast,
}

/// Features that use their link service on Wi-Fi only. General info reads lockdown (AMDS) on the
/// cable and the phone's own GATT services on Bluetooth, so it is native unless Wi-Fi is active.
const WIFI_ONLY: &[&str] = &["device-status"];

const REQUIREMENTS: &[(&str, Requirement)] = &[
    ("remote-control", Requirement::BluetoothAndFast),
    // the screen mirrors without Bluetooth; only remote control needs it
    ("screen-mirror", Requirement::Wired),
    ("airplay", Requirement::Wifi),
    ("notifications", Requirement::Bluetooth),
    ("bluetooth-speaker", Requirement::Bluetooth),
    // over the cable or Wi-Fi alone the Phone window is contacts only
    ("phone-calls", Requirement::BluetoothOrFast),
    ("contacts", Requirement::AnyLink),
    ("clipboard", Requirement::AnyLink),
    // files and photos need the cable or Wi-Fi (too slow over Bluetooth)
    ("files-windows", Requirement::Fast),
    ("photos", Requirement::Fast),
    ("device-status", Requirement::AnyLink),
    // the microphone needs the cable or Wi-Fi (over the Bluetooth data link it floods it)
    ("microphone", Requirement::Fast),
    ("camera", Requirement::Fast),
    // this PC's own Wi-Fi network: no phone link, and none needed to start it (it is how the
    // phone gets onto Wi-Fi with this PC)
    ("hosted-network", Requirement::Any),
];

pub fn service(feature: &str) -> Option<&'static str> {
    SERVICES.iter().find(|(f, _)| *f == feature).map(|(_, s)| *s)
}

pub fn requirement(feature: &str) -> Requirement {
    REQUIREMENTS.iter().find(|(f, _)| *f == feature).map_or(Requirement::Any, |(_, r)| *r)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    /// Native Bluetooth or Wi-Fi to iOS itself; the link does not matter.
    Native,
    /// What the feature needs is up.
    Ready,
    /// Nothing is up; the feature may start and reports it itself.
    NoTransport,
    /// Only Bluetooth is up and the feature needs the cable or Wi-Fi.
    Bandwidth,
    /// The feature needs the cable transport up.
    NeedsCable,
    /// The feature uses this PC's Bluetooth and the radio is off or missing.
    NeedsBluetooth,
    /// The feature needs Wi-Fi up.
    NeedsWifi,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Gate {
    pub feature: String,
    /// The data link service; None for native features.
    pub service: Option<&'static str>,
    pub requires: Requirement,
    pub link: LinkState,
    /// The link's active transport (`{kind, name?}`), None when nothing is up.
    pub transport: Option<TransportId>,
    /// Start is allowed. Bluetooth services may start with only the radio on: they are what
    /// connects to the phone.
    pub allowed: bool,
    /// Why Start is refused.
    pub reason: Option<String>,
    /// The card is available: every link it needs has the phone connected and answering.
    pub ready: bool,
    /// Why the card is unavailable (`link` names the same).
    pub held: Option<String>,
    /// The phone is connected over Bluetooth: an authenticated session with it (ANCS subscribed,
    /// remote control subscribed, HFP up) or the data link on Bluetooth ([`crate::btsession`]).
    /// Windows' own Connected does not count. Same for every gate; the status bar's Bluetooth chip.
    pub phone_bt: bool,
    /// The phone is on the cable: on USB under Apple's driver or Tetherly's (a driver switch
    /// included), or the data link's cable up; never while the setup gate holds the cable. Same
    /// for every gate; the status bar's Wired chip and "Connected to".
    pub phone_wired: bool,
    /// This PC's Bluetooth radio is on. Same for every gate; with setup complete and no
    /// Bluetooth session it offers "Pair Bluetooth".
    pub bt_radio: bool,
    /// The card is available but cut down, and why: Phone without Bluetooth is contacts only,
    /// the screen without Bluetooth has no remote control.
    pub limited: Option<String>,
}

pub static CALLS_NEED_BT: std::sync::LazyLock<&'static str> = std::sync::LazyLock::new(|| i18n::t("phone.callsNeedBt"));
pub static REMOTE_NEEDS_BT: std::sync::LazyLock<&'static str> = std::sync::LazyLock::new(|| i18n::t("statusbar.remoteNeedsBt"));

#[derive(Clone, Default, PartialEq)]
struct View {
    active: Option<TransportId>,
    up: Vec<TransportId>,
    refused: Vec<String>,
    /// The phone is on USB (either driver, [`crate::wired::cable_present`]) and the setup gate
    /// lets the cable be used. The link's cable may be down meanwhile (a driver switch).
    cable: bool,
}

static VIEW: RwLock<View> = RwLock::new(View { active: None, up: Vec::new(), refused: Vec::new(), cable: false });

/// This PC's Bluetooth radio is on. Seeded at start, then follows the radio's StateChanged event.
static BT_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn bt_on() -> bool {
    BT_ON.load(std::sync::atomic::Ordering::SeqCst) && !no_bluetooth()
}

/// `TETHERLY_NO_BLUETOOTH=1` (the mock phone sets it): every feature that needs this PC's
/// Bluetooth is refused as with the radio off, so nothing reaches a real phone over Bluetooth.
pub(crate) fn no_bluetooth() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("TETHERLY_NO_BLUETOOTH").is_some_and(|v| !v.is_empty() && v != "0"))
}

const PHONE_NAME_HINT: &str = "iphone";

fn view() -> View {
    let mut v = VIEW.read().unwrap_or_else(|e| e.into_inner()).clone();
    v.cable = cable_now();
    v
}

/// The phone on USB counts only where the setup gate lets the cable be used: before setup is
/// complete, and not in wired mode, nothing is connected.
fn cable_now() -> bool {
    crate::wired::cable_present() && Link::get().is_some_and(|l| l.allowed(Kind::Wired))
}

fn evaluate(feature: &str, v: &View) -> Gate {
    let g = held_by_setup(evaluate_with(feature, v, bt_on(), crate::btsession::any_row()), bluetooth::gate::complete(), probing(feature));
    // the clean re-pair's run opens the gate for itself once it has the new bond
    held_by_stale(g, bluetooth::gate::stale_hold() && !bluetooth::gate::open(), probing(feature))
}

/// The iPhone forgot this PC while Windows kept the bond ([`bluetooth::gate::set_stale_hold`]):
/// the features that only run on the phone's Bluetooth (notifications, the speaker, remote
/// control) are held until the clean re-pair has a new bond, so none of them connects with the
/// old keys (each such connect is a pairing prompt on the iPhone). The rest keep the cable and
/// Wi-Fi.
fn held_by_stale(mut g: Gate, stale: bool, probe: bool) -> Gate {
    if stale && !probe && matches!(g.requires, Requirement::Bluetooth | Requirement::BluetoothAndFast) {
        let why = i18n::t("statusbar.pairingAgain").to_string();
        g.allowed = false;
        g.reason = Some(why.clone());
        g.ready = false;
        g.held = Some(why);
        g.limited = None;
        g.phone_bt = false;
    }
    g
}

/// Features the setup run starts for its own check of a grant (the ANCS subscription), only
/// while that step runs.
static SETUP_PROBE: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

/// Lets `feature` start for setup's own check (`on`), or ends that.
pub fn setup_probe(feature: &'static str, on: bool) {
    let mut p = SETUP_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    p.retain(|f| *f != feature);
    if on {
        p.push(feature);
    }
}

pub fn probing(feature: &str) -> bool {
    SETUP_PROBE.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|f| *f == feature)
}

/// Held only because setup is not complete.
pub fn setup_held(feature: &str) -> bool {
    check(feature).reason.as_deref() == Some(bluetooth::gate::held_text())
}

/// Nothing starts before setup is complete, Bluetooth or not (a Bluetooth feature
/// would pair on its own, the others would talk to an app not set up). Only the helpers
/// (`Requirement::Any`, csmuxd) run, and setup's own probe while its step runs.
fn held_by_setup(mut g: Gate, complete: bool, probe: bool) -> Gate {
    // the phone counts as connected only once setup is complete: a Bluetooth connection during
    // setup is the pairing, not a link (the status bar says not connected)
    if !complete {
        g.phone_bt = false;
    }
    if g.requires != Requirement::Any && !complete && !probe {
        let why = bluetooth::gate::held_text().to_string();
        g.allowed = false;
        g.reason = Some(why.clone());
        g.ready = false;
        g.held = Some(why);
        g.limited = None;
    }
    g
}

/// What holds `feature` back when "bluetooth" counts as `bt`.
fn decide(feature: &str, v: &View, bt: bool, radio: bool) -> Option<(LinkState, String)> {
    let service = service(feature);
    let has = |k: Kind| v.up.iter().any(|t| t.kind == k);
    let (wired, wifi) = (has(Kind::Wired), has(Kind::Wifi));
    // the screen mirror is Apple's USB capture: the phone on USB is all it needs, the link's
    // cable up or not (a mirror session takes the phone to libusb0 and back)
    let on_usb = wired || v.cable;
    let refused = service.is_some_and(|s| v.refused.iter().any(|r| r == s));
    let no_bt = || {
        let why = if radio { i18n::t("statusbar.unavailable.notOnBluetooth") } else { i18n::t("statusbar.unavailable.bluetoothOff") };
        (LinkState::NeedsBluetooth, why.to_string())
    };
    let no_fast = || (LinkState::Bandwidth, i18n::t("statusbar.unavailable.needsFast").to_string());
    match requirement(feature) {
        Requirement::Any => None,
        Requirement::Bluetooth | Requirement::BluetoothAndFast if !bt => Some(no_bt()),
        Requirement::BluetoothAndFast if !(wired || wifi) => Some(no_fast()),
        Requirement::BluetoothOrFast if !(bt || wired || wifi) => {
            Some((LinkState::NoTransport, i18n::t("statusbar.unavailable.noTransport").to_string()))
        }
        Requirement::Wired if !on_usb => Some((LinkState::NeedsCable, i18n::t("statusbar.unavailable.needsCable").to_string())),
        Requirement::Wifi if !wifi => Some((LinkState::NeedsWifi, i18n::t("statusbar.unavailable.needsWifi").to_string())),
        // general info also reads the phone's own GATT services over Bluetooth
        Requirement::AnyLink if v.up.is_empty() && !(feature == "device-status" && bt) => {
            Some((LinkState::NoTransport, i18n::t("statusbar.unavailable.notConnected").to_string()))
        }
        Requirement::Fast if !(wired || wifi) || refused => Some(no_fast()),
        _ => None,
    }
}

/// `sessions`: a row has an authenticated Bluetooth session with the phone ([`crate::btsession`]).
fn evaluate_with(feature: &str, v: &View, radio: bool, sessions: bool) -> Gate {
    let service = service(feature);
    let link = v.up.iter().any(|t| t.kind == Kind::Bluetooth);
    let phone_bt = crate::btsession::connected(crate::btsession::Sessions { ancs: sessions, link, ..Default::default() });
    // starting needs only the radio (the service makes the connection); the card needs the phone
    let mut start = decide(feature, v, radio || phone_bt, radio);
    // the phone row is the calls (HFP): it starts only with Bluetooth, contacts start on their own
    if requirement(feature) == Requirement::BluetoothOrFast && start.is_none() && !(radio || phone_bt) {
        start = Some((LinkState::NeedsBluetooth, i18n::t("statusbar.unavailable.callsNeedBt").to_string()));
    }
    // the PC is a speaker from its card with any Bluetooth session (the status bar's "on
    // Bluetooth": A2DP needs the phone connected, not the data link), never on a call
    if feature == crate::speakerpolicy::FEATURE && start.is_none() {
        start = crate::speakerpolicy::refusal(phone_bt)
            .map(|r| (LinkState::Native, r.to_string()));
    }
    let shown = decide(feature, v, phone_bt, radio);
    let limited = match requirement(feature) {
        _ if shown.is_some() || phone_bt => None,
        Requirement::BluetoothOrFast => Some(CALLS_NEED_BT.to_string()),
        Requirement::Wired | Requirement::Wifi => Some(REMOTE_NEEDS_BT.to_string()),
        _ => None,
    };
    let link = match &shown {
        Some((l, _)) => *l,
        None if service.is_none() => LinkState::Native,
        None if WIFI_ONLY.contains(&feature) && v.active.as_ref().map(|t| t.kind) != Some(Kind::Wifi) => LinkState::Native,
        None => LinkState::Ready,
    };
    Gate {
        feature: feature.to_string(),
        service,
        requires: requirement(feature),
        link,
        transport: v.active.clone(),
        allowed: start.is_none(),
        reason: start.map(|(_, r)| r),
        ready: shown.is_none(),
        held: shown.map(|(_, r)| r),
        phone_bt,
        phone_wired: v.cable || v.up.iter().any(|t| t.kind == Kind::Wired),
        bt_radio: radio,
        limited,
    }
}

/// The gate for one feature, from the last link state seen.
pub fn check(feature: &str) -> Gate {
    evaluate(feature, &view())
}

/// Every feature in the registry, hidden ones included.
pub fn all() -> Vec<Gate> {
    let v = view();
    crate::features::registry().iter().map(|f| evaluate(f.spec().id, &v)).collect()
}

fn refresh(link: &Link) {
    let s = link.status();
    let v = View { active: s.active, up: s.transports.into_iter().filter_map(|t| t.transport).collect(), refused: s.refused, cable: false };
    *VIEW.write().unwrap_or_else(|e| e.into_inner()) = v;
}

/// Follows the link's events and emits `features://gate` on every change. Call once from the
/// app's setup, after `datalinkcmds::start`.
static LAST: std::sync::Mutex<Option<Vec<Gate>>> = std::sync::Mutex::new(None);

/// Recomputes every gate and, when any changed, tells the page and the cards.
fn republish(h: &App) {
    let now = all();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&now) {
        let _ = h.emit("features://gate", &now);
        *last = Some(now);
        drop(last);
        crate::uiwin::on_gates(h);
        crate::mirrorwin::on_gates(h);
        crate::speakerpolicy::enforce(h);
        crate::speakerpolicy::spawn_apply(h);
    }
}

/// For a state outside the link that a gate reads (the speaker's window and call state).
pub(crate) fn republish_now(h: &App) {
    republish(h);
}

/// Set by [`start`]: recomputes and sends the gates. Through a hook so the screen mirror's
/// `before_start` (reachable from the registry in unit tests) links no window code.
static REPUBLISH: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// The phone on USB came or went ([`crate::wired::cable_present`]), or the setup gate on the
/// cable changed: every gate is recomputed and sent when one changed.
pub fn cable_changed() {
    if let Some(f) = REPUBLISH.get() {
        f();
    }
}

/// A Bluetooth session with the phone came or went ([`crate::btsession`]).
pub fn bt_changed() {
    if let Some(f) = REPUBLISH.get() {
        f();
    }
}

/// Seeds the radio state and follows its StateChanged event (no polling). The subscription
/// lives as long as the process.
fn watch_radio(h: App) {
    let _ = std::thread::Builder::new().name("bt-radio-gate".into()).spawn(move || {
        let _ = bluetooth::com::init_mta();
        let state = bluetooth::adapter::radio_state();
        BT_ON.store(matches!(state, Ok(bluetooth::adapter::RadioState::On)), std::sync::atomic::Ordering::SeqCst);
        republish(&h);
        let h2 = h.clone();
        match bluetooth::adapter::subscribe_radio_state(move |on| {
            BT_ON.store(on, std::sync::atomic::Ordering::SeqCst);
            if on {
                bluetooth::retry::kick(bluetooth::retry::Source::Event, "radio on");
            }
            republish(&h2);
        }) {
            Ok(Some(sub)) => std::mem::forget(sub),
            Ok(None) => {}
            Err(e) => eprintln!("bluetooth radio watch: {e}"),
        }
        watch_phone(h);
    });
}

/// Windows' Bluetooth records changed. Its Connected is not read here: Bluetooth counts as
/// connected only with a session ([`crate::btsession`]).
fn recheck_phone(h: &App) {
    // a pairing came or went: a lost bond makes setup incomplete again
    crate::pairflow::refresh_complete(h);
    // a pairing came: wired mode ends once Tetherly's phone is bonded over Bluetooth
    crate::pairflow::end_wired_if_bonded("bluetooth changed");
    republish(h);
}

/// The phone's Bluetooth records: rechecked on every connection, pairing, radio or carrier event.
fn watch_phone(h: App) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    match bluetooth::coord::watch(PHONE_NAME_HINT, move || {
        let _ = tx.send(());
    }) {
        Ok(w) => std::mem::forget(w),
        Err(e) => eprintln!("bluetooth phone watch: {e}"),
    }
    let _ = std::thread::Builder::new().name("bt-phone-gate".into()).spawn(move || {
        let _ = bluetooth::com::init_mta();
        recheck_phone(&h);
        while rx.recv().is_ok() {
            // a burst of events is one recheck
            while rx.try_recv().is_ok() {}
            // the phone's connection showing up wakes waiting connects at once
            if bluetooth::coord::connected_now(PHONE_NAME_HINT) {
                bluetooth::retry::kick(bluetooth::retry::Source::Watcher, "the phone connected");
            }
            recheck_phone(&h);
        }
    });
}

/// Follows the link's events and the PC's Bluetooth radio, and emits `features://gate` on every
/// change. Call once from the app's setup, after `datalinkcmds::start`.
pub fn start(app: &App) {
    let h = app.clone();
    let _ = REPUBLISH.set(Box::new(move || republish(&h)));
    let link = Link::global();
    let mut rx = link.events();
    // seeded after subscribing, so a change in between is not lost
    refresh(link);
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(all());
    watch_radio(app.clone());
    let h = app.clone();
    crate::rt::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Event::Probe { .. } | Event::Speed { .. } | Event::Failed { .. } | Event::Reach { .. } | Event::PhoneNet { .. } | Event::Rechecking { .. } | Event::Workflow { .. }) => continue,
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
            refresh(link);
            republish(&h);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(active: Kind, also: &[Kind], refused: &[&str]) -> View {
        let mut up = vec![TransportId::of(active)];
        up.extend(also.iter().map(|k| TransportId::of(*k)));
        View { active: Some(TransportId::of(active)), up, refused: refused.iter().map(|s| s.to_string()).collect(), cable: false }
    }

    /// The card is available with the phone connected over Bluetooth (`bt`) or not.
    fn ok(f: &str, v: &View, bt: bool) -> bool {
        evaluate_with(f, v, true, bt).ready
    }

    #[test]
    fn the_phone_on_usb_is_wired_whatever_its_driver_and_the_link() {
        // a driver switch drops the link's cable: Wi-Fi alone is left, the phone still on USB
        let wifi = on(Kind::Wifi, &[], &[]);
        let g = evaluate_with("screen-mirror", &wifi, true, true);
        assert!(!g.allowed && !g.phone_wired, "{g:?}");
        let usb = View { cable: true, ..wifi.clone() };
        let g = evaluate_with("screen-mirror", &usb, true, true);
        assert!(g.allowed && g.ready && g.phone_wired, "{g:?}");
        assert_eq!(g.transport, Some(TransportId::of(Kind::Wifi)), "the active link is left as it is");
        // the status says wired for every gate; the link's features still need the link's cable
        assert!(evaluate_with("camera", &usb, true, true).phone_wired);
        let nothing = View { cable: true, ..View::default() };
        assert!(!evaluate_with("camera", &nothing, true, true).ready);
        assert!(evaluate_with("screen-mirror", &nothing, true, true).ready);
        // the link's cable up is wired too
        assert!(evaluate_with("contacts", &on(Kind::Wired, &[], &[]), true, false).phone_wired);
        assert!(!evaluate_with("contacts", &View::default(), true, false).phone_wired);
    }

    #[test]
    fn the_cable_shows_through_a_driver_switch_but_not_after_an_unplug() {
        use crate::wired::cable_shown;
        // on USB under either driver
        assert!(cable_shown(true, false, false));
        // gone during a driver switch's re-plug: still connected
        assert!(cable_shown(false, true, true));
        // gone with no switch: an unplug
        assert!(!cable_shown(false, true, false));
        // a phone that was never there is not made up by a switch
        assert!(!cable_shown(false, false, true));
    }

    #[test]
    fn nothing_starts_before_setup_completes() {
        let v = on(Kind::Wired, &[Kind::Wifi], &[]);
        for f in crate::features::registry().iter().map(|f| f.spec().id) {
            let open = held_by_setup(evaluate_with(f, &v, true, true), true, false);
            let held = held_by_setup(evaluate_with(f, &v, true, true), false, false);
            // never connected before setup completes, even with the phone on Bluetooth
            assert!(open.phone_bt && !held.phone_bt, "{f}");
            if requirement(f) == Requirement::Any {
                // csmuxd serves the cable itself, setup or not
                assert_eq!(open, Gate { phone_bt: true, ..held }, "{f}");
                continue;
            }
            assert!(!held.allowed && !held.ready, "{f}");
            assert_eq!(held.reason.as_deref(), Some(bluetooth::gate::held_text()), "{f}");
            assert_eq!(held.held.as_deref(), Some(bluetooth::gate::held_text()), "{f}");
            // once complete the link rules alone decide
            assert_eq!(open, evaluate_with(f, &v, true, true), "{f}");
        }
    }

    #[test]
    fn a_forgotten_bond_holds_only_the_bluetooth_features() {
        let v = on(Kind::Wired, &[Kind::Bluetooth], &[]);
        for f in ["notifications", "bluetooth-speaker", "remote-control"] {
            let g = held_by_stale(evaluate_with(f, &v, true, true), true, false);
            assert!(!g.allowed && !g.ready && !g.phone_bt, "{f}");
            assert_eq!(g.reason.as_deref(), Some(i18n::t("statusbar.pairingAgain")), "{f}");
            // the re-pair's own probe goes through
            let open = evaluate_with(f, &v, true, true);
            assert_eq!(held_by_stale(open.clone(), true, true), open, "{f}");
        }
        // the cable and Wi-Fi features keep running
        for f in ["contacts", "phone-calls", "files-windows", "clipboard", "device-status"] {
            let open = evaluate_with(f, &v, true, true);
            assert_eq!(held_by_stale(open.clone(), true, false), open, "{f}");
        }
        assert_eq!(held_by_stale(evaluate_with("notifications", &v, true, true), false, false), evaluate_with("notifications", &v, true, true));
    }

    #[test]
    fn only_setups_own_probe_starts_before_completion() {
        let v = on(Kind::Bluetooth, &[], &[]);
        let probed = held_by_setup(evaluate_with("notifications", &v, true, true), false, true);
        assert!(probed.allowed && probed.reason.is_none());
        // a probe of one feature lets nothing else through
        assert!(!held_by_setup(evaluate_with("contacts", &v, true, true), false, false).allowed);
        setup_probe("notifications", true);
        assert!(probing("notifications") && !probing("contacts"));
        setup_probe("notifications", true);
        setup_probe("notifications", false);
        assert!(!probing("notifications"));
    }

    #[test]
    fn bluetooth_services_start_with_the_radio_but_show_with_the_phone() {
        let wired = on(Kind::Wired, &[], &[]);
        let g = evaluate_with("notifications", &wired, true, false);
        assert!(g.allowed && !g.ready);
        assert_eq!(g.link, LinkState::NeedsBluetooth);
        assert!(!evaluate_with("notifications", &wired, false, false).allowed);
        assert!(evaluate_with("notifications", &wired, false, true).ready);
        // the data link on Bluetooth counts as the phone on Bluetooth
        assert!(evaluate_with("notifications", &on(Kind::Bluetooth, &[], &[]), true, false).ready);
    }

    /// The feature table, card by card.
    #[test]
    fn owner_table() {
        let none = View::default();
        let wired = on(Kind::Wired, &[], &[]);
        let wifi = on(Kind::Wifi, &[], &[]);
        let bt = on(Kind::Bluetooth, &[], &["camera", "screen"]);
        // 1 screen: wired or wifi, Bluetooth or not; remote control in it BT and (wired or wifi)
        assert!(ok("remote-control", &wired, true) && ok("remote-control", &wifi, true));
        assert!(!ok("remote-control", &wired, false) && !ok("remote-control", &bt, true) && !ok("remote-control", &none, true));
        assert!(ok("screen-mirror", &wired, true) && ok("screen-mirror", &wired, false) && !ok("screen-mirror", &wifi, true));
        assert!(ok("airplay", &wifi, true) && ok("airplay", &wifi, false) && !ok("airplay", &wired, true));
        // 2, 3 notifications and media: BT
        assert!(ok("notifications", &none, true) && !ok("notifications", &wired, false));
        // 4 phone: BT or wired or wifi (calls only with BT)
        assert!(ok("phone-calls", &wired, true) && ok("phone-calls", &wired, false) && ok("phone-calls", &wifi, false));
        assert!(ok("phone-calls", &none, true) && ok("phone-calls", &bt, false) && !ok("phone-calls", &none, false));
        assert_eq!(evaluate_with("phone-calls", &none, true, false).link, LinkState::NoTransport);
        // 5-8, 10: any link
        for f in ["clipboard", "contacts"] {
            assert!(ok(f, &bt, false) && ok(f, &wired, false) && ok(f, &wifi, false), "{f}");
            assert!(!ok(f, &none, true), "{f}");
            assert_eq!(evaluate_with(f, &none, true, true).link, LinkState::NoTransport, "{f}");
        }
        assert!(ok("device-status", &none, true) && !ok("device-status", &none, false));
        // 6, 7, 9 files, photos and camera: wired or wifi
        for f in ["files-windows", "photos", "camera", "microphone"] {
            assert!(ok(f, &wired, false) && ok(f, &wifi, false), "{f}");
            assert!(!ok(f, &on(Kind::Bluetooth, &[], &[]), true), "{f}");
        }
        assert!(ok("camera", &wired, false) && ok("camera", &wifi, false));
        assert!(!ok("camera", &bt, true) && !ok("camera", &none, true));
        assert_eq!(evaluate_with("camera", &on(Kind::Bluetooth, &[], &[]), true, true).link, LinkState::Bandwidth);
    }

    /// The audio-only rows ride their feature's gate.
    #[test]
    fn audio_rows_share_their_features_gate() {
        let feature_of = |row: &str| {
            crate::features::registry().iter().map(|f| f.spec()).find(|s| s.rows().iter().any(|v| v.id == row)).map(|s| s.id)
        };
        assert_eq!(feature_of("screen-audio"), Some("screen-mirror"));
        assert_eq!(feature_of("airplay-audio"), Some("airplay"));
    }

    /// The Bluetooth Speaker card starts on any Bluetooth session with the phone.
    #[test]
    fn speaker_card_starts_on_bluetooth() {
        let g = evaluate_with("bluetooth-speaker", &on(Kind::Bluetooth, &[], &[]), true, true);
        assert!(g.ready && g.allowed);
        let none = evaluate_with("bluetooth-speaker", &on(Kind::Wired, &[], &[]), true, false);
        assert!(!none.allowed);
    }

    /// Over the cable or Wi-Fi alone the Phone card is contacts only; with the phone on
    /// Bluetooth it is the full Phone.
    #[test]
    fn phone_without_bluetooth_is_contacts_only() {
        for v in [on(Kind::Wired, &[], &[]), on(Kind::Wifi, &[], &[]), on(Kind::Wired, &[Kind::Wifi], &[])] {
            let g = evaluate_with("phone-calls", &v, true, false);
            assert!(g.ready && g.held.is_none());
            assert_eq!(g.limited.as_deref(), Some(*CALLS_NEED_BT));
            // the calls row starts with the radio on (it is what connects)
            assert!(g.allowed);
            let full = evaluate_with("phone-calls", &v, true, true);
            assert!(full.ready && full.limited.is_none());
        }
        // the data link on Bluetooth is the phone on Bluetooth
        assert!(evaluate_with("phone-calls", &on(Kind::Bluetooth, &[], &[]), true, false).limited.is_none());
        // the radio off: the card shows contacts, but the calls row never starts
        let off = evaluate_with("phone-calls", &on(Kind::Wired, &[], &[]), false, false);
        assert!(off.ready && !off.allowed);
        assert_eq!(off.limited.as_deref(), Some(*CALLS_NEED_BT));
        // contacts start on any link
        assert!(evaluate_with("contacts", &on(Kind::Wired, &[], &[]), false, false).allowed);
    }

    /// The screen mirrors without Bluetooth; remote control in it waits for Bluetooth.
    #[test]
    fn screen_without_bluetooth_has_no_remote_control() {
        let wired = on(Kind::Wired, &[], &[]);
        let wifi = on(Kind::Wifi, &[], &[]);
        for (f, v) in [("screen-mirror", &wired), ("airplay", &wifi)] {
            let g = evaluate_with(f, v, false, false);
            assert!(g.ready && g.allowed, "{f}");
            assert_eq!(g.limited.as_deref(), Some(*REMOTE_NEEDS_BT), "{f}");
            assert!(evaluate_with(f, v, true, true).limited.is_none(), "{f}");
        }
        let rc = evaluate_with("remote-control", &wired, true, false);
        assert!(!rc.ready && rc.limited.is_none());
        assert_eq!(rc.link, LinkState::NeedsBluetooth);
        // Bluetooth comes up during the session: remote control is ready, nothing is limited
        assert!(evaluate_with("remote-control", &wired, true, true).ready);
        // a held card is never limited
        assert!(evaluate_with("screen-mirror", &wifi, false, false).limited.is_none());
        assert!(held_by_setup(evaluate_with("phone-calls", &wired, true, false), false, false).limited.is_none());
    }

    /// Bluetooth alone runs none of the screen; the speaker is its own card.
    #[test]
    fn screen_on_bluetooth_alone_is_nothing() {
        let bt = on(Kind::Bluetooth, &[], &[]);
        assert!(!ok("screen-mirror", &bt, true) && !ok("airplay", &bt, true) && !ok("remote-control", &bt, true));
        assert!(ok("bluetooth-speaker", &bt, true));
        assert!(!ok("bluetooth-speaker", &on(Kind::Wired, &[], &[]), false));
    }

    #[test]
    fn screen_needs_the_cable_up_not_active() {
        assert!(ok("screen-mirror", &on(Kind::Wifi, &[Kind::Wired], &[]), true), "wifi active, cable up");
        assert_eq!(evaluate_with("screen-mirror", &on(Kind::Wifi, &[], &[]), true, true).link, LinkState::NeedsCable);
    }

    #[test]
    fn general_info_uses_the_app_on_wifi_only() {
        let g = |v: &View| evaluate_with("device-status", v, true, true);
        assert_eq!(g(&on(Kind::Wifi, &[], &[])).link, LinkState::Ready);
        assert_eq!(g(&on(Kind::Wired, &[Kind::Wifi], &[])).link, LinkState::Native);
        assert_eq!(g(&on(Kind::Bluetooth, &[], &[])).link, LinkState::Native);
        assert_eq!(g(&View::default()).service, Some("status"));
    }

    #[test]
    fn every_feature_has_a_requirement_or_is_a_helper() {
        for f in crate::features::registry() {
            let id = f.spec().id;
            assert!(REQUIREMENTS.iter().any(|(r, _)| *r == id) || id == "csmuxd", "{id}");
        }
    }
}
