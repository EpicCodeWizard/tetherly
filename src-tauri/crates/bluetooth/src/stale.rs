//! Noticing that the iPhone dropped its half of the bond ("Forget This Device" in its Bluetooth
//! settings) while Windows kept its own. Windows then keeps connecting with the old keys, and
//! every encrypted connect makes the iPhone show a pairing prompt.
//!
//! What the PC sees (pairing.log, ancs-timing.log, connectivity.log of 18 Dec, and the code):
//!
//! - ANCS reaches the characteristics from Windows' GATT cache even with the phone's Bluetooth
//!   off, and its CCCD write ends Unreachable then. Once the phone is near and connects, the
//!   write ends 0x800704C7 (cancelled). Neither is definite alone: Unreachable is plain out of
//!   range, and 0x800704C7 also comes with this PC's radio going off and on a first attempt.
//! - The PC's link service is `EncryptionRequired` (`link_gatt`): a carrier opens only on an
//!   encrypted LE link, so a carrier that opens proves the LE bond works on both sides. On 18 Dec
//!   it opened 0.7 s after the phone connected: no prompt can be answered that fast, so the LE half
//!   still worked there and the prompt the user saw was the classic half's.
//! - ATT Insufficient Authentication or Encryption (`nobond`) would be definite, but never showed
//!   up in the logs; that path stays in `btsession` and starts the clean re-pair when confirmed.
//! - The phone asks for a new classic pairing (an SSP numeric comparison the auth guard sees)
//!   although Windows still holds its classic key: the phone lost that key. The auth guard
//!   accepts it while the LE bond is there, so that is one prompt that re-pairs the classic half
//!   on its own; it counts only with the LE half failing too.
//!
//! So the iPhone's own prompt is a working re-pair whenever the LE link still encrypts, and
//! nothing must be cleared then (clearing it made the second prompt on 18 Dec). [`Detector`]
//! fires only when the encrypted LE link cannot come up although the phone is demonstrably near
//! and trying, and only after [`SETTLE`], by which time the iPhone's own pairing prompt has
//! timed out (SMP's 30 s) or worked:
//!
//! - [`Verdict::NoEncryptedLink`]: the phone reports its Bluetooth on over the cable or Wi-Fi, it
//!   answered the PC's Bluetooth request with "connecting" [`SETTLE`] ago, and since then no
//!   encrypted session came up (no carrier, ANCS, HID, HFP or Bluetooth data link) while it
//!   reached the PC: an ANCS attempt reached it and failed, or it asked to pair over classic.
//! - [`Verdict::Unsubscribed`]: the phone reports its Bluetooth on, and [`FAILS`] ANCS attempts
//!   that reached it failed over at least [`FAIL_SPAN`], the first [`SETTLE`] ago, with no session.
//!
//! Out of range or Bluetooth off on either side never fires: the phone reports its Bluetooth off
//! (or nothing over a cable or Wi-Fi that is down), and does not answer "connecting". Notification
//! sharing off answers access denied ([`ancs_failure_counts`] leaves it out). Any session, now or
//! in the last [`WINDOW`], clears and silences it: the bond worked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Evidence older than this says nothing about the phone now, and a session this recent says
/// the bond works.
pub const WINDOW: Duration = Duration::from_secs(90);
/// How long the phone has to bring an encrypted session up once it tries: longer than iOS's
/// pairing prompt lasts (SMP times out at 30 s), so a prompt the user accepts wins, and one that
/// timed out is gone before the clean re-pair shows its own.
pub const SETTLE: Duration = Duration::from_secs(32);
/// ANCS failures that reached the phone, and the least time between the first and the last.
pub const FAILS: usize = 3;
pub const FAIL_SPAN: Duration = Duration::from_secs(10);
/// The re-evaluation while evidence is pending (the 1 to 5 s retry pace; events come sooner).
pub const TICK: Duration = Duration::from_secs(2);

/// What the detector hears.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// An ANCS attempt reached the phone's characteristics and failed ([`ancs_failure_counts`]).
    AncsFailed,
    /// The phone asked for a new classic pairing while Windows holds its classic key and its LE
    /// bond, outside setup, Repair and Pair.
    ClassicRequest,
    /// The phone answered the PC's Bluetooth request (over the cable or Wi-Fi) with "connecting".
    AskedConnecting,
    /// An encrypted session came up: a link carrier opened (`EncryptionRequired`), ANCS
    /// subscribed, HID or HFP connected, the Bluetooth data link up. The bond works.
    Session,
    /// The phone is near: a cable or Wi-Fi session is up and it reports its Bluetooth on.
    Near(bool),
}

/// Why the bond counts as gone on the phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    NoEncryptedLink,
    Unsubscribed,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::NoEncryptedLink => "the iPhone is near and tried to connect, but no encrypted Bluetooth link came up",
            Verdict::Unsubscribed => "the iPhone is near, and notifications keep failing with no encrypted Bluetooth link",
        }
    }
}

/// Pure: an ANCS attempt's error counts as one that reached the phone and failed for a reason
/// other than the user's notification sharing. Access denied and Insufficient Authorization
/// (sharing off, bond fine) and a device that did not open (nothing reached) do not count.
pub fn ancs_failure_counts(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    if d.contains("access denied") || d.contains("authorization") || d.contains("0x80650008") {
        return false;
    }
    d.contains("enable notifications") || d.contains("0x800704c7") || d.contains("operation was canceled") || d.contains("control point")
}

/// Pure: the evidence and its verdict.
#[derive(Clone, Debug, Default)]
pub struct Detector {
    fails: Vec<Instant>,
    classic: Option<Instant>,
    asked: Option<Instant>,
    session: Option<Instant>,
    near: bool,
}

impl Detector {
    pub fn note(&mut self, ev: Event, now: Instant) {
        self.prune(now);
        // the bond worked a moment ago: nothing says it is gone
        let recent = self.session.is_some_and(|t| now.saturating_duration_since(t) < WINDOW);
        match ev {
            Event::Session => {
                self.session = Some(now);
                self.clear();
            }
            Event::Near(on) => {
                self.near = on;
                if !on {
                    self.fails.clear();
                    self.asked = None;
                }
            }
            _ if recent => {}
            // with the phone's Bluetooth off (or not known on) every attempt fails
            Event::AncsFailed if self.near => self.fails.push(now),
            Event::AncsFailed => {}
            Event::ClassicRequest => {
                self.classic.get_or_insert(now);
            }
            Event::AskedConnecting if self.near => {
                self.asked.get_or_insert(now);
            }
            Event::AskedConnecting => {}
        }
    }

    fn prune(&mut self, now: Instant) {
        let old = |t: &Instant| now.saturating_duration_since(*t) >= WINDOW;
        self.fails.retain(|t| !old(t));
        if self.classic.as_ref().is_some_and(old) {
            self.classic = None;
        }
        if self.asked.as_ref().is_some_and(old) {
            self.asked = None;
        }
    }

    /// Evidence that may still add up to a verdict: the caller looks again every [`TICK`].
    pub fn pending(&self) -> bool {
        !self.fails.is_empty() || self.classic.is_some() || self.asked.is_some()
    }

    pub fn verdict(&mut self, now: Instant) -> Option<Verdict> {
        self.prune(now);
        if !self.near {
            return None;
        }
        let settled = |t: Option<Instant>| t.is_some_and(|t| now.saturating_duration_since(t) >= SETTLE);
        if settled(self.asked) && (!self.fails.is_empty() || self.classic.is_some()) {
            return Some(Verdict::NoEncryptedLink);
        }
        let span = match (self.fails.first(), self.fails.last()) {
            (Some(a), Some(b)) => b.saturating_duration_since(*a),
            _ => Duration::ZERO,
        };
        if self.fails.len() >= FAILS && span >= FAIL_SPAN && settled(self.fails.first().copied()) {
            return Some(Verdict::Unsubscribed);
        }
        None
    }

    /// Forgets the evidence (a session came up, a verdict was acted on, or did not apply).
    pub fn clear(&mut self) {
        self.fails.clear();
        self.classic = None;
        self.asked = None;
    }
}

// ---- runtime: one detector, fed by the ANCS driver, the link service, the auth guard and the
// app; the app acts on a verdict ----

type OnVerdict = Box<dyn Fn(Verdict) -> bool + Send + Sync>;

static DET: Mutex<Option<Detector>> = Mutex::new(None);
static ON_VERDICT: OnceLock<OnVerdict> = OnceLock::new();
/// A verdict was acted on: nothing more until [`reset`] (the clean re-pair ended).
static FIRED: AtomicBool = AtomicBool::new(false);
static TICKING: AtomicBool = AtomicBool::new(false);

fn det<T>(f: impl FnOnce(&mut Detector) -> T) -> T {
    let mut g = DET.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Detector::default))
}

/// Set once by the app: acts on a verdict (true) or finds it does not apply (false, and the
/// evidence is dropped). Called off the caller's thread.
pub fn set_on_verdict(f: impl Fn(Verdict) -> bool + Send + Sync + 'static) {
    let _ = ON_VERDICT.set(Box::new(f));
}

/// One event. Never blocks: a verdict is handed to the app on its own thread.
pub fn note(ev: Event) {
    let now = Instant::now();
    let (v, pending) = det(|d| {
        d.note(ev, now);
        (d.verdict(now), d.pending())
    });
    if let Some(v) = v {
        fire(v);
    } else if pending {
        tick();
    }
}

fn fire(v: Verdict) {
    if FIRED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("bt-stale-bond".into()).spawn(move || {
        let acted = ON_VERDICT.get().is_some_and(|f| f(v));
        det(Detector::clear);
        if !acted {
            FIRED.store(false, Ordering::SeqCst);
        }
    });
}

/// Looks again every [`TICK`] while evidence is pending (the settle times pass with no event).
fn tick() {
    if TICKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("bt-stale-tick".into()).spawn(|| {
        loop {
            std::thread::sleep(TICK);
            let now = Instant::now();
            let (v, pending) = det(|d| (d.verdict(now), d.pending()));
            if let Some(v) = v {
                fire(v);
                break;
            }
            if !pending || FIRED.load(Ordering::SeqCst) {
                break;
            }
        }
        TICKING.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        TICKING.store(false, Ordering::SeqCst);
    }
}

/// A verdict was acted on and is not over yet.
pub fn fired() -> bool {
    FIRED.load(Ordering::SeqCst)
}

/// The clean re-pair ended (or the phone was removed): the detector listens again from nothing.
pub fn reset() {
    det(Detector::clear);
    FIRED.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// The phone near (Bluetooth on, reported over the cable), asked to connect at `t`.
    fn asked(t: Instant) -> Detector {
        let mut d = Detector::default();
        d.note(Event::Near(true), t);
        d.note(Event::AskedConnecting, t);
        d
    }

    #[test]
    fn the_phone_tries_and_no_encrypted_link_comes_up() {
        let t = Instant::now();
        let mut d = asked(t);
        d.note(Event::AncsFailed, t + s(2));
        assert_eq!(d.verdict(t + s(20)), None, "the iPhone's own prompt may still be accepted");
        assert_eq!(d.verdict(t + SETTLE), Some(Verdict::NoEncryptedLink));
        // a classic request instead of the ANCS failure
        let mut d = asked(t);
        d.note(Event::ClassicRequest, t + s(3));
        assert_eq!(d.verdict(t + SETTLE), Some(Verdict::NoEncryptedLink));
    }

    #[test]
    fn the_18_dec_session_never_fires() {
        // the phone connected and the encrypted carrier opened 0.7 s later; then the phone asked
        // to pair its classic half again and ANCS was cancelled once
        let t = Instant::now();
        let mut d = asked(t);
        d.note(Event::AncsFailed, t + s(1));
        d.note(Event::Session, t + s(2));
        d.note(Event::ClassicRequest, t + s(9));
        d.note(Event::AncsFailed, t + s(10));
        for n in [20, 40, 60, 89] {
            assert_eq!(d.verdict(t + s(n)), None, "{n}");
        }
        assert!(!d.pending());
    }

    #[test]
    fn asking_alone_is_not_enough() {
        // the phone said "connecting" and nothing else happened (its app went to the background)
        let t = Instant::now();
        let mut d = asked(t);
        assert_eq!(d.verdict(t + s(60)), None);
    }

    #[test]
    fn a_prompt_accepted_in_time_clears_it() {
        let t = Instant::now();
        let mut d = asked(t);
        d.note(Event::AncsFailed, t + s(1));
        d.note(Event::Session, t + s(25));
        assert_eq!(d.verdict(t + s(40)), None);
        assert!(!d.pending());
    }

    #[test]
    fn out_of_range_or_bluetooth_off_never_fires() {
        let t = Instant::now();
        // the phone away: ANCS reads Unreachable from the cache, nothing near
        let mut d = Detector::default();
        for i in 0..10 {
            d.note(Event::AncsFailed, t + s(i * 5));
            d.note(Event::AskedConnecting, t + s(i * 5));
        }
        assert_eq!(d.verdict(t + s(60)), None);
        assert!(!d.pending(), "nothing is even kept");
        // on the cable with the phone's Bluetooth off
        let mut d = Detector::default();
        d.note(Event::Near(false), t);
        d.note(Event::AncsFailed, t + s(1));
        d.note(Event::AncsFailed, t + s(20));
        d.note(Event::AncsFailed, t + s(40));
        assert_eq!(d.verdict(t + s(80)), None);
    }

    #[test]
    fn the_phone_turning_bluetooth_off_drops_the_evidence() {
        let t = Instant::now();
        let mut d = asked(t);
        d.note(Event::AncsFailed, t + s(1));
        d.note(Event::Near(false), t + s(5));
        d.note(Event::Near(true), t + s(6));
        assert_eq!(d.verdict(t + s(40)), None);
    }

    #[test]
    fn ancs_failures_alone_need_three_over_ten_seconds() {
        let t = Instant::now();
        let mut d = Detector::default();
        d.note(Event::Near(true), t);
        d.note(Event::AncsFailed, t);
        d.note(Event::AncsFailed, t + s(2));
        assert_eq!(d.verdict(t + s(40)), None);
        d.note(Event::AncsFailed, t + s(4));
        assert_eq!(d.verdict(t + s(41)), None, "three close together may be one bad link");
        d.note(Event::AncsFailed, t + s(12));
        assert_eq!(d.verdict(t + s(20)), None, "the phone still has its chance");
        assert_eq!(d.verdict(t + SETTLE), Some(Verdict::Unsubscribed));
    }

    #[test]
    fn a_recent_session_silences_new_evidence() {
        let t = Instant::now();
        let mut d = Detector::default();
        d.note(Event::Near(true), t);
        d.note(Event::Session, t);
        d.note(Event::AskedConnecting, t + s(5));
        d.note(Event::ClassicRequest, t + s(6));
        assert_eq!(d.verdict(t + s(60)), None);
        // long after it, evidence counts again
        let later = t + WINDOW + s(1);
        d.note(Event::AskedConnecting, later);
        d.note(Event::AncsFailed, later + s(1));
        assert_eq!(d.verdict(later + SETTLE), Some(Verdict::NoEncryptedLink));
    }

    #[test]
    fn old_evidence_expires() {
        let t = Instant::now();
        let mut d = asked(t);
        d.note(Event::ClassicRequest, t);
        assert!(d.pending());
        let _ = d.verdict(t + WINDOW + s(1));
        assert!(!d.pending());
    }

    #[test]
    fn which_ancs_errors_count() {
        assert!(ancs_failure_counts("windows error: The operation was canceled by the user. (0x800704C7) (0x800704C7)"));
        assert!(ancs_failure_counts("bluetooth error: failed to enable notifications (status GattCommunicationStatus(1))"));
        assert!(ancs_failure_counts("Control Point write failed: phone unreachable"));
        // sharing off: the bond is fine
        assert!(!ancs_failure_counts("ATT access denied enabling notifications (security error)"));
        assert!(!ancs_failure_counts("security error: x (0x80650008)"));
        // nothing reached the phone
        assert!(!ancs_failure_counts("windows error: Element not found. (0x80070490)"));
    }

    #[test]
    fn verdicts_read_in_plain_words() {
        for v in [Verdict::NoEncryptedLink, Verdict::Unsubscribed] {
            let t = v.as_str();
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}'), "{t}");
        }
    }
}
