//! CHLD: parse the AG's `+CHLD:` set and resolve a call action to the `AT+CHLD=`
//! argument for the current call state.

use crate::profile::call::Summary;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChldSupport {
    pub release_all_held: bool,      // 0
    pub release_active_accept: bool, // 1
    pub release_specific: bool,      // 1x  (enhanced call control)
    pub hold_active_accept: bool,    // 2
    pub private: bool,               // 2x  (enhanced call control)
    pub merge: bool,                 // 3
    pub transfer: bool,              // 4
}

impl ChldSupport {
    /// Parse the `+CHLD:` args, e.g. `(0,1,1x,2,2x,3,4)`.
    pub fn parse(args: &str) -> ChldSupport {
        let inner = args.trim().trim_start_matches('(').trim_end_matches(')');
        let mut s = ChldSupport::default();
        for tok in inner.split(',') {
            match tok.trim() {
                "0" => s.release_all_held = true,
                "1" => s.release_active_accept = true,
                "1x" => s.release_specific = true,
                "2" => s.hold_active_accept = true,
                "2x" => s.private = true,
                "3" => s.merge = true,
                "4" => s.transfer = true,
                _ => {}
            }
        }
        s
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Hold,
    Resume,
    Swap,
    AcceptWaiting,
    RejectWaiting,
    EndAndAccept,
    Merge,
    Transfer,
    HangupIndex(u32),
    PrivateIndex(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ChldError {
    #[error("{0}")]
    WrongState(&'static str),
    #[error("the phone did not advertise CHLD={0}")]
    Unsupported(&'static str),
}

/// Returns the part after `AT+CHLD=`.
pub fn resolve(action: Action, s: Summary, support: &ChldSupport) -> Result<String, ChldError> {
    use ChldError::*;
    match action {
        Action::Swap => {
            if s.active >= 1 && s.held >= 1 {
                need(support.hold_active_accept, "2")?;
                Ok("2".into())
            } else {
                Err(WrongState("swap needs one active and one held call"))
            }
        }
        Action::Hold => {
            if s.active >= 1 && s.held == 0 && s.waiting == 0 {
                need(support.hold_active_accept, "2")?;
                Ok("2".into())
            } else {
                Err(WrongState(
                    "hold needs exactly one active call and none held",
                ))
            }
        }
        Action::Resume => {
            if s.held >= 1 && s.active == 0 {
                need(support.hold_active_accept, "2")?;
                Ok("2".into())
            } else {
                Err(WrongState("resume needs a held call and none active"))
            }
        }
        Action::AcceptWaiting => {
            if s.waiting >= 1 {
                need(support.hold_active_accept, "2")?;
                Ok("2".into())
            } else {
                Err(WrongState("no waiting call"))
            }
        }
        Action::RejectWaiting => {
            if s.waiting >= 1 {
                need(support.release_all_held, "0")?;
                Ok("0".into())
            } else {
                Err(WrongState("no waiting call"))
            }
        }
        Action::EndAndAccept => {
            if s.waiting >= 1 || s.held >= 1 {
                need(support.release_active_accept, "1")?;
                Ok("1".into())
            } else {
                Err(WrongState("nothing waiting or held to accept"))
            }
        }
        Action::Merge => {
            if s.active >= 1 && s.held >= 1 {
                need(support.merge, "3")?;
                Ok("3".into())
            } else {
                Err(WrongState("merge needs one active and one held call"))
            }
        }
        Action::Transfer => {
            if s.active >= 1 && s.held >= 1 {
                need(support.transfer, "4")?;
                Ok("4".into())
            } else {
                Err(WrongState("transfer needs one active and one held call"))
            }
        }
        Action::HangupIndex(i) => {
            need(support.release_specific, "1x")?;
            Ok(format!("1{i}"))
        }
        Action::PrivateIndex(i) => {
            need(support.private, "2x")?;
            Ok(format!("2{i}"))
        }
    }
}

fn need(supported: bool, what: &'static str) -> Result<(), ChldError> {
    if supported {
        Ok(())
    } else {
        Err(ChldError::Unsupported(what))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_support() -> ChldSupport {
        ChldSupport::parse("(0,1,1x,2,2x,3,4)")
    }

    fn summary(active: usize, held: usize, waiting: usize) -> Summary {
        Summary {
            active,
            held,
            waiting,
            ..Summary::default()
        }
    }

    #[test]
    fn parse_full_chld_set() {
        let s = full_support();
        assert!(s.release_all_held);
        assert!(s.release_active_accept);
        assert!(s.release_specific);
        assert!(s.hold_active_accept);
        assert!(s.private);
        assert!(s.merge);
        assert!(s.transfer);
    }

    #[test]
    fn parse_partial_set_without_enhanced() {
        let s = ChldSupport::parse("(0,1,2,3)");
        assert!(!s.release_specific);
        assert!(!s.private);
        assert!(s.merge);
    }

    #[test]
    fn swap_maps_to_2() {
        let r = resolve(Action::Swap, summary(1, 1, 0), &full_support());
        assert_eq!(r.unwrap(), "2");
    }

    #[test]
    fn hold_and_resume_are_context_sensitive() {
        assert_eq!(
            resolve(Action::Hold, summary(1, 0, 0), &full_support()).unwrap(),
            "2"
        );
        assert_eq!(
            resolve(Action::Resume, summary(0, 1, 0), &full_support()).unwrap(),
            "2"
        );
        // hold with a held call already present is the wrong state
        assert!(resolve(Action::Hold, summary(1, 1, 0), &full_support()).is_err());
    }

    #[test]
    fn waiting_actions() {
        assert_eq!(
            resolve(Action::AcceptWaiting, summary(1, 0, 1), &full_support()).unwrap(),
            "2"
        );
        assert_eq!(
            resolve(Action::RejectWaiting, summary(1, 0, 1), &full_support()).unwrap(),
            "0"
        );
        assert_eq!(
            resolve(Action::EndAndAccept, summary(1, 0, 1), &full_support()).unwrap(),
            "1"
        );
    }

    #[test]
    fn merge_and_transfer() {
        assert_eq!(
            resolve(Action::Merge, summary(1, 1, 0), &full_support()).unwrap(),
            "3"
        );
        assert_eq!(
            resolve(Action::Transfer, summary(1, 1, 0), &full_support()).unwrap(),
            "4"
        );
    }

    #[test]
    fn enhanced_indices() {
        assert_eq!(
            resolve(Action::HangupIndex(2), summary(2, 0, 0), &full_support()).unwrap(),
            "12"
        );
        assert_eq!(
            resolve(Action::PrivateIndex(1), summary(2, 0, 0), &full_support()).unwrap(),
            "21"
        );
    }

    #[test]
    fn unsupported_enhanced_is_rejected() {
        let basic = ChldSupport::parse("(0,1,2,3)");
        assert_eq!(
            resolve(Action::HangupIndex(1), summary(2, 0, 0), &basic),
            Err(ChldError::Unsupported("1x"))
        );
    }

    #[test]
    fn wrong_state_rejected() {
        assert!(matches!(
            resolve(Action::Swap, summary(1, 0, 0), &full_support()),
            Err(ChldError::WrongState(_))
        ));
    }
}
