//! Console line parsing: aliases, dial-number cleanup, bare DTMF in a call.
//! Call actions only (call audio stays on the phone). Syntax only; whether a command is legal in the current call state is the backend's call.

use crate::number;

/// Response & Hold (`AT+BTRH`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RhAction {
    Hold,
    Accept,
    Reject,
    Query,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogArg {
    Level(String),
    AtOn,
    AtOff,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Help(Option<String>),
    Status,
    Connect(Option<String>),
    Disconnect,
    Pair,
    Devices,
    Forget(String),
    Dial(String),
    DialLast,
    Answer,
    Reject,
    Hangup(Option<u32>),
    Hold,
    Resume,
    Swap,
    AcceptWaiting,
    RejectWaiting,
    EndAndAccept,
    Merge,
    TransferCalls,
    Private(u32),
    Rh(RhAction),
    Dtmf(String),
    Keypad,
    Calls,
    At(String),
    Stats,
    Log(LogArg),
    Quit,
    Empty,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Context {
    pub call_active: bool,
}

/// The error string is ready to print and carries a `help` hint.
pub fn parse(line: &str, ctx: Context) -> Result<Command, String> {
    // some shells prepend a BOM to piped input
    let trimmed = line.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(Command::Empty);
    }

    if ctx.call_active && number::is_dtmf_only(trimmed) {
        return Ok(Command::Dtmf(
            number::dtmf_digits(trimmed).into_iter().collect(),
        ));
    }

    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next().unwrap().to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();
    let arg = rest.first().copied();
    let rest_joined = rest.join(" ");

    let c = match cmd.as_str() {
        "help" | "?" => Command::Help(arg.map(|s| s.to_string())),
        "status" | "s" => Command::Status,
        "connect" | "c" => Command::Connect(arg.map(|s| s.to_string())),
        "disconnect" | "dc" => Command::Disconnect,
        "pair" => Command::Pair,
        "devices" => Command::Devices,
        "forget" => match arg {
            Some(a) => Command::Forget(a.to_string()),
            None => return Err("usage: forget <addr>".into()),
        },
        "dial" | "d" => match arg {
            Some("last") => Command::DialLast,
            Some(_) => Command::Dial(number::normalize(&rest_joined)),
            None => return Err("usage: dial <number|last>".into()),
        },
        "redial" => Command::DialLast,
        "answer" | "a" => Command::Answer,
        "reject" | "r" => Command::Reject,
        "hangup" | "h" | "end" => match arg {
            Some(a) => match a.parse::<u32>() {
                Ok(i) => Command::Hangup(Some(i)),
                Err(_) => return Err("usage: hangup [idx]".into()),
            },
            None => Command::Hangup(None),
        },
        "hold" => Command::Hold,
        "resume" => Command::Resume,
        "swap" | "sw" => Command::Swap,
        "accept-waiting" | "aw" => Command::AcceptWaiting,
        "reject-waiting" | "rw" => Command::RejectWaiting,
        "end-and-accept" | "ea" => Command::EndAndAccept,
        "merge" | "conference" | "m" => Command::Merge,
        "transfer-calls" => Command::TransferCalls,
        "private" => match arg.and_then(|a| a.parse::<u32>().ok()) {
            Some(i) => Command::Private(i),
            None => return Err("usage: private <idx>".into()),
        },
        "rh" => match arg {
            Some("hold") => Command::Rh(RhAction::Hold),
            Some("accept") => Command::Rh(RhAction::Accept),
            Some("reject") => Command::Rh(RhAction::Reject),
            Some("?") => Command::Rh(RhAction::Query),
            _ => return Err("usage: rh hold|accept|reject|?".into()),
        },
        "dtmf" => match arg {
            Some(_) if number::is_dtmf_only(&rest_joined) => {
                Command::Dtmf(number::dtmf_digits(&rest_joined).into_iter().collect())
            }
            _ => return Err("usage: dtmf <0-9*#A-D,>".into()),
        },
        "keypad" | "k" => Command::Keypad,
        "calls" | "clcc" => Command::Calls,
        "at" => {
            if rest_joined.is_empty() {
                return Err("usage: at <raw AT line>".into());
            }
            Command::At(rest_joined)
        }
        "stats" => Command::Stats,
        "log" => match (arg, rest.get(1).copied()) {
            (Some("at"), Some("on")) => Command::Log(LogArg::AtOn),
            (Some("at"), Some("off")) => Command::Log(LogArg::AtOff),
            (Some(level), _) => Command::Log(LogArg::Level(level.to_string())),
            _ => return Err("usage: log <level> | log at on|off".into()),
        },
        "quit" | "q" | "exit" => Command::Quit,
        other => {
            return Err(format!(
                "unknown command '{other}'. Type 'help' for the command list."
            ))
        }
    };
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Command {
        parse(s, Context::default()).unwrap()
    }

    #[test]
    fn aliases_map_to_canonical() {
        assert_eq!(p("a"), Command::Answer);
        assert_eq!(p("h"), Command::Hangup(None));
        assert_eq!(p("sw"), Command::Swap);
        assert_eq!(p("m"), Command::Merge);
        assert_eq!(p("q"), Command::Quit);
        assert_eq!(p("dc"), Command::Disconnect);
    }

    #[test]
    fn dial_normalizes_number() {
        assert_eq!(
            p("dial +1 (555) 123-4567"),
            Command::Dial("+15551234567".into())
        );
        assert_eq!(p("d last"), Command::DialLast);
        assert_eq!(p("redial"), Command::DialLast);
    }

    #[test]
    fn hangup_with_index() {
        assert_eq!(p("hangup 2"), Command::Hangup(Some(2)));
        assert!(parse("hangup x", Context::default()).is_err());
    }

    #[test]
    fn bare_dtmf_only_when_call_active() {
        assert!(parse("123#", Context::default()).is_err());
        let ctx = Context { call_active: true };
        assert_eq!(parse("123#", ctx).unwrap(), Command::Dtmf("123#".into()));
    }

    #[test]
    fn explicit_dtmf_command() {
        assert_eq!(p("dtmf 1a#"), Command::Dtmf("1A#".into()));
        assert!(parse("dtmf hello", Context::default()).is_err());
    }

    #[test]
    fn rh_and_no_audio_commands() {
        assert_eq!(p("rh hold"), Command::Rh(RhAction::Hold));
        assert!(parse("rh bogus", Context::default()).is_err());
        // call audio stays on the phone: no routing, gain or codec commands
        for s in ["take", "audio here", "mute", "vol 5", "codec"] {
            assert!(parse(s, Context::default()).is_err(), "{s}");
        }
    }

    #[test]
    fn log_control() {
        assert_eq!(p("log debug"), Command::Log(LogArg::Level("debug".into())));
        assert_eq!(p("log at on"), Command::Log(LogArg::AtOn));
        assert_eq!(p("log at off"), Command::Log(LogArg::AtOff));
    }

    #[test]
    fn at_passthrough_and_empty() {
        assert_eq!(p("at +CLCC"), Command::At("+CLCC".into()));
        assert_eq!(p(""), Command::Empty);
        assert_eq!(p("   "), Command::Empty);
    }

    #[test]
    fn unknown_has_help_hint() {
        let e = parse("floop", Context::default()).unwrap_err();
        assert!(e.contains("unknown command"));
        assert!(e.contains("help"));
    }
}
