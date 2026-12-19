//! The on-screen stack of `scenario="incomingCall"` toasts, the only toasts Windows 11 shows
//! side by side (up to 3). The newest `cap` stay on screen; the oldest leaves first, across all
//! apps, and each leaves after its dwell (incomingCall toasts never time out by themselves).
//! Remove then push, with no delay (the owner's choice): before a 4th banner is posted the
//! oldest is hidden. Pure: the toaster does the `Hide()` and `Show()` calls.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Windows shows at most 3 incomingCall toasts at once.
pub const STACK_MAX: usize = 3;
/// How long a notification stays on screen, about a normal banner's time.
pub const STACK_DWELL: Duration = Duration::from_secs(6);

#[derive(Debug)]
pub struct Slot<T> {
    pub uid: u32,
    /// Tells a re-posted toast of the same uid from the one it replaced.
    pub serial: u64,
    /// `None`: a ringing call, never timed out or evicted.
    pub deadline: Option<Instant>,
    pub payload: T,
}

pub struct Stack<T> {
    cap: usize,
    dwell: Duration,
    /// On screen, oldest first.
    slots: VecDeque<Slot<T>>,
}

impl<T> Stack<T> {
    pub fn new(cap: usize, dwell: Duration) -> Self {
        Stack {
            cap: cap.max(1),
            dwell,
            slots: VecDeque::new(),
        }
    }

    /// Before posting `uid`: takes out what must be hidden first so the new banner fits,
    /// oldest first. An older slot of the same uid is dropped without a Hide: the new toast
    /// replaces it by tag.
    pub fn make_room(&mut self, uid: u32) -> Vec<Slot<T>> {
        self.forget_uid(uid);
        let mut out = Vec::new();
        while self.slots.len() >= self.cap {
            let Some(i) = self.slots.iter().position(|s| s.deadline.is_some()) else {
                // only calls on screen; Windows queues the new one
                break;
            };
            if let Some(s) = self.slots.remove(i) {
                out.push(s);
            }
        }
        out
    }

    /// After posting `uid`: it is the newest banner.
    pub fn push(&mut self, uid: u32, serial: u64, pinned: bool, now: Instant, payload: T) {
        self.forget_uid(uid);
        self.slots.push_back(Slot {
            uid,
            serial,
            deadline: (!pinned).then(|| now + self.dwell),
            payload,
        });
    }

    /// Takes out every slot whose dwell is over, oldest first.
    pub fn due(&mut self, now: Instant) -> Vec<Slot<T>> {
        let mut out = Vec::new();
        let mut keep = VecDeque::with_capacity(self.slots.len());
        for s in self.slots.drain(..) {
            if s.deadline.is_some_and(|d| d <= now) {
                out.push(s);
            } else {
                keep.push_back(s);
            }
        }
        self.slots = keep;
        out
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.slots.iter().filter_map(|s| s.deadline).min()
    }

    /// The toast left the screen on its own (clicked, X): only if `serial` still names it.
    pub fn forget(&mut self, uid: u32, serial: u64) -> bool {
        match self
            .slots
            .iter()
            .position(|s| s.uid == uid && s.serial == serial)
        {
            Some(i) => {
                self.slots.remove(i);
                true
            }
            None => false,
        }
    }

    pub fn forget_uid(&mut self, uid: u32) -> Option<Slot<T>> {
        let i = self.slots.iter().position(|s| s.uid == uid)?;
        self.slots.remove(i)
    }

    /// Everything still on screen.
    pub fn drain(&mut self) -> Vec<Slot<T>> {
        self.slots.drain(..).collect()
    }

    /// On screen, oldest first.
    pub fn uids(&self) -> Vec<u32> {
        self.slots.iter().map(|s| s.uid).collect()
    }
}

/// incomingCall toasts stack from Windows 11 22000.588; below that, one toast per app.
pub fn stacking_supported(build: u32, revision: u32) -> bool {
    build > 22000 || (build == 22000 && revision >= 588)
}

/// `DeviceFamilyVersion` packs major.minor.build.revision as four 16-bit fields.
pub fn decode_build_revision(version: &str) -> Option<(u32, u32)> {
    let v: u64 = version.trim().parse().ok()?;
    Some((((v >> 16) & 0xFFFF) as u32, (v & 0xFFFF) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack() -> Stack<()> {
        Stack::new(STACK_MAX, STACK_DWELL)
    }

    fn uids(v: &[Slot<()>]) -> Vec<u32> {
        v.iter().map(|s| s.uid).collect()
    }

    /// Remove then push, as the toaster does.
    fn post(s: &mut Stack<()>, uid: u32, serial: u64, pinned: bool, at: Instant) -> Vec<u32> {
        let hidden = uids(&s.make_room(uid));
        s.push(uid, serial, pinned, at, ());
        hidden
    }

    #[test]
    fn keeps_newest_three_and_hides_the_oldest_before_the_push() {
        let t0 = Instant::now();
        let mut s = stack();
        for uid in 1..=3 {
            assert!(post(&mut s, uid, uid as u64, false, t0).is_empty());
        }
        assert_eq!(s.uids(), [1, 2, 3]);
        assert_eq!(uids(&s.make_room(4)), [1], "hidden before 4 is posted");
        assert_eq!(s.uids(), [2, 3], "a free slot for the new banner");
        s.push(4, 4, false, t0, ());
        assert_eq!(post(&mut s, 5, 5, false, t0), [2]);
        assert_eq!(s.uids(), [3, 4, 5]);
    }

    #[test]
    fn a_fast_burst_of_five_shows_each_in_order() {
        // the owner's 5 texts: 1, 2, 3, then 4 must not be lost
        let t0 = Instant::now();
        let mut s = stack();
        let mut hidden = Vec::new();
        let mut seen = Vec::new();
        for (i, uid) in [1u32, 2, 3, 4, 5].into_iter().enumerate() {
            let at = t0 + Duration::from_millis(300 * i as u64);
            hidden.extend(post(&mut s, uid, i as u64, false, at));
            // never more than 3 up when the new one is posted
            assert!(s.uids().len() <= STACK_MAX);
            seen.push(*s.uids().last().unwrap());
        }
        assert_eq!(seen, [1, 2, 3, 4, 5], "each one goes on screen, in order");
        assert_eq!(hidden, [1, 2], "the oldest leave first");
        assert_eq!(s.uids(), [3, 4, 5]);
    }

    #[test]
    fn each_toast_leaves_after_its_dwell() {
        let t0 = Instant::now();
        let mut s = stack();
        post(&mut s, 1, 1, false, t0);
        post(&mut s, 2, 2, false, t0 + Duration::from_secs(2));
        assert_eq!(s.next_deadline(), Some(t0 + STACK_DWELL));
        assert!(s.due(t0 + Duration::from_secs(5)).is_empty());
        assert_eq!(uids(&s.due(t0 + STACK_DWELL)), [1]);
        assert_eq!(s.next_deadline(), Some(t0 + Duration::from_secs(8)));
        assert_eq!(uids(&s.due(t0 + Duration::from_secs(9))), [2]);
        assert_eq!(s.next_deadline(), None);
    }

    #[test]
    fn an_evicted_toast_is_not_hidden_again_at_its_dwell() {
        let t0 = Instant::now();
        let mut s = stack();
        for uid in 1..=3 {
            post(&mut s, uid, uid as u64, false, t0);
        }
        assert_eq!(post(&mut s, 4, 4, false, t0 + Duration::from_secs(1)), [1]);
        assert_eq!(uids(&s.due(t0 + STACK_DWELL)), [2, 3]);
        assert!(s.due(t0 + STACK_DWELL).is_empty());
    }

    #[test]
    fn an_update_replaces_in_place_and_restarts_its_dwell() {
        let t0 = Instant::now();
        let mut s = stack();
        post(&mut s, 1, 1, false, t0);
        post(&mut s, 2, 2, false, t0);
        let later = t0 + Duration::from_secs(4);
        assert!(
            post(&mut s, 1, 3, false, later).is_empty(),
            "no Hide for a tag replace"
        );
        assert_eq!(s.uids(), [2, 1], "the update is now the newest");
        assert_eq!(uids(&s.due(t0 + STACK_DWELL)), [2]);
        assert_eq!(s.next_deadline(), Some(later + STACK_DWELL));
        // an update of one of 3 on screen does not push anything out
        post(&mut s, 5, 5, false, later);
        post(&mut s, 6, 6, false, later);
        assert!(post(&mut s, 5, 7, false, later).is_empty());
    }

    #[test]
    fn one_fifo_across_apps_keeps_the_newest_three() {
        // 5 from A, 2 from B, 2 from A: the screen ends with B2, A6, A7
        let t0 = Instant::now();
        let mut s = stack();
        let order = [10, 11, 12, 13, 14, 20, 21, 15, 16];
        let mut hidden = Vec::new();
        for (i, uid) in order.into_iter().enumerate() {
            hidden.extend(post(&mut s, uid, i as u64, false, t0));
        }
        assert_eq!(s.uids(), [21, 15, 16]);
        assert_eq!(
            hidden,
            [10, 11, 12, 13, 14, 20],
            "oldest first, whatever the app"
        );
    }

    #[test]
    fn calls_are_never_evicted_or_timed_out() {
        let t0 = Instant::now();
        let mut s = stack();
        post(&mut s, 9, 1, true, t0);
        post(&mut s, 1, 2, false, t0);
        post(&mut s, 2, 3, false, t0);
        assert_eq!(post(&mut s, 3, 4, false, t0), [1], "skips the call");
        assert_eq!(uids(&s.due(t0 + Duration::from_secs(60))), [2, 3]);
        assert_eq!(s.uids(), [9]);
        let mut calls = stack();
        for uid in 1..=3 {
            post(&mut calls, uid, uid as u64, true, t0);
        }
        assert!(post(&mut calls, 4, 4, false, t0).is_empty(), "nothing to evict");
    }

    #[test]
    fn forget_needs_the_matching_serial() {
        let t0 = Instant::now();
        let mut s = stack();
        post(&mut s, 1, 1, false, t0);
        post(&mut s, 1, 2, false, t0);
        assert!(
            !s.forget(1, 1),
            "a replaced toast's late Dismissed is ignored"
        );
        assert_eq!(s.uids(), [1]);
        assert!(s.forget(1, 2));
        assert!(s.uids().is_empty());
        post(&mut s, 5, 3, false, t0);
        assert_eq!(s.forget_uid(5).map(|x| x.serial), Some(3));
        assert!(s.forget_uid(5).is_none());
    }

    #[test]
    fn gate_is_22000_588() {
        assert!(!stacking_supported(19045, 9999));
        assert!(!stacking_supported(22000, 587));
        assert!(stacking_supported(22000, 588));
        assert!(stacking_supported(22621, 0));
        assert!(stacking_supported(26300, 10251));
        let packed: u64 = (10u64 << 48) | (22000u64 << 16) | 588;
        assert_eq!(
            decode_build_revision(&packed.to_string()),
            Some((22000, 588))
        );
        assert_eq!(decode_build_revision("x"), None);
    }
}
