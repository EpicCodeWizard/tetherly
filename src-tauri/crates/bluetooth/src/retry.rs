//! Wake-ups for Tetherly's own Bluetooth connects. There is no backoff: every service (ANCS, HFP,
//! PBAP, A2DP, HID, the link and coordination carriers) retries forever at its own short pace,
//! 1 to 5 s, one attempt finishing before the next. A real event ([`kick`]: the phone's
//! connection showing up, radio on, setup completing, Repair or Pair ending) makes a waiting loop
//! try at once ([`generation`]).
//!
//! The phone's classic authentication requests are answered by the auth guard (`authguard.rs`),
//! registered at all times, so Windows never shows its "Add a device" toast for the phone.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

#[cfg(test)]
mod tests {
    use super::*;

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
