use std::sync::mpsc::Receiver;
use std::time::Duration;

use phone_windows::api::{self, Command, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec, typed_commands};

pub struct PhoneCalls;

fn text(c: &CommandCall) -> Result<String, String> {
    c.input
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "needs a value".to_string())
}

fn parse(c: &CommandCall) -> Result<Command, String> {
    Ok(match c.id.as_str() {
        "connect" => Command::Connect(None),
        "disconnect" => Command::Disconnect,
        "answer" => Command::Answer,
        "reject" => Command::Reject,
        "hangup" => Command::Hangup(None),
        "hold" => Command::Hold,
        "resume" => Command::Resume,
        "swap" => Command::Swap,
        "merge" => Command::Merge,
        "accept-waiting" => Command::AcceptWaiting,
        "reject-waiting" => Command::RejectWaiting,
        "end-accept" => Command::EndAndAccept,
        "transfer" => Command::TransferCalls,
        "redial" => Command::DialLast,
        "dial" => Command::Dial(text(c)?),
        "dtmf" => Command::Dtmf(text(c)?),
        other => return Err(format!("unknown command {other}")),
    })
}

impl Feature for PhoneCalls {
    fn spec(&self) -> Spec {
        Spec::new("phone-calls", "Phone", Kind::Toggle)
            .realtime()
            // RFCOMM AT over the in-box stack: no PhoneLine API, so any Windows 10
            .variant(
                "phone",
                "Call control only",
                "Call audio stays on the phone. Run Set up once first: it frees the phone's Hands-Free channel.",
            )
            .stop_timeout(Duration::from_secs(3))
            .exit_note(api::EXIT_ALREADY_RUNNING, "Already running elsewhere.")
            .command("connect", "Connect", None)
            .command("disconnect", "Disconnect", None)
            .command("answer", "Answer", None)
            .command("reject", "Reject", None)
            .command("hangup", "Hang up", None)
            .command("hold", "Hold", None)
            .command("resume", "Resume", None)
            .command("swap", "Swap", None)
            .command("merge", "Merge", None)
            .command("accept-waiting", "Accept waiting", None)
            .command("reject-waiting", "Reject waiting", None)
            .command("end-accept", "End and accept", None)
            .command("transfer", "Transfer", None)
            .command("redial", "Redial", None)
            .command("dial", "Dial", Some("Number"))
            .command("dtmf", "Tones", Some("Digits"))
            .call("pair", "How to pair", None)
            .setup_actions()
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        let o = Options {
            hangup_on_stop: false,
            ..Options::default()
        };
        api::set_caller_name(contacts_windows::lookup_number);
        let rx = typed_commands("phone-calls", commands, ctx.clone(), parse);
        api::run_with(o, ctx, rx)
    }

    fn action(&self, id: &str, _input: Option<&str>) -> Result<String, String> {
        match id {
            "pair" => Ok(api::pair_guide()),
            _ => Err(format!("unknown action: {id}")),
        }
    }

    /// `--tool phone-calls setup|uninstall [opts]` (elevated by the window's Set up / Uninstall);
    /// the step lines go to the host's `--tool-log` (or `--log <file>`).
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            "setup" => Some(tetherly_windows::setup::run_tool("phone-calls", verb, rest, Some(sink), phone_windows::setup::install)),
            "uninstall" => Some(tetherly_windows::setup::run_tool("phone-calls", verb, rest, Some(sink), phone_windows::setup::uninstall)),
            "free-channel" | "restore-channel" => {
                let f = if verb == "free-channel" { phone_windows::setup::install } else { phone_windows::setup::uninstall };
                Some(tetherly_windows::setup::run_tool("phone-calls", verb, rest, Some(sink), f))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, input: Option<&str>) -> CommandCall {
        CommandCall {
            id: id.into(),
            input: input.map(str::to_string),
        }
    }

    #[test]
    fn every_row_command_parses() {
        for c in PhoneCalls.spec().commands {
            let input = c.input.map(|_| "123");
            assert!(parse(&call(c.id, input)).is_ok(), "{}", c.id);
        }
        assert_eq!(
            parse(&call("dial", Some("555"))).unwrap(),
            Command::Dial("555".into())
        );
        assert_eq!(parse(&call("redial", None)).unwrap(), Command::DialLast);
        assert!(parse(&call("dial", None)).is_err());
        assert!(parse(&call("line", Some("vol 10"))).is_err());
        // call audio stays on the phone: no routing or mute commands
        for id in ["audio-here", "audio-phone", "mute", "unmute"] {
            assert!(parse(&call(id, None)).is_err(), "{id}");
        }
    }
}
