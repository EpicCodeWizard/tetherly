//! Wake-ups and pacing for Tetherly's own Bluetooth connects. Every service (ANCS, HFP, PBAP,
//! A2DP, HID, the link and coordination carriers) retries forever, one attempt finishing before
//! the next. A real event ([`kick`]: the phone's connection showing up, radio on, setup
//! completing, Repair or Pair ending, the iPhone app coming to the foreground) makes a waiting
//! loop try at once ([`generation`]).
//!
//! Classic connects (HFP, PBAP) back off while they fail ([`Backoff`]): each one pages the phone
//! when no classic link is up, and a page holds the PC's radio for up to 5.12 s, which starves
//! the LE link to the same phone. A phone answering a burst of connects with WSA 10055 kept
//! refusing for as long as they came every 6 s (connectivity.log 25 Dec, phone.log 20 Dec).
//! LE services keep their short pace.
//!
//! The phone's classic authentication requests are answered by the auth guard (`authguard.rs`),
//! registered at all times, so Windows never shows its "Add a device" toast for the phone.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What started a [`kick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The phone's connection showing up in a Windows device watcher.
    Watcher,
    /// Radio on, setup completing, Repair or Pair.
    Event,
}

static USER_FLOW: AtomicBool = AtomicBool::new(false);
static GEN: AtomicU64 = AtomicU64::new(0);

/// Bumped by every kick: a waiting loop retries at once when it changes.
pub fn generation() -> u64 {
    GEN.load(Ordering::SeqCst)
}

/// A real event: every waiting loop tries once now. Logged for events only (a watcher kick can
/// come often, and stays out of the log).
pub fn kick(source: Source, why: &str) {
    GEN.fetch_add(1, Ordering::SeqCst);
    if source == Source::Event {
        crate::btlog::log(serde_json::json!({ "retry": "kicked", "why": why }));
    }
}

/// A setup, Repair or Pair the user started is running.
pub fn user_flow_active() -> bool {
    USER_FLOW.load(Ordering::SeqCst)
}

/// A setup, Repair or Pair the user started is running (`on`) or ended. The auth guard reads the
/// phone's address again; the end kicks every waiting loop.
pub fn user_flow(on: bool, why: &str) {
    if USER_FLOW.swap(on, Ordering::SeqCst) == on {
        return;
    }
    crate::authguard::flow(on);
    if !on {
        kick(Source::Event, why);
    }
}

/// Pace of a classic connect loop: 5, 10, 20, then 30 s between failed tries; back to 5 s after
/// a success or a [`kick`] (which also tries at once).
#[derive(Debug)]
pub struct Backoff {
    fails: u32,
    last: Option<Instant>,
    gen: u64,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff { fails: 0, last: None, gen: generation() }
    }
}

impl Backoff {
    pub const STEPS: [Duration; 4] = [Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20), Duration::from_secs(30)];

    /// The wait after the last try.
    pub fn wait(&self) -> Duration {
        Self::STEPS[(self.fails.saturating_sub(1) as usize).min(Self::STEPS.len() - 1)]
    }

    /// A try is due: never tried, the wait is over, or a kick came since the last try (which
    /// also drops the wait back to the fast pace).
    pub fn due(&mut self, now: Instant) -> bool {
        self.due_at(now, generation())
    }

    fn due_at(&mut self, now: Instant, g: u64) -> bool {
        if g != self.gen {
            self.gen = g;
            self.fails = 0;
            return true;
        }
        self.last.is_none_or(|t| now.saturating_duration_since(t) >= self.wait())
    }

    /// A try ended: `ok` when the link came up.
    pub fn tried(&mut self, ok: bool, now: Instant) {
        self.last = Some(now);
        self.fails = if ok { 0 } else { self.fails.saturating_add(1) };
    }

    pub fn fails(&self) -> u32 {
        self.fails
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_tries_back_off_to_30_s_and_reset() {
        let t = Instant::now();
        // the generation is passed in: other tests kick the global one
        let g = 7;
        let mut b = Backoff { fails: 0, last: None, gen: g };
        let due = |b: &mut Backoff, at: Instant, g: u64| b.due_at(at, g);
        assert!(due(&mut b, t, g), "the first try is at once");
        let mut at = t;
        for want in [5, 10, 20, 30, 30, 30] {
            b.tried(false, at);
            assert!(!due(&mut b, at + Duration::from_secs(want) - Duration::from_millis(1), g), "{want} s");
            at += Duration::from_secs(want);
            assert!(due(&mut b, at, g), "{want} s");
        }
        // up again: the next drop retries at the fast pace
        b.tried(true, at);
        assert_eq!(b.wait(), Duration::from_secs(5));
        b.tried(false, at);
        b.tried(false, at);
        assert_eq!(b.wait(), Duration::from_secs(10));
        // a kick: at once, then the fast pace
        assert!(!due(&mut b, at + Duration::from_secs(1), g));
        assert!(due(&mut b, at + Duration::from_secs(1), g + 1));
        assert_eq!(b.wait(), Duration::from_secs(5));
        b.tried(false, at + Duration::from_secs(1));
        assert!(!due(&mut b, at + Duration::from_secs(2), g + 1), "the kick is used up");
    }

    #[test]
    fn a_kick_wakes_every_waiting_loop() {
        let g = generation();
        kick(Source::Watcher, "the phone connected");
        assert!(generation() > g);
        let g = generation();
        kick(Source::Event, "radio on");
        assert!(generation() > g);
    }
}
