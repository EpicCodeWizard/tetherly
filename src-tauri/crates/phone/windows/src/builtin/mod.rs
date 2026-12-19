//! Built-in Windows Bluetooth stack backend (no dongle).
//! Holds the portable parts: the per-command capability map, the backend trait
//! and a null backend for tests; the Windows engines sit behind `builtin`.

use std::sync::Arc;

use crate::command::Command;
use crate::prompt::{Phase, PromptState};

#[cfg(all(windows, feature = "builtin"))]
pub mod bthf;
#[cfg(all(windows, feature = "builtin"))]
pub use bluetooth::hfp::builtin::btsock;
#[cfg(all(windows, feature = "builtin"))]
pub mod hotkey;
#[cfg(all(windows, feature = "builtin"))]
pub mod phoneline;
#[cfg(all(windows, feature = "builtin"))]
pub use bluetooth::hfp::builtin::rfcomm;
#[cfg(all(windows, feature = "builtin"))]
pub mod slc;
#[cfg(all(windows, feature = "builtin"))]
pub use bluetooth::com as winrt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// Windows call API (`PhoneLine`/`PhoneCall`).
    PhoneLine,
    /// Our AT state machine over an RFCOMM socket; no audio.
    RfcommAt,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    Supported { via: Via, note: &'static str },
    Unsupported { note: &'static str },
}

impl Capability {
    pub fn is_supported(&self) -> bool {
        matches!(self, Capability::Supported { .. })
    }
    fn phoneline(note: &'static str) -> Capability {
        Capability::Supported {
            via: Via::PhoneLine,
            note,
        }
    }
    fn rfcomm(note: &'static str) -> Capability {
        Capability::Supported {
            via: Via::RfcommAt,
            note,
        }
    }
    fn local(note: &'static str) -> Capability {
        Capability::Supported {
            via: Via::Local,
            note,
        }
    }
    fn no(note: &'static str) -> Capability {
        Capability::Unsupported { note }
    }
}

pub fn capability(cmd: &Command) -> Capability {
    use Command::*;
    match cmd {
        Help(_) | Empty | Quit | Log(_) | Stats => Capability::local("console-local"),

        Connect(_) => Capability::phoneline("PhoneLineTransportDevice.Connect"),
        Disconnect => Capability::phoneline("PhoneLineTransportDevice registration/connect"),
        Status => Capability::phoneline("PhoneLine + transport state"),
        Devices => Capability::phoneline("enumerate PhoneLineTransportDevice"),
        Forget(_) => Capability::local("removes our saved device selection"),
        Pair => Capability::no("pairing is done in Windows Settings > Bluetooth"),

        Dial(_) => Capability::phoneline("PhoneLine.Dial"),
        DialLast => Capability::rfcomm("AT+BLDN (no PhoneLine redial API)"),
        Answer => Capability::phoneline("PhoneCall.AcceptIncoming"),
        Reject => Capability::phoneline("PhoneCall.RejectIncoming"),
        Hangup(None) => Capability::phoneline("PhoneCall.End"),
        Hangup(Some(_)) => Capability::phoneline("PhoneCall.End on the indexed call"),
        Hold => Capability::phoneline("PhoneCall.Hold"),
        Resume => Capability::phoneline("PhoneCall.ResumeFromHold"),
        Swap => Capability::phoneline("Hold active + ResumeFromHold the other"),
        AcceptWaiting => Capability::phoneline("Hold active + AcceptIncoming waiting"),
        RejectWaiting => Capability::phoneline("PhoneCall.RejectIncoming on the waiting call"),
        EndAndAccept => Capability::phoneline("End active + AcceptIncoming waiting"),
        Merge => Capability::rfcomm("AT+CHLD=3 (PhoneCall has no conference API)"),
        TransferCalls => Capability::rfcomm("AT+CHLD=4"),
        Private(_) => Capability::rfcomm("AT+CHLD=2x"),
        Rh(_) => Capability::rfcomm("AT+BTRH (Response & Hold not in PhoneCall)"),

        Dtmf(_) => Capability::phoneline("PhoneCall.SendDtmfKey"),
        Keypad => Capability::phoneline("live PhoneCall.SendDtmfKey"),

        Calls => Capability::phoneline("PhoneLine.GetAllActivePhoneCalls"),
        At(_) => Capability::rfcomm("raw AT over the RFCOMM-AT socket"),
    }
}

pub fn available() -> bool {
    cfg!(all(windows, feature = "builtin"))
}

pub trait BuiltinBackend {
    /// Returns lines to print.
    fn connect(&mut self, device: Option<&str>) -> Vec<String>;
    /// Returns lines to print.
    fn handle(&mut self, cmd: Command) -> Vec<String>;
    fn prompt(&self) -> PromptState;
    fn should_quit(&self) -> bool;
    /// Drives bare-DTMF parsing.
    fn call_active(&self) -> bool {
        self.prompt().phase == Phase::InCall
    }
    /// Callable from another thread to abort a blocking `connect`; `None` when connect cannot block.
    fn interrupter(&self) -> Option<Box<dyn Fn() + Send + Sync>> {
        None
    }
    /// Reads the live prompt state from any thread; `None` when the state only changes inside
    /// `connect` and `handle` (then the console's own checks see every change).
    fn prompt_reader(&self) -> Option<Arc<dyn Fn() -> PromptState + Send + Sync>> {
        None
    }
    /// `f` runs on the backend's own thread after it changed the state on its own (a RING, a
    /// +CIEV), so the change goes out at once instead of on the console's next poll.
    fn on_change(&mut self, _f: Arc<dyn Fn() + Send + Sync>) {}
    /// Asks the phone for its call list again (`AT+CLCC`); the reply updates the prompt state.
    fn refresh_calls(&mut self) {}
    /// The link to the phone is up; false makes the console retry every 5 s.
    fn connected(&self) -> bool {
        true
    }
    /// A background retry may page the phone now. Every backend retries forever at the caller's
    /// pace (no backoff, see [`bluetooth::retry`]).
    fn may_retry(&self) -> bool {
        true
    }
    /// One more connect after a failure or a drop. Returns lines to print.
    fn retry(&mut self) -> Vec<String> {
        self.connect(None)
    }
}

/// Off-Windows and test backend: reports how the built-in stack would service
/// each command, without touching WinRT.
#[derive(Default)]
pub struct NullBuiltinBackend {
    prompt: PromptState,
    connected: bool,
    quit: bool,
}

impl NullBuiltinBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BuiltinBackend for NullBuiltinBackend {
    fn connect(&mut self, _device: Option<&str>) -> Vec<String> {
        self.connected = true;
        self.prompt.phase = Phase::Idle;
        vec!["[built-in] connected via the Windows stack (simulated)".into()]
    }

    fn handle(&mut self, cmd: Command) -> Vec<String> {
        match &cmd {
            Command::Empty => return vec![],
            Command::Quit => {
                self.quit = true;
                return vec!["bye".into()];
            }
            Command::Connect(d) => return self.connect(d.as_deref()),
            _ => {}
        }
        match capability(&cmd) {
            Capability::Unsupported { note } => {
                vec![format!("not available on the built-in stack: {note}")]
            }
            Capability::Supported { via, note } => {
                self.simulate(&cmd);
                let tag = match via {
                    Via::PhoneLine => "PhoneLine",
                    Via::RfcommAt => "RFCOMM-AT",
                    Via::Local => "local",
                };
                vec![format!("[{tag}] {note}")]
            }
        }
    }

    fn prompt(&self) -> PromptState {
        self.prompt.clone()
    }
    fn should_quit(&self) -> bool {
        self.quit
    }
}

impl NullBuiltinBackend {
    fn simulate(&mut self, cmd: &Command) {
        match cmd {
            Command::Dial(_) => {
                self.prompt.phase = Phase::InCall;
                self.prompt.in_call_secs = Some(0);
            }
            Command::Answer => {
                self.prompt.phase = Phase::InCall;
                self.prompt.in_call_secs = Some(0);
            }
            Command::Reject | Command::Hangup(_) => {
                self.prompt.phase = if self.connected {
                    Phase::Idle
                } else {
                    Phase::Disconnected
                };
                self.prompt.in_call_secs = None;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::RhAction;

    #[test]
    fn call_control_is_phoneline() {
        for c in [
            Command::Dial("+1".into()),
            Command::Answer,
            Command::Reject,
            Command::Hangup(None),
            Command::Hold,
            Command::Resume,
            Command::Swap,
            Command::Dtmf("1".into()),
            Command::Calls,
        ] {
            assert!(
                matches!(
                    capability(&c),
                    Capability::Supported {
                        via: Via::PhoneLine,
                        ..
                    }
                ),
                "{c:?} should route via PhoneLine, got {:?}",
                capability(&c)
            );
        }
    }

    #[test]
    fn advanced_at_features_route_to_rfcomm() {
        for c in [
            Command::Merge,
            Command::TransferCalls,
            Command::Private(1),
            Command::Rh(RhAction::Hold),
            Command::At("+CLCC".into()),
            Command::DialLast,
        ] {
            assert!(matches!(
                capability(&c),
                Capability::Supported {
                    via: Via::RfcommAt,
                    ..
                }
            ));
        }
    }

    #[test]
    fn pairing_is_unsupported_on_builtin() {
        assert!(!capability(&Command::Pair).is_supported());
    }

    #[test]
    fn null_backend_tracks_state() {
        let mut b = NullBuiltinBackend::new();
        b.connect(None);
        assert_eq!(b.prompt().phase, Phase::Idle);
        b.handle(Command::Dial("+15551234567".into()));
        assert_eq!(b.prompt().phase, Phase::InCall);
        assert!(b.call_active());
        b.handle(Command::Hangup(None));
        assert_eq!(b.prompt().phase, Phase::Idle);
    }

    #[test]
    fn null_backend_reports_unsupported() {
        let mut b = NullBuiltinBackend::new();
        b.connect(None);
        let out = b.handle(Command::Pair);
        assert!(out[0].contains("not available"));
    }

    #[test]
    fn quit_flag() {
        let mut b = NullBuiltinBackend::new();
        b.handle(Command::Quit);
        assert!(b.should_quit());
    }
}
