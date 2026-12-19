//! Keeping the phone's stream alive. The link's changes reopen the channels at once; these bound
//! the rest, so the cameras never show the last frame for long while the phone is meant to stream:
//! a stream with no new frame is reopened, and a lost one is tried again at a fixed pace (no
//! growing backoff).

use std::time::Duration;

/// No new frame for this long while streaming, and the phone did not say it paused: reopen the
/// channels (the phone gives up on a video write stalled for 1 s, a moved channel can end without
/// the receive side noticing, a congested link can leave the stream silent).
pub const STALL_S: f64 = 3.0;
/// A lost stream is tried again this often, besides on every link change.
pub const RETRY_S: f64 = 2.0;
/// A reconnect waits this long for the phone's Hello on the new sideband. The first connect waits
/// as long as it takes (the user may still have to turn the camera on in the phone app).
pub const HELLO_WAIT: Duration = Duration::from_secs(5);

/// Whether a stream that is meant to run has gone silent: frames stopped for longer than
/// [`STALL_S`], the phone did not report a pause (it holds the last frame then, by design), and
/// no format change is settling.
pub fn stalled(secs_since_frame: f64, phone_paused: bool, format_settling: bool) -> bool {
    !phone_paused && !format_settling && secs_since_frame > STALL_S
}

/// Whether a reconnect is due again, `secs_since_try` after the last attempt.
pub fn retry_due(secs_since_try: f64) -> bool {
    secs_since_try >= RETRY_S
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_stream_is_reopened() {
        assert!(!stalled(0.5, false, false));
        assert!(!stalled(STALL_S, false, false));
        assert!(stalled(STALL_S + 0.1, false, false));
        // the incident: one frame 89 s ago, the MF source repeating it
        assert!(stalled(89.0, false, false));
    }

    #[test]
    fn a_pause_the_phone_reports_holds_the_frame() {
        assert!(!stalled(60.0, true, false));
    }

    #[test]
    fn a_format_change_gets_its_grace() {
        assert!(!stalled(5.0, false, true));
    }

    #[test]
    fn retries_keep_a_fixed_pace() {
        assert!(!retry_due(0.0));
        assert!(!retry_due(RETRY_S - 0.1));
        assert!(retry_due(RETRY_S));
        // never stretched: the hundredth try is due as soon as the first
        assert!(retry_due(RETRY_S + 0.01));
        assert!((1.0..=5.0).contains(&RETRY_S));
    }
}
