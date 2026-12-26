//! The console REPL over the built-in stack backend. Call control only; call audio stays on
//! the phone.

use std::io::{BufRead, Write};

use crate::command::{self, Context};
use crate::prompt::{self, Phase};

pub fn help_text(topic: Option<&str>) -> Vec<String> {
    if let Some(t) = topic {
        return vec![format!("help: '{t}'; see the command table in the README")];
    }
    vec![
        "commands:".into(),
        "  status | connect [addr] | disconnect | pair | devices | forget <addr>".into(),
        "  dial <number> | dial last | answer | reject | hangup [idx]".into(),
        "  hold | resume | swap | aw | rw | ea | merge | transfer-calls | private <idx>".into(),
        "  rh hold|accept|reject|? | dtmf <digits> | keypad".into(),
        "  calls | at <raw> | stats | log <level>|at on|off | quit".into(),
    ]
}

pub fn run_builtin_repl<R, W, B>(reader: R, writer: W, backend: B) -> std::io::Result<()>
where
    R: BufRead,
    W: Write,
    B: crate::builtin::BuiltinBackend,
{
    run_builtin_repl_opts(reader, writer, backend, false)
}

/// `headless`: no prompt, and one `ready` line the first time the SLC is up.
pub fn run_builtin_repl_opts<R, W, B>(
    reader: R,
    mut writer: W,
    mut backend: B,
    headless: bool,
) -> std::io::Result<()>
where
    R: BufRead,
    W: Write,
    B: crate::builtin::BuiltinBackend,
{
    let mut ready = false;
    let mut after_step = |writer: &mut W, backend: &B| -> std::io::Result<()> {
        if headless {
            if !ready && backend.prompt().phase != Phase::Disconnected {
                ready = true;
                writeln!(writer, "ready")?;
            }
        } else {
            write!(writer, "{}", prompt::render(&backend.prompt()))?;
        }
        writer.flush()
    };
    writeln!(
        writer,
        "hfpcli: built-in Bluetooth. Connecting…\n\
         Type 'help' for commands, 'quit' to exit."
    )?;
    for out in backend.connect(None) {
        writeln!(writer, "{out}")?;
    }
    after_step(&mut writer, &backend)?;

    for line in reader.lines() {
        let line = line?;
        let ctx = Context {
            call_active: backend.call_active(),
        };
        match command::parse(&line, ctx) {
            Ok(cmd) => {
                for out in backend.handle(cmd) {
                    writeln!(writer, "{out}")?;
                }
            }
            Err(e) => writeln!(writer, "{e}")?,
        }
        if backend.should_quit() {
            break;
        }
        after_step(&mut writer, &backend)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_repl_prints_ready_once_and_no_prompt() {
        use crate::builtin::NullBuiltinBackend;
        let input = "status
quit
";
        let mut out = Vec::new();
        run_builtin_repl_opts(input.as_bytes(), &mut out, NullBuiltinBackend::new(), true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().filter(|l| *l == "ready").count(), 1);
        assert!(!text.contains("hfp["));
    }

    #[test]
    fn builtin_repl_routes_via_capability_map() {
        use crate::builtin::NullBuiltinBackend;
        // the null backend narrates each route so the test can assert it
        let input = "answer\n1\nmerge\npair\nquit\n";
        let mut out = Vec::new();
        run_builtin_repl(input.as_bytes(), &mut out, NullBuiltinBackend::new()).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("[PhoneLine] PhoneCall.AcceptIncoming"));
        assert!(text.contains("[PhoneLine] PhoneCall.SendDtmfKey")); // bare "1" after answer
        assert!(text.contains("[RFCOMM-AT] AT+CHLD=3"));
        assert!(text.contains("not available on the built-in stack"));
    }
}
