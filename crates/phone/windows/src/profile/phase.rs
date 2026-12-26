//! The call phase from the AG's `call`, `callsetup` and `callheld` indicators, with the
//! `+CLCC` list as the referee for an end. No timers: an outgoing call stays up for as long as
//! the AG says it is dialing or alerting, however late the far end answers.
//!
//! A call ends only when the indicators all read 0 and an `AT+CLCC` sent after that change
//! comes back empty. The AG updates one indicator per `+CIEV`, so a sequence such as
//! `callsetup=0` before `call=1` (a late answer) or `call=0` before `callheld=1` (a hold or a
//! swap) passes through an all-zero state for a moment; that state alone is never an end.

use crate::profile::call::{Call, CallState};
use crate::prompt::Phase;

/// What the indicators alone say.
pub fn from_indicators(call: u32, setup: u32, held: u32) -> Phase {
    if call == 1 || held != 0 {
        // a held call is a call: callheld 1 (active and held) or 2 (held, none active)
        Phase::InCall
    } else if setup == 1 {
        Phase::Ringing
    } else if setup == 2 || setup == 3 {
        // outgoing, dialing or alerting
        Phase::InCall
    } else {
        Phase::Idle
    }
}

/// What a `+CLCC` list says.
pub fn from_calls(calls: &[Call]) -> Phase {
    if calls.iter().any(|c| c.state != CallState::Incoming) {
        Phase::InCall
    } else if calls.is_empty() {
        Phase::Idle
    } else {
        Phase::Ringing
    }
}

fn up(p: Phase) -> bool {
    matches!(p, Phase::Ringing | Phase::InCall)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tracker {
    /// Last phase reported.
    pub phase: Option<Phase>,
    /// Indicators read all 0 while a call was up: the end waits for the `AT+CLCC` with this
    /// sequence number (or a later one).
    end_after: Option<u64>,
}

impl Tracker {
    /// After an indicator change. `next_clcc` is the sequence number the `AT+CLCC` sent for this
    /// change will carry.
    pub fn on_indicators(&mut self, call: u32, setup: u32, held: u32, next_clcc: u64) -> Phase {
        let p = from_indicators(call, setup, held);
        let shown = match (p, self.phase) {
            (Phase::Idle, Some(prev)) if up(prev) => {
                // keep the earliest pending check: a later all-zero change is the same gap
                self.end_after.get_or_insert(next_clcc);
                prev
            }
            _ => {
                self.end_after = None;
                p
            }
        };
        self.phase = Some(shown);
        shown
    }

    /// After the final result of the `AT+CLCC` numbered `seq`; `calls` is its list (empty for
    /// none or an error). Returns the phase when this reply changes it.
    pub fn on_clcc(&mut self, seq: u64, calls: &[Call], ok: bool) -> Option<Phase> {
        let wanted = self.end_after?;
        if seq < wanted {
            // sent before the change: stale
            return None;
        }
        self.end_after = None;
        let p = if ok { from_calls(calls) } else { Phase::Idle };
        let changed = self.phase != Some(p);
        self.phase = Some(p);
        changed.then_some(p)
    }

    /// A call's end is waiting for the AG's call list.
    pub fn end_pending(&self) -> bool {
        self.end_after.is_some()
    }

    /// The link went down or came up anew.
    pub fn reset(&mut self) {
        *self = Tracker::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::cind::{self, Indicators};

    const IOS_TEST: &str = "(\"call\",(0,1)),(\"callsetup\",(0,3)),(\"service\",(0,1)),(\"signal\",(0,5)),(\"roam\",(0,1)),(\"battchg\",(0,5)),(\"callheld\",(0,2))";

    /// A phone and our tracker, fed `+CIEV` lines and `+CLCC` replies.
    struct Sim {
        ind: Indicators,
        t: Tracker,
        seq: u64,
        phases: Vec<Phase>,
    }

    impl Sim {
        fn new() -> Sim {
            let mut ind = Indicators::parse_test(IOS_TEST);
            ind.set_values("0,0,1,4,0,3,0");
            let mut t = Tracker::default();
            t.on_indicators(0, 0, 0, 0);
            Sim { ind, t, seq: 0, phases: vec![] }
        }
        /// One `+CIEV: <name>,<value>`; every call indicator change sends an `AT+CLCC`.
        fn ciev(&mut self, name: &str, v: u32) -> u64 {
            let idx = self.ind.index_of(name).unwrap();
            self.ind.apply_ciev(idx, v);
            self.seq += 1;
            let p = self.t.on_indicators(self.ind.call(), self.ind.callsetup(), self.ind.callheld(), self.seq);
            self.phases.push(p);
            self.seq
        }
        fn clcc(&mut self, seq: u64, lines: &[&str]) {
            let calls: Vec<Call> = lines.iter().map(|l| Call::parse_clcc(l).unwrap()).collect();
            if let Some(p) = self.t.on_clcc(seq, &calls, true) {
                self.phases.push(p);
            }
        }
        fn now(&self) -> Phase {
            self.t.phase.unwrap()
        }
        fn never_idle(&self) -> bool {
            !self.phases.contains(&Phase::Idle)
        }
    }

    #[test]
    fn hold_then_resume_stays_in_call() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALLSETUP, 2);
        s.ciev(cind::IND_CALLSETUP, 3);
        s.ciev(cind::IND_CALL, 1);
        s.ciev(cind::IND_CALLSETUP, 0);
        // AT+CHLD=2 with one call: held, none active
        let q = s.ciev(cind::IND_CALLHELD, 2);
        assert_eq!(s.now(), Phase::InCall);
        s.clcc(q, &["1,0,1,0,0,\"5551234\",129"]);
        // AT+CHLD=2 again: back to active
        let q = s.ciev(cind::IND_CALLHELD, 0);
        s.clcc(q, &["1,0,0,0,0,\"5551234\",129"]);
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.never_idle(), "{:?}", s.phases);
    }

    #[test]
    fn a_transient_call_0_during_hold_is_not_an_end() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALL, 1);
        // an AG that drops call before it raises callheld
        let q1 = s.ciev(cind::IND_CALL, 0);
        assert_eq!(s.now(), Phase::InCall, "all zero for a moment");
        let q2 = s.ciev(cind::IND_CALLHELD, 2);
        assert_eq!(s.now(), Phase::InCall);
        // the reply to the first refresh lists the held call
        s.clcc(q1, &["1,0,1,0,0,\"5551234\",129"]);
        s.clcc(q2, &["1,0,1,0,0,\"5551234\",129"]);
        // resume, the same way round
        let q3 = s.ciev(cind::IND_CALLHELD, 0);
        let q4 = s.ciev(cind::IND_CALL, 1);
        s.clcc(q3, &["1,0,0,0,0,\"5551234\",129"]);
        s.clcc(q4, &["1,0,0,0,0,\"5551234\",129"]);
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.never_idle(), "{:?}", s.phases);
    }

    #[test]
    fn swap_with_two_calls_stays_in_call() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALL, 1);
        s.ciev(cind::IND_CALLSETUP, 1); // waiting call
        s.ciev(cind::IND_CALLHELD, 1); // AT+CHLD=2: hold active, accept waiting
        s.ciev(cind::IND_CALLSETUP, 0);
        for _ in 0..3 {
            s.ciev(cind::IND_CALLHELD, 1); // swap: the AG repeats callheld=1
        }
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.never_idle());
    }

    #[test]
    fn late_answer_with_callsetup_cleared_first_connects() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALLSETUP, 2);
        s.ciev(cind::IND_CALLSETUP, 3);
        // alerting for as long as the far end takes: no timer here
        let q = s.ciev(cind::IND_CALLSETUP, 0);
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.t.end_pending());
        s.ciev(cind::IND_CALL, 1);
        assert!(!s.t.end_pending());
        // the stale reply to the earlier refresh changes nothing
        s.clcc(q, &["1,0,0,0,0,\"5551234\",129"]);
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.never_idle(), "{:?}", s.phases);
    }

    #[test]
    fn late_answer_in_spec_order_connects() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALLSETUP, 2);
        s.ciev(cind::IND_CALLSETUP, 3);
        s.ciev(cind::IND_CALL, 1);
        s.ciev(cind::IND_CALLSETUP, 0);
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.never_idle());
    }

    #[test]
    fn the_clcc_list_keeps_a_call_up_when_the_indicators_lag() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALLSETUP, 2);
        s.ciev(cind::IND_CALLSETUP, 3);
        let q = s.ciev(cind::IND_CALLSETUP, 0);
        // the AG's list already has the call active before call=1 comes
        s.clcc(q, &["1,0,0,0,0,\"5551234\",129"]);
        assert_eq!(s.now(), Phase::InCall);
        assert!(s.never_idle());
    }

    #[test]
    fn an_unanswered_outgoing_call_ends_when_the_list_is_empty() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALLSETUP, 2);
        s.ciev(cind::IND_CALLSETUP, 3);
        let q = s.ciev(cind::IND_CALLSETUP, 0);
        assert_eq!(s.now(), Phase::InCall);
        s.clcc(q, &[]);
        assert_eq!(s.now(), Phase::Idle);
    }

    #[test]
    fn a_hang_up_ends_the_call() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALL, 1);
        let q = s.ciev(cind::IND_CALL, 0);
        s.clcc(q, &[]);
        assert_eq!(s.now(), Phase::Idle);
    }

    #[test]
    fn a_failed_clcc_falls_back_to_the_indicators() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALL, 1);
        let q = s.ciev(cind::IND_CALL, 0);
        assert_eq!(s.t.on_clcc(q, &[], false), Some(Phase::Idle));
    }

    #[test]
    fn a_missed_incoming_call_ends() {
        let mut s = Sim::new();
        s.ciev(cind::IND_CALLSETUP, 1);
        assert_eq!(s.now(), Phase::Ringing);
        let q = s.ciev(cind::IND_CALLSETUP, 0);
        assert_eq!(s.now(), Phase::Ringing);
        s.clcc(q, &[]);
        assert_eq!(s.now(), Phase::Idle);
    }

    #[test]
    fn a_held_call_alone_is_in_call() {
        assert_eq!(from_indicators(0, 0, 2), Phase::InCall);
        assert_eq!(from_indicators(0, 0, 1), Phase::InCall);
        assert_eq!(from_indicators(1, 1, 0), Phase::InCall, "call waiting");
        assert_eq!(from_indicators(0, 1, 0), Phase::Ringing);
        assert_eq!(from_indicators(0, 0, 0), Phase::Idle);
    }
}
