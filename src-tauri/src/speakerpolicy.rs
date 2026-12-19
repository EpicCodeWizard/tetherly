//! When this PC may be the phone's speaker (the `bluetooth-speaker` row, an A2DP sink through
//! `AudioPlaybackConnection`). The owner's rule, and the only case: the Screen window is open and
//! Bluetooth is the only link with the phone (no cable, no Wi-Fi). The window then starts the row
//! and shows "Audio only" instead of video. During a call (the phone row ringing, dialing or in
//! call) the role is removed completely: the row is stopped, which closes the sink, and the
//! window starts it again after the call if the rule still holds.
//!
//! "Bluetooth is the only link" means the data link's Bluetooth transport is up and no cable or
//! Wi-Fi link has been up for [`SETTLE`]: a Wi-Fi blip (or the phone app closing, which drops
//! every link at once) must not turn the PC into a speaker, since each switch of Windows' sink
//! costs an administrator prompt and moves the phone's audio route.
//!
//! Enforced in two places: the row's gate ([`refusal`], from `featuregate`) refuses every Start
//! outside the rule, whoever asks; [`enforce`] stops a running row as soon as the rule stops
//! holding (window closed, a cable or Wi-Fi link came up, a call started).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mirror_window::Handle;
use tauri::{AppHandle, Manager};

use crate::host::{Host, State};

pub const ROW: &str = "bluetooth-speaker";
pub const FEATURE: &str = "bluetooth-speaker";

static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);
static IN_CALL: AtomicBool = AtomicBool::new(false);
/// A cable or Wi-Fi link is up now.
static FAST_UP: AtomicBool = AtomicBool::new(false);
/// When the last cable or Wi-Fi link went down (or was last seen up).
static FAST_SEEN: Mutex<Option<Instant>> = Mutex::new(None);

/// How long the cable and Wi-Fi must stay down before Bluetooth counts as the only link.
pub const SETTLE: Duration = Duration::from_secs(20);

use std::sync::LazyLock;
pub static NOT_FROM_WINDOW: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerNotFromWindow"));
pub static LINK_UP: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerLinkUp"));
pub static ON_CALL: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerOnCall"));
pub static NO_BLUETOOTH: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerNoBluetooth"));
pub static SETTLING: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerSettling"));

/// The links the speaker's rule reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Links {
    pub wired: bool,
    pub wifi: bool,
    /// The data link's Bluetooth transport.
    pub bluetooth: bool,
    /// No cable or Wi-Fi link for [`SETTLE`].
    pub settled: bool,
}

/// Why the speaker may not run now, or None when the owner's rule holds.
pub fn decide(window_open: bool, l: Links, in_call: bool) -> Option<&'static str> {
    if in_call {
        Some(*ON_CALL)
    } else if !window_open {
        Some(*NOT_FROM_WINDOW)
    } else if l.wired || l.wifi {
        Some(*LINK_UP)
    } else if !l.bluetooth {
        Some(*NO_BLUETOOTH)
    } else if !l.settled {
        Some(*SETTLING)
    } else {
        None
    }
}

fn settled() -> bool {
    !FAST_UP.load(Ordering::SeqCst) && FAST_SEEN.lock().unwrap_or_else(|e| e.into_inner()).is_none_or(|t| t.elapsed() >= SETTLE)
}

/// [`decide`] with the window, call and settle state seen now.
pub fn refusal(wired: bool, wifi: bool, bluetooth: bool) -> Option<&'static str> {
    let l = Links { wired, wifi, bluetooth, settled: settled() };
    decide(WINDOW_OPEN.load(Ordering::SeqCst), l, IN_CALL.load(Ordering::SeqCst))
}

/// From `featuregate`, on every link change: notes when the cable and Wi-Fi went down and
/// recomputes the gates once [`SETTLE`] has passed, so the window can then start the speaker.
pub fn observe_links(app: &AppHandle, wired: bool, wifi: bool) {
    let fast = wired || wifi;
    let was = FAST_UP.swap(fast, Ordering::SeqCst);
    if fast || was {
        *FAST_SEEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }
    if was && !fast {
        let app = app.clone();
        let _ = std::thread::Builder::new().name("speaker-settle".into()).spawn(move || {
            std::thread::sleep(SETTLE + Duration::from_millis(200));
            crate::featuregate::republish_now(&app);
        });
    }
}

pub fn in_call() -> bool {
    IN_CALL.load(Ordering::SeqCst)
}

/// From the mirror window: opened or closed.
pub fn set_window(app: &AppHandle, open: bool) {
    if WINDOW_OPEN.swap(open, Ordering::SeqCst) != open {
        crate::featuregate::republish_now(app);
        enforce(app);
    }
}

/// From the phone row's `call` events: ringing, dialing or in call.
pub fn set_in_call(app: &AppHandle, on: bool) {
    if IN_CALL.swap(on, Ordering::SeqCst) != on {
        crate::featuregate::republish_now(app);
        enforce(app);
    }
}

fn live(host: &Host) -> bool {
    host.status(ROW).is_ok_and(|s| matches!(s.state, State::Starting | State::Running))
}

/// Stops the row when the rule no longer holds, whoever started it. Off the caller's thread:
/// a stop waits for the row to end.
pub fn enforce(app: &AppHandle) {
    let Some(host) = app.try_state::<Host>().map(|h| h.inner().clone()) else { return };
    if crate::featuregate::check(FEATURE).allowed || !live(&host) {
        return;
    }
    let _ = std::thread::Builder::new().name("speaker-stop".into()).spawn(move || {
        if let Err(e) = host.stop(ROW) {
            eprintln!("bluetooth speaker: stop: {e}");
        }
    });
}

/// From the mirror window's apply, on every link or gate change. `bt_only` is its picture
/// choice "Bluetooth is the only link". This starts the row when the rule holds, shows the
/// audio-only placeholder in the screen area and returns true; [`enforce`] does the stopping.
pub fn on_window(host: &Host, win: &Handle, bt_only: bool) -> bool {
    let gate = crate::featuregate::check(FEATURE);
    if !bt_only || !gate.ready {
        return false;
    }
    if in_call() {
        win.set_status(Some(i18n::t("screen.audioOnly.paused").into()));
        return true;
    }
    if let Some(why) = gate.reason.filter(|_| !gate.allowed) {
        win.set_status(Some(i18n::tf("screen.audioOnly.reason", &[("reason", &why.trim_start_matches(i18n::t("statusbar.unavailablePrefix")))])));
        return true;
    }
    win.set_status(Some(i18n::t("screen.audioOnly.connect").into()));
    if !live(host)
        && let Err(e) = host.start(ROW)
    {
        win.set_status(Some(i18n::tf("screen.audioOnly.reason", &[("reason", &e.trim())])));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Window open x links x call state: the PC is a speaker in exactly one case.
    #[test]
    fn speaker_only_with_window_open_bluetooth_only_and_no_call() {
        let mut allowed = Vec::new();
        for (window, l, call) in every() {
            if decide(window, l, call).is_none() {
                allowed.push((window, l, call));
            }
        }
        let only = Links { wired: false, wifi: false, bluetooth: true, settled: true };
        assert_eq!(allowed, vec![(true, only, false)]);
    }

    fn every() -> Vec<(bool, Links, bool)> {
        let b = [false, true];
        let mut v = Vec::new();
        for window in b {
            for wired in b {
                for wifi in b {
                    for bluetooth in b {
                        for settled in b {
                            for call in b {
                                v.push((window, Links { wired, wifi, bluetooth, settled }, call));
                            }
                        }
                    }
                }
            }
        }
        v
    }

    #[test]
    fn a_call_always_removes_the_speaker() {
        for (window, l, _) in every() {
            assert_eq!(decide(window, l, true), Some(*ON_CALL));
        }
    }

    #[test]
    fn reasons() {
        let l = |wired, wifi, bluetooth, settled| Links { wired, wifi, bluetooth, settled };
        assert_eq!(decide(false, l(false, false, true, true), false), Some(*NOT_FROM_WINDOW));
        assert_eq!(decide(true, l(true, false, true, true), false), Some(*LINK_UP));
        assert_eq!(decide(true, l(false, true, true, true), false), Some(*LINK_UP));
        // the Wi-Fi drop of 23:06: the phone app closed, every link went down at once
        assert_eq!(decide(true, l(false, false, false, false), false), Some(*NO_BLUETOOTH));
        assert_eq!(decide(true, l(false, false, false, true), false), Some(*NO_BLUETOOTH));
        // Wi-Fi just dropped, Bluetooth still up: wait for it to come back first
        assert_eq!(decide(true, l(false, false, true, false), false), Some(*SETTLING));
    }
}
