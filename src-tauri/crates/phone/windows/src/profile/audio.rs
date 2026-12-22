//! Call audio stays on the phone: never on this PC, and never offered as an option.
//!
//! To iOS, a Hands-Free unit with a service level connection is a call-audio device. With the
//! phone's call audio routing on Automatic, iOS opens SCO to it whenever a call goes active: an
//! answer on the phone, an `ATA` from here, an outgoing call, a swap, a resume or an accepted
//! waiting call. Its audio route then names this PC. Nothing on this PC can carry that audio:
//! Tetherly has no SCO code, Windows' in-box Hands-Free driver (the only SCO acceptor) is
//! disabled by Set up, and SCO cannot be refused or closed from user mode, so the request just
//! hangs until the controller's accept timeout while the call is silent on the phone.
//!
//! The HF's one way to give audio back to the AG is to release its service level connection:
//! with no SLC there is no audio connection (HFP 1.9 section 4.3), and iOS keeps the call on the
//! iPhone. [`Guard`] decides when: on every edge where iOS routes call audio to a Hands-Free
//! unit, and once per call when the link comes up with a call already active (a reconnect must
//! not leave the call on the PC). A connect during a call stops before the SLC
//! ([`crate::profile::slc::SlcConfig::stop_in_call`]): iOS moved a call's audio to the PC when
//! the link came back mid-call, so the link stays down until the call ends, checked every
//! [`IN_CALL_RETRY`].
//! Nothing here is persisted, and there is no "PC" route to pick.

use std::time::{Duration, Instant};

/// A release closes the link for this long before the reconnect.
pub const RECONNECT_AFTER: Duration = Duration::from_secs(2);
/// With a call in progress the link waits this long between checks for its end (a check stops
/// before the SLC, so iOS never routes the call here).
pub const IN_CALL_RETRY: Duration = Duration::from_secs(5);
/// One release covers a burst of indicator changes (a swap sends several within a second).
pub const RELEASE_GAP: Duration = Duration::from_secs(3);

/// What made iOS route call audio here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// `call` went 0 to 1: an answer (on the phone or with `ATA`) or a connected outgoing call.
    CallActive,
    /// An outgoing call started (`callsetup` 2): iOS plays its ringback over SCO.
    Dialing,
    /// The active call changed with `call` still 1: swap, resume, accepted waiting call.
    ActiveCallChanged,
    /// `+BCS`: the phone is setting up a codec connection, the step before audio.
    CodecOffer,
    /// The link came up with a call active.
    LinkUpInCall,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::CallActive => "a call went active",
            Why::Dialing => "an outgoing call started",
            Why::ActiveCallChanged => "the active call changed",
            Why::CodecOffer => "the phone offered a codec for call audio",
            Why::LinkUpInCall => "the Hands-Free link came up during a call",
        }
    }
}

/// The call indicators the guard reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ind {
    pub call: u32,
    pub setup: u32,
    pub held: u32,
}

/// Pure: whether an indicator change is one where iOS routes call audio to a Hands-Free unit.
pub fn routes_audio(before: Ind, after: Ind) -> Option<Why> {
    if before.call == 0 && after.call == 1 {
        return Some(Why::CallActive);
    }
    if before.setup != 2 && after.setup == 2 {
        return Some(Why::Dialing);
    }
    // callheld 2 is "held, no active call": no audio to route
    if after.call == 1 && before.held != after.held && after.held != 2 {
        return Some(Why::ActiveCallChanged);
    }
    None
}

/// Decides when the Hands-Free link is released so call audio stays on the phone.
#[derive(Debug, Default)]
pub struct Guard {
    last: Option<Instant>,
    /// This call already had its link-up release.
    link_up_released: bool,
    /// When the last check found a call in progress.
    in_call_at: Option<Instant>,
}

fn no_call(i: Ind) -> bool {
    i.call == 0 && i.setup == 0 && i.held == 0
}

impl Guard {
    /// After a `+CIEV`: `Some` means release the link now.
    pub fn on_indicators(&mut self, before: Ind, after: Ind, now: Instant) -> Option<Why> {
        if no_call(after) {
            self.link_up_released = false;
        }
        let why = routes_audio(before, after)?;
        self.fire(why, now)
    }

    /// After the SLC is up, with the indicators its `AT+CIND?` read. Releases once per call when a
    /// call is active (or held); the reconnect that follows does not release again.
    pub fn on_link_up(&mut self, i: Ind, now: Instant) -> Option<Why> {
        if no_call(i) {
            self.link_up_released = false;
            return None;
        }
        if (i.call != 1 && i.held == 0) || self.link_up_released {
            return None;
        }
        self.link_up_released = true;
        // not gated by RELEASE_GAP: the reconnect after an edge's release lands inside it
        self.last = Some(now);
        Some(Why::LinkUpInCall)
    }

    /// After a `+BCS`; never confirmed, and the link is released.
    pub fn on_codec_offer(&mut self, now: Instant) -> Option<Why> {
        self.fire(Why::CodecOffer, now)
    }

    fn fire(&mut self, why: Why, now: Instant) -> Option<Why> {
        if self.last.is_some_and(|t| now.saturating_duration_since(t) < RELEASE_GAP) {
            return None;
        }
        self.last = Some(now);
        Some(why)
    }

    /// A connect found a call in progress and stopped before the SLC.
    pub fn on_in_call(&mut self, now: Instant) {
        self.in_call_at = Some(now);
    }

    /// The SLC came up: no call was in progress.
    pub fn on_established(&mut self) {
        self.in_call_at = None;
    }

    /// Waiting for a call to end before the link comes up again.
    pub fn waiting_for_call(&self) -> bool {
        self.in_call_at.is_some()
    }

    /// A check saw a call within the last few checks: the call is still on, though the link is down.
    pub fn call_seen_recently(&self, now: Instant) -> bool {
        self.in_call_at.is_some_and(|t| now.saturating_duration_since(t) < IN_CALL_RETRY * 3)
    }

    /// The link stays down this soon after a release, so iOS has settled the call on the phone,
    /// and between checks while a call is in progress.
    pub fn hold_reconnect(&self, now: Instant) -> bool {
        self.last.is_some_and(|t| now.saturating_duration_since(t) < RECONNECT_AFTER)
            || self.in_call_at.is_some_and(|t| now.saturating_duration_since(t) < IN_CALL_RETRY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ind(call: u32, setup: u32, held: u32) -> Ind {
        Ind { call, setup, held }
    }

    #[test]
    fn every_audio_edge_releases() {
        // answered on the phone or from here
        assert_eq!(routes_audio(ind(0, 1, 0), ind(1, 1, 0)), Some(Why::CallActive));
        // outgoing: dialing, then connected
        assert_eq!(routes_audio(ind(0, 0, 0), ind(0, 2, 0)), Some(Why::Dialing));
        assert_eq!(routes_audio(ind(0, 3, 0), ind(1, 3, 0)), Some(Why::CallActive));
        // accept waiting (AT+CHLD=2): the first call goes on hold, the new one is active
        assert_eq!(routes_audio(ind(1, 1, 0), ind(1, 1, 1)), Some(Why::ActiveCallChanged));
        // resume
        assert_eq!(routes_audio(ind(1, 0, 1), ind(1, 0, 0)), Some(Why::ActiveCallChanged));
        // an observed +CIEV burst: call 0 then 1 within 250 ms (accept waiting)
        assert_eq!(routes_audio(ind(0, 1, 0), ind(1, 1, 0)), Some(Why::CallActive));
    }

    /// On a call, a second call rings, "Hold & Accept" sends
    /// AT+CHLD=2, and iOS used to move the audio to the PC. Both orders iOS reports it in release.
    #[test]
    fn hold_and_accept_a_waiting_call_releases() {
        let t0 = Instant::now();
        // as the spec orders it: callheld 1, then callsetup 0
        let mut g = Guard::default();
        let mut i = ind(1, 0, 0);
        let step = |g: &mut Guard, i: &mut Ind, next: Ind, ms: u64| {
            let r = g.on_indicators(*i, next, t0 + Duration::from_millis(ms));
            *i = next;
            r
        };
        assert_eq!(step(&mut g, &mut i, ind(1, 1, 0), 0), None, "the waiting call rings");
        assert_eq!(step(&mut g, &mut i, ind(1, 1, 1), 6000), Some(Why::ActiveCallChanged), "CHLD=2: held 1, active 1");
        assert_eq!(step(&mut g, &mut i, ind(1, 0, 1), 6050), None, "one release for the burst");
        assert!(g.hold_reconnect(t0 + Duration::from_millis(7000)));

        // as this iPhone sent it at 1797560326: callsetup 1, call 0, call 1, callsetup 0
        let mut g = Guard::default();
        let mut i = ind(1, 0, 0);
        assert_eq!(step(&mut g, &mut i, ind(1, 1, 0), 0), None);
        assert_eq!(step(&mut g, &mut i, ind(0, 1, 0), 6323), None);
        assert_eq!(step(&mut g, &mut i, ind(1, 1, 0), 6677), Some(Why::CallActive));
        assert_eq!(step(&mut g, &mut i, ind(1, 0, 1), 6727), None);
    }

    #[test]
    fn a_link_up_during_a_call_releases_once_per_call() {
        let t0 = Instant::now();
        let mut g = Guard::default();
        assert_eq!(g.on_link_up(ind(0, 0, 0), t0), None, "idle");
        assert_eq!(g.on_link_up(ind(0, 1, 0), t0), None, "ringing only");
        assert_eq!(g.on_link_up(ind(1, 0, 0), t0), Some(Why::LinkUpInCall));
        assert!(g.hold_reconnect(t0 + Duration::from_secs(1)));
        // the reconnect after that release: no loop
        assert_eq!(g.on_link_up(ind(1, 0, 0), t0 + Duration::from_secs(4)), None);
        // after an edge's release in the same call, its reconnect still gets the one link-up release
        let mut g = Guard::default();
        assert_eq!(g.on_indicators(ind(1, 1, 0), ind(1, 1, 1), t0), Some(Why::ActiveCallChanged));
        assert_eq!(g.on_link_up(ind(1, 0, 1), t0 + Duration::from_millis(3200)), Some(Why::LinkUpInCall));
        assert_eq!(g.on_link_up(ind(1, 0, 1), t0 + Duration::from_millis(6500)), None);
        // the next call gets its own
        g.on_indicators(ind(1, 0, 0), ind(0, 0, 0), t0 + Duration::from_secs(60));
        assert_eq!(g.on_link_up(ind(1, 0, 0), t0 + Duration::from_secs(90)), Some(Why::LinkUpInCall));
        // a held call with nothing active is still a call
        let mut g = Guard::default();
        assert_eq!(g.on_link_up(ind(0, 0, 2), t0), Some(Why::LinkUpInCall));
    }

    #[test]
    fn no_release_without_call_audio() {
        assert_eq!(routes_audio(ind(0, 0, 0), ind(0, 1, 0)), None, "a ring");
        assert_eq!(routes_audio(ind(1, 0, 0), ind(0, 0, 0)), None, "an end");
        assert_eq!(routes_audio(ind(1, 0, 0), ind(1, 0, 2)), None, "all calls held");
        assert_eq!(routes_audio(ind(1, 2, 0), ind(1, 3, 0)), None, "remote ringing");
        assert_eq!(routes_audio(ind(1, 0, 0), ind(1, 0, 0)), None);
    }

    #[test]
    fn a_burst_releases_once_and_the_link_waits_before_coming_back() {
        let t0 = Instant::now();
        let mut g = Guard::default();
        assert!(!g.hold_reconnect(t0), "nothing released yet");
        assert_eq!(g.on_indicators(ind(0, 1, 0), ind(1, 1, 0), t0), Some(Why::CallActive));
        assert!(g.hold_reconnect(t0 + Duration::from_millis(500)));
        assert_eq!(g.on_indicators(ind(1, 1, 0), ind(1, 1, 1), t0 + Duration::from_millis(300)), None);
        assert_eq!(g.on_codec_offer(t0 + Duration::from_secs(1)), None);
        assert!(!g.hold_reconnect(t0 + RECONNECT_AFTER));
        // a later swap releases again
        let t1 = t0 + RELEASE_GAP;
        assert_eq!(g.on_indicators(ind(1, 0, 1), ind(1, 0, 0), t1), Some(Why::ActiveCallChanged));
        assert_eq!(g.on_codec_offer(t1 + RELEASE_GAP), Some(Why::CodecOffer));
    }
}
