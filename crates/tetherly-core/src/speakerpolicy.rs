//! The Bluetooth Speaker card: the PC plays the phone's audio. Off by default; on, it runs one
//! route, picked by [`pick`] on every change:
//!
//! 1. Bluetooth (`bluetooth-speaker`, an A2DP sink through `AudioPlaybackConnection`) whenever
//!    the phone has any Bluetooth session with the PC (the status bar's "on Bluetooth"). First
//!    not for speed: the phone sends to it by itself, no AirPlay pick that can time out.
//! 2. AirPlay audio (`airplay-audio`, this PC as an AirPlay speaker) over Wi-Fi.
//! 3. The cable (`screen-audio`, the QuickTime protocol's audio only).
//!
//! The Screen window owns AirPlay and the cable while it is open, so routes 2 and 3 wait for it
//! to close. During a call (the phone row ringing, dialing or in call) every route stops and
//! starts again after it: call audio never comes to the PC.
//!
//! The Bluetooth row's gate ([`refusal`], from `featuregate`) refuses every Start outside the
//! rule, whoever asks; [`enforce`] stops it as soon as the rule stops holding.

use crate::ui::App;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;


use crate::host::{Host, State};

pub const ROW: &str = "bluetooth-speaker";
pub const FEATURE: &str = "bluetooth-speaker";
pub const AIRPLAY_AUDIO: &str = "airplay-audio";
pub const CABLE_AUDIO: &str = "screen-audio";
const ROUTES: [&str; 3] = [ROW, AIRPLAY_AUDIO, CABLE_AUDIO];

/// The route this card started (the others may be the Screen window's or the user's).
static STARTED: Mutex<Option<&'static str>> = Mutex::new(None);
static APPLY: Mutex<()> = Mutex::new(());

static IN_CALL: AtomicBool = AtomicBool::new(false);

use std::sync::LazyLock;
pub static ON_CALL: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerOnCall"));
pub static NO_BLUETOOTH: LazyLock<&'static str> = LazyLock::new(|| i18n::t("statusbar.unavailable.speakerNoBluetooth"));

/// Why the speaker may not run now, or None when the rule holds. `bluetooth`: the phone has a
/// Bluetooth session with this PC.
pub fn decide(bluetooth: bool, in_call: bool) -> Option<&'static str> {
    if in_call {
        Some(*ON_CALL)
    } else if !bluetooth {
        Some(*NO_BLUETOOTH)
    } else {
        None
    }
}

/// The route the card runs now, None for none. `window`: the Screen window is open (it owns
/// AirPlay and the cable).
pub fn pick(on: bool, in_call: bool, bluetooth: bool, wifi: bool, cable: bool, window: bool) -> Option<&'static str> {
    match () {
        _ if !on || in_call => None,
        _ if bluetooth => Some(ROW),
        _ if window => None,
        _ if wifi => Some(AIRPLAY_AUDIO),
        _ if cable => Some(CABLE_AUDIO),
        _ => None,
    }
}

/// Starts the picked route and stops the one this card started before. Off the caller's thread:
/// a stop can wait (the Bluetooth sink's goes behind an administrator prompt).
pub fn spawn_apply(app: &App) {
    let app = app.clone();
    let _ = std::thread::Builder::new().name("speaker-apply".into()).spawn(move || apply(&app));
}

fn apply(app: &App) {
    let _g = APPLY.lock().unwrap_or_else(|e| e.into_inner());
    let Some(host) = app.host() else { return };
    let gate = |f: &str| crate::featuregate::check(f);
    let want = pick(
        crate::uiwin::cards().speaker,
        in_call(),
        gate(FEATURE).phone_bt,
        gate("airplay").allowed,
        gate("screen-mirror").allowed,
        crate::uiwin::is_window_open(crate::uiwin::MIRROR),
    );
    let had = *STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = had.filter(|r| Some(*r) != want) {
        if let Err(e) = host.stop(r) {
            eprintln!("speaker: stop {r}: {e}");
        }
        *STARTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    let Some(r) = want else { return };
    if live_row(&host, r) {
        return;
    }
    match host.start(r) {
        Ok(_) => *STARTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(r),
        Err(e) => eprintln!("speaker: start {r}: {e}"),
    }
}

/// From the host's sink: a route this card started ended on its own; try again shortly.
pub fn on_state(app: &App, row: &str, state: &State) {
    if !ROUTES.contains(&row) || matches!(state, State::Starting | State::Running | State::Stopping) {
        return;
    }
    let mut s = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if *s != Some(row) {
        return;
    }
    *s = None;
    drop(s);
    let app = app.clone();
    let _ = std::thread::Builder::new().name("speaker-retry".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        apply(&app);
    });
}

/// [`decide`] with the call state seen now.
pub fn refusal(bluetooth: bool) -> Option<&'static str> {
    decide(bluetooth, IN_CALL.load(Ordering::SeqCst))
}

pub fn in_call() -> bool {
    IN_CALL.load(Ordering::SeqCst)
}

/// From the phone row's `call` events: ringing, dialing or in call.
pub fn set_in_call(app: &App, on: bool) {
    if IN_CALL.swap(on, Ordering::SeqCst) != on {
        crate::featuregate::republish_now(app);
        enforce(app);
        spawn_apply(app);
    }
}

fn live_row(host: &Host, row: &str) -> bool {
    host.status(row).is_ok_and(|s| matches!(s.state, State::Starting | State::Running))
}

fn live(host: &Host) -> bool {
    host.status(ROW).is_ok_and(|s| matches!(s.state, State::Starting | State::Running))
}

/// Stops the row when the rule no longer holds, whoever started it. Off the caller's thread:
/// a stop waits for the row to end.
pub fn enforce(app: &App) {
    let Some(host) = app.host() else { return };
    if crate::featuregate::check(FEATURE).allowed || !live(&host) {
        return;
    }
    let _ = std::thread::Builder::new().name("speaker-stop".into()).spawn(move || {
        if let Err(e) = host.stop(ROW) {
            eprintln!("bluetooth speaker: stop: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_first_then_airplay_then_the_cable() {
        // on, no call, window closed
        let p = |bt, wifi, cable| pick(true, false, bt, wifi, cable, false);
        assert_eq!(p(true, true, true), Some(ROW));
        assert_eq!(p(false, true, true), Some(AIRPLAY_AUDIO));
        assert_eq!(p(false, false, true), Some(CABLE_AUDIO));
        assert_eq!(p(false, false, false), None);
        // off, or a call: nothing
        assert_eq!(pick(false, false, true, true, true, false), None);
        assert_eq!(pick(true, true, true, true, true, false), None);
        // the Screen window owns AirPlay and the cable; Bluetooth still plays
        assert_eq!(pick(true, false, false, true, true, true), None);
        assert_eq!(pick(true, false, true, true, true, true), Some(ROW));
    }

    #[test]
    fn speaker_runs_on_any_bluetooth_session_and_never_on_a_call() {
        assert_eq!(decide(true, false), None);
        assert_eq!(decide(false, false), Some(*NO_BLUETOOTH));
        assert_eq!(decide(true, true), Some(*ON_CALL));
        assert_eq!(decide(false, true), Some(*ON_CALL));
    }
}
