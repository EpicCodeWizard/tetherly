//! What files-windows' `api` offered for the tester, preflight and speed test.

use clap::Parser;
use files_windows::cli::{Cli, Cmd};

use super::phonetest::{self, AnswerFn, LineSink};

/// Preflight checks as JSON lines; Err (same lines) if any failed. `install_only` skips the phone.
pub fn preflight(install_only: bool) -> Result<String, String> {
    let o = phonetest::Options { install_only, ..Default::default() };
    let checks = phonetest::preflight(&o);
    let text = checks.iter().map(phonetest::check_json).collect::<Vec<_>>().join("\n");
    if checks.iter().all(|c| c.ok) { Ok(text) } else { Err(text) }
}

/// The interactive guided tester on the process console. `args` follow `phone-test`.
pub fn phone_test_main(args: &[String]) -> i32 {
    phone_test_with(args, None, None)
}

/// The guided tester with its lines sent to `lines` and its questions to `answers`.
pub fn phone_test(args: &[String], lines: LineSink, answers: AnswerFn) -> i32 {
    phone_test_with(args, Some(lines), Some(answers))
}

fn phone_test_with(args: &[String], lines: Option<LineSink>, answers: Option<AnswerFn>) -> i32 {
    let say = |s: &str| match &lines {
        Some(l) => (l.0)(s),
        None => eprintln!("{s}"),
    };
    let argv = ["files-windows".to_string(), "phone-test".to_string()].into_iter().chain(args.iter().cloned());
    match Cli::try_parse_from(argv) {
        Ok(Cli { cmd: Cmd::PhoneTest { step, from, non_interactive, json, preflight_only, install_only, yes, udid, letter, name, scratch, loopback_port, report_dir } }) => {
            let Some(l) = letter.chars().next().filter(char::is_ascii_alphabetic) else {
                say("--letter needs a drive letter");
                return 2;
            };
            phonetest::run(&phonetest::Options {
                step,
                from,
                non_interactive,
                json,
                preflight_only,
                install_only,
                yes,
                udid,
                letter: l.to_ascii_uppercase(),
                name,
                scratch,
                loopback_port,
                report_dir,
                exe_dir: None,
                lines: lines.clone(),
                answers,
            })
        }
        Ok(_) => 2,
        Err(e) => {
            say(&e.to_string());
            2
        }
    }
}

/// The wireless speed test server (was `files-windows netbench`).
pub mod netbench {
    use std::sync::{Arc, Mutex};

    use tetherly_windows::Ctx;

    #[derive(Clone, Debug, Default)]
    pub struct Options {
        /// Turn on the Windows Mobile hotspot for the run (`--mobile-hotspot`).
        pub mobile_hotspot: bool,
        /// Bind 127.0.0.1 on free ports, no Bonjour or beacon (tests only).
        pub loopback: bool,
    }

    /// Serves until `ctx.stop`; 1 if the ports could not be opened.
    pub fn run(opts: Options, ctx: Ctx) -> i32 {
        crate::files::netbench::serve(opts.mobile_hotspot, opts.loopback, &ctx)
    }

    /// Loopback-only server plus every basic test against it; returns the transcript.
    pub fn selftest() -> Result<String, String> {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let l2 = lines.clone();
        let rc = crate::files::netbench::selftest(Arc::new(move |l: &str| l2.lock().unwrap().push(l.to_string())));
        let text = lines.lock().unwrap().join("\n");
        if rc == 0 { Ok(text) } else { Err(text) }
    }
}
