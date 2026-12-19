//! The automatic Bluetooth request: no button. Once setup is complete, while the Bluetooth link
//! to the phone is not up, a background thread (woken by data link ups and downs and radio
//! changes, and every [`RETRY`]) decides what to do ([`decide`]):
//!
//! - a cable or Wi-Fi link to the phone is up (the last link used was not Bluetooth): the
//!   request goes to the phone over it (data link frame `pair_bt`) once per outage. The phone
//!   turns its Bluetooth on (it asks the user) and connects the link with the bond it has. Only
//!   when this PC has no bond with the phone does the PC put setup's pairing service (0xFFF0) on
//!   the air and send its code, so the phone runs setup's one pairing: one system prompt on the
//!   iPhone. With a bond the phone only reconnects.
//! - this PC's radio is off: it is switched on ([`bluetooth::adapter::request_on`], rate
//!   limited), no prompt.
//! - nothing else reaches the phone (the last link used was Bluetooth) or that request failed:
//!   nothing more to do here. Bluetooth off on the iPhone is the iPhone's to prompt for; the PC
//!   shows no modal, only the link status.
//!
//! Progress goes to the connectivity log.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use datalink::{Kind, Link, PairBluetooth, PairBluetoothState, PairBluetoothStep, Workflow};
use tauri::AppHandle;

use crate::pairflow;

/// How long a request waits for the link once the phone answered.
const WINDOW: Duration = Duration::from_secs(120);
/// The background retry (any event is sooner).
const RETRY: Duration = Duration::from_secs(5);
/// No answer from the phone after this: the cable or Wi-Fi did not carry the request.
const QUIET: Duration = Duration::from_secs(15);
/// After the Bluetooth link went down (or at launch): the time it has to come back by itself
/// before anything is done, when it was the last link used.
const GRACE_BT: Duration = Duration::from_secs(10);
/// The same for the cable or Wi-Fi, when one of those was the last link used.
const GRACE_OTHER: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Radio {
    On,
    Off,
    /// No radio on this PC: nothing to ask for.
    Absent,
}

/// What the thread sees on one look.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seen {
    /// Setup is complete and no setup run is going.
    pub ready: bool,
    pub bt_up: bool,
    pub radio: Radio,
    /// A cable or Wi-Fi session to the phone is up.
    pub other_up: bool,
    pub last_link: Option<Kind>,
    /// Since the outage started.
    pub waited: Duration,
    /// The request over the cable or Wi-Fi already ran in this outage and did not bring the
    /// link up.
    pub asked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// No outage (or nothing to do about it).
    Idle,
    /// An outage, but the link may still come back by itself.
    Wait,
    /// This PC's radio is off: switch it on.
    RadioOn,
    /// Send `pair_bt` over the cable or Wi-Fi.
    Ask,
}

pub(crate) fn decide(s: &Seen) -> Plan {
    if !s.ready || s.bt_up || s.radio == Radio::Absent {
        return Plan::Idle;
    }
    // no grace for the radio: Tetherly keeps it on
    if s.radio == Radio::Off {
        return Plan::RadioOn;
    }
    let grace = if s.last_link == Some(Kind::Bluetooth) { GRACE_BT } else { GRACE_OTHER };
    if s.waited < grace {
        return Plan::Wait;
    }
    // the last link used was Bluetooth (nothing else reaches the phone), or the last link that
    // worked is gone too, or the request over it failed: the phone prompts on its side
    if !s.other_up || s.asked {
        return Plan::Wait;
    }
    Plan::Ask
}

static STARTED: AtomicBool = AtomicBool::new(false);
/// A request to the phone is going.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Ends a request early (removing the iPhone).
static CANCEL: AtomicBool = AtomicBool::new(false);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// One outage, from the Bluetooth link going down (or launch) until it is up again.
struct Outage {
    since: Instant,
    asked: bool,
}

static OUTAGE: Mutex<Option<Outage>> = Mutex::new(None);

fn outage() -> std::sync::MutexGuard<'static, Option<Outage>> {
    OUTAGE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Progress in plain words, to the connectivity log.
fn note(text: &str) {
    if !text.is_empty() {
        bluetooth::btlog::log(serde_json::json!({ "btpair": text }));
    }
}

/// The phone's answer in plain words.
pub fn phone_text(s: &PairBluetoothState) -> String {
    match s.state {
        PairBluetoothStep::BluetoothOffPrompted => "Bluetooth is off on the iPhone, it asks to turn it on".into(),
        PairBluetoothStep::Connecting => "Connecting over Bluetooth".into(),
        PairBluetoothStep::Pairing => "Pairing, approve the prompt on your iPhone".into(),
        PairBluetoothStep::Failed => match s.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) => format!("The iPhone could not connect: {}", r.trim_end_matches('.')),
            None => "The iPhone could not connect over Bluetooth".into(),
        },
        PairBluetoothStep::Unknown => "Waiting for the iPhone".into(),
    }
}

fn bt_up() -> bool {
    Link::global().status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == Kind::Bluetooth))
}

#[cfg(windows)]
fn radio() -> Radio {
    use bluetooth::adapter::{radio_state, RadioState};
    match radio_state() {
        Ok(RadioState::Off | RadioState::Disabled) => Radio::Off,
        Ok(RadioState::Absent) => Radio::Absent,
        // unknown: the link's own workflow finds out
        _ => Radio::On,
    }
}

#[cfg(not(windows))]
fn radio() -> Radio {
    Radio::Absent
}

#[cfg(windows)]
fn pc_bonded() -> bool {
    // by the phone's record ids: its LE record's name can be junk ("4")
    pairflow::le_bonded()
}

/// Setup's bond with the phone that wrote the code (setup's own path: the gate opens only for it).
#[cfg(windows)]
fn bond(device: &str) -> Result<(), String> {
    use bluetooth::bond::{Notes, PairNote};
    let notes: Notes = std::sync::Arc::new(|n: PairNote| {
        if let Some(t) = n.text() {
            note(&t);
        }
    });
    match bluetooth::setup_gatt::bond(device, &notes) {
        Ok(_) => {}
        // the phone's own encrypted read may have finished the pairing beside the PC's
        Err(e) if bluetooth::setup_gatt::bonded(device).is_none() => return Err(e),
        Err(_) => {}
    }
    bluetooth::ancs::pairing::set_bonded_phone(device);
    Ok(())
}

/// Closes the pairing window however the request ends.
struct Window(bool);
impl Drop for Window {
    fn drop(&mut self) {
        if self.0 {
            pairflow::quick_close();
        }
    }
}

/// The automatic request found no bond on this PC: the user's Pair Bluetooth makes one.
const NO_BOND: &str = "This PC has no Bluetooth bond with the iPhone. Use Repair Bluetooth";

/// The request stopped for a reason that is not a failure (setup started, the iPhone is being
/// removed): nothing to log.
const STOPPED: &str = "";

/// The request over the cable or Wi-Fi. Ok: the Bluetooth link is up. Err: what stopped it, for
/// the log ([`STOPPED`]: nothing to log).
#[cfg(windows)]
fn ask() -> Result<(), String> {
    let halt = || CANCEL.load(Ordering::SeqCst) || pairflow::running() || !pairflow::complete();
    if bt_up() {
        return Ok(());
    }
    let link = Link::global();
    // with a bond the phone only reconnects. Without one nothing pairs here: Windows' pairing runs
    // only in setup, Repair or Pair, which the user starts
    let pair = !pc_bonded();
    if pair {
        return Err(NO_BOND.into());
    }
    let mut win = Window(false);
    if pair {
        pairflow::quick_open().map_err(|e| format!("This PC cannot pair over Bluetooth ({e})"))?;
        win.0 = true;
    }
    let seq = SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    let req = PairBluetooth { seq, pair, token: if pair { pairflow::setup_token() } else { String::new() }, pc_name: pairflow::host_name() };
    let (_, rx) = link.pair_bluetooth(&req).map_err(|_| "The cable and Wi-Fi do not reach the iPhone".to_string())?;
    // every answer from the phone wakes the wait below
    let mut fwd_rx = rx.clone();
    let fwd = link.runtime().spawn(async move {
        while fwd_rx.changed().await.is_ok() {
            pairflow::poke();
        }
        // the session went down: look again
        pairflow::poke();
    });
    struct Abort(tokio::task::JoinHandle<()>);
    impl Drop for Abort {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _fwd = Abort(fwd);

    let start = Instant::now();
    let end = start + WINDOW;
    let mut answered = false;
    let mut bonded = !pair;
    let mut last_step = None;
    let mut next_try = Instant::now();
    loop {
        let seen = pairflow::wakes();
        if bt_up() {
            return Ok(());
        }
        if halt() {
            return Err(STOPPED.into());
        }
        let answer = rx.borrow().clone().filter(|s| s.seq == seq);
        if let Some(st) = &answer {
            answered = true;
            if st.state == PairBluetoothStep::Failed {
                return Err(phone_text(st));
            }
            if last_step != Some(st.state) {
                last_step = Some(st.state);
                note(&phone_text(st));
                // the phone connects now: the Bluetooth workflow looks at once
                if st.state == PairBluetoothStep::Connecting {
                    next_try = Instant::now();
                    // near and trying: an encrypted link must follow, or its bond is gone
                    bluetooth::stale::note(bluetooth::stale::Event::AskedConnecting);
                }
            }
        } else if rx.has_changed().is_err() {
            return Err("The link to the iPhone went down before it answered".into());
        }
        if !bonded {
            if let Some((device, ok)) = pairflow::quick_token() {
                if ok {
                    note("Pairing, approve the prompt on your iPhone");
                    bond(&device).map_err(|e| format!("Pairing did not finish ({e})"))?;
                    bonded = true;
                    // one pairing: the window closes now
                    pairflow::quick_close();
                    win.0 = false;
                    note("Paired. Connecting over Bluetooth");
                    next_try = Instant::now();
                }
            }
        }
        let now = Instant::now();
        if now >= end {
            return Err("The iPhone did not connect over Bluetooth".into());
        }
        if !answered && now >= start + QUIET {
            return Err("The iPhone did not answer. Open Tetherly on it.".into());
        }
        // the 5 s retry of the Bluetooth bring-up once the phone connects or the bond is new
        if bonded && (last_step == Some(PairBluetoothStep::Connecting) || pair) && now >= next_try {
            link.kick(Workflow::Bluetooth, false);
            next_try = now + RETRY;
        }
        pairflow::wait_wake(seen, RETRY.min(end - now));
    }
}

#[cfg(not(windows))]
fn ask() -> Result<(), String> {
    Err("Windows only".into())
}

fn look() -> Seen {
    let st = Link::global().status();
    let bt_up = st.transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == Kind::Bluetooth));
    let other_up = st.transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind != Kind::Bluetooth));
    // wired mode, or the iPhone forgot this PC: no Bluetooth request until the user taps Pair
    // Bluetooth
    let ready = pairflow::complete() && !pairflow::running() && !pairflow::wired_mode() && !pairflow::bt_forgot();
    let radio = if ready && !bt_up { radio() } else { Radio::On };
    let o = outage();
    let (waited, asked) = o.as_ref().map_or((Duration::ZERO, false), |o| (o.since.elapsed(), o.asked));
    Seen { ready, bt_up, radio, other_up, last_link: st.last_link, waited, asked }
}

/// One look: starts or ends the outage, switches the radio on, runs the request.
fn step() {
    let s = look();
    let plan = decide(&s);
    if plan == Plan::Idle {
        // a new outage starts the next time the link is down (no radio: nothing to ask for)
        if s.bt_up || !s.ready {
            *outage() = None;
        }
        return;
    }
    if plan == Plan::RadioOn {
        // rate limited inside; the radio's StateChanged wakes the next look
        #[cfg(windows)]
        bluetooth::adapter::request_on("bluetooth link down");
    }
    {
        let mut o = outage();
        if o.is_none() {
            // the grace starts now; the next look is at most RETRY away
            *o = Some(Outage { since: Instant::now(), asked: false });
            return;
        }
    }
    match plan {
        Plan::Ask => {
            if let Some(o) = outage().as_mut() {
                o.asked = true;
            }
            RUNNING.store(true, Ordering::SeqCst);
            let r = ask();
            RUNNING.store(false, Ordering::SeqCst);
            match r {
                Ok(()) => {}
                Err(e) if e == STOPPED => {}
                Err(e) => note(&e),
            }
            // looks again at once: the link is up, or the phone prompts on its side
            pairflow::poke();
        }
        Plan::RadioOn | Plan::Wait | Plan::Idle => {}
    }
}

/// Starts the thread (once).
pub fn start(_app: &AppHandle) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("bt-request".into()).spawn(|| {
        #[cfg(windows)]
        bluetooth::com::ensure_mta();
        // a radio switched on or off looks again at once
        #[cfg(windows)]
        let _sub = bluetooth::adapter::subscribe_radio_state(|_| pairflow::poke()).ok().flatten();
        loop {
            let seen = pairflow::wakes();
            step();
            pairflow::wait_wake(seen, RETRY);
        }
    });
}

/// A request to the phone is going.
pub(crate) fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// Ends a request going (removing the iPhone) and waits for it, at most `limit`. True when none
/// runs any more. Later requests wait for setup to complete again.
pub(crate) fn stop(limit: Duration) -> bool {
    CANCEL.store(true, Ordering::SeqCst);
    pairflow::poke();
    let end = Instant::now() + limit;
    while running() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    CANCEL.store(false, Ordering::SeqCst);
    !running()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(state: PairBluetoothStep, reason: Option<&str>) -> PairBluetoothState {
        PairBluetoothState { seq: 1, state, reason: reason.map(str::to_string) }
    }

    #[test]
    fn phone_answers_in_plain_words() {
        assert_eq!(phone_text(&st(PairBluetoothStep::BluetoothOffPrompted, None)), "Bluetooth is off on the iPhone, it asks to turn it on");
        assert_eq!(phone_text(&st(PairBluetoothStep::Pairing, None)), "Pairing, approve the prompt on your iPhone");
        assert_eq!(phone_text(&st(PairBluetoothStep::Failed, Some("Bluetooth is not allowed."))), "The iPhone could not connect: Bluetooth is not allowed");
        assert_eq!(phone_text(&st(PairBluetoothStep::Failed, Some("  "))), "The iPhone could not connect over Bluetooth");
        for s in [PairBluetoothStep::BluetoothOffPrompted, PairBluetoothStep::Connecting, PairBluetoothStep::Pairing, PairBluetoothStep::Failed, PairBluetoothStep::Unknown] {
            let t = phone_text(&st(s, Some("x")));
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
        }
    }

    fn seen() -> Seen {
        Seen { ready: true, bt_up: false, radio: Radio::On, other_up: true, last_link: Some(Kind::Wired), waited: Duration::from_secs(60), asked: false }
    }

    #[test]
    fn nothing_before_setup_or_with_the_link_up() {
        assert_eq!(decide(&Seen { ready: false, ..seen() }), Plan::Idle);
        assert_eq!(decide(&Seen { bt_up: true, ..seen() }), Plan::Idle);
        assert_eq!(decide(&Seen { radio: Radio::Absent, ..seen() }), Plan::Idle);
    }

    #[test]
    fn asks_over_the_last_link_that_worked_and_never_prompts() {
        assert_eq!(decide(&seen()), Plan::Ask);
        assert_eq!(decide(&Seen { last_link: Some(Kind::Wifi), ..seen() }), Plan::Ask);
        // the request failed: nothing more from the PC, the phone prompts on its side
        assert_eq!(decide(&Seen { asked: true, ..seen() }), Plan::Wait);
        // the last link that worked is gone too
        assert_eq!(decide(&Seen { other_up: false, ..seen() }), Plan::Wait);
    }

    #[test]
    fn bluetooth_last_waits_out_its_grace() {
        let bt = Seen { last_link: Some(Kind::Bluetooth), other_up: false, ..seen() };
        assert_eq!(decide(&Seen { waited: GRACE_BT - Duration::from_secs(1), ..bt }), Plan::Wait);
        assert_eq!(decide(&Seen { waited: GRACE_BT, ..bt }), Plan::Wait);
    }

    #[test]
    fn a_radio_that_is_off_is_switched_on_at_once() {
        assert_eq!(decide(&Seen { radio: Radio::Off, ..seen() }), Plan::RadioOn);
        assert_eq!(decide(&Seen { radio: Radio::Off, waited: Duration::ZERO, ..seen() }), Plan::RadioOn);
        // not before setup, and not with the link up
        assert_eq!(decide(&Seen { radio: Radio::Off, ready: false, ..seen() }), Plan::Idle);
    }
}
