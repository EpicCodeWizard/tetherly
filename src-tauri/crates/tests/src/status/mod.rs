//! Phone status (was device-status): the guided phone test, its preflight and the loopback fake
//! phone the integration tests run against.

pub mod fake;
pub mod phone_test;

use clap::Parser;
use tetherly_ios::api::{EXIT_BAD_OPTIONS, EXIT_FAILURE, runtime};
use tetherly_ios::resolve_config;

pub use phone_test::Sink;

/// `phone-test --preflight-only --json` (or `--install-only`); `Err` holds the array if a check failed.
pub fn preflight(install_only: bool) -> Result<String, String> {
    let cfg = resolve_config(None)?;
    let a = phone_test::Args {
        preflight_only: true,
        install_only,
        json: true,
        ..Default::default()
    };
    let o = phone_test::Options::new(cfg, false, &a);
    let rt = runtime()?;
    let checks = rt.block_on(phone_test::preflight_checks(&o));
    drop(rt);
    let failed = checks.iter().any(|c| c.result == phone_test::Outcome::Fail);
    let list: Vec<serde_json::Value> = checks
        .iter()
        .map(|c| {
            let mut v = serde_json::to_value(c).unwrap_or_default();
            v["event"] = serde_json::json!("preflight");
            v
        })
        .collect();
    let json = serde_json::to_string(&list).unwrap_or_default();
    if failed { Err(json) } else { Ok(json) }
}

/// Interactive `phone-test` on the process console; returns 0, 1 (a failure) or 2 (bad arguments).
pub fn phone_test_main(args: &[String]) -> i32 {
    let cli = match phone_test::Cli::try_parse_from(
        std::iter::once("device-status phone-test".to_owned()).chain(args.iter().cloned()),
    ) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { EXIT_BAD_OPTIONS } else { 0 };
        }
    };
    phone_test_with(cli.usbmux.as_deref(), &cli.args, phone_test::stdout_sink(), None)
}

/// The phone test with its flags (`--usbmux`, `--step`, ...) for a caller that shows
/// the lines itself (the window): every line goes to `out`, y/n answers come from `input`
/// (stdin when `None`). Bad flags: the parser's message goes to `out` and 2 is returned.
pub fn phone_test_lines(
    args: &[String],
    out: Sink,
    input: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> i32 {
    let cli = match phone_test::Cli::try_parse_from(
        std::iter::once("device-status phone-test".to_owned()).chain(args.iter().cloned()),
    ) {
        Ok(c) => c,
        Err(e) => {
            for l in e.to_string().trim_end().lines() {
                out(l);
            }
            return if e.use_stderr() { EXIT_BAD_OPTIONS } else { 0 };
        }
    };
    phone_test_with(cli.usbmux.as_deref(), &cli.args, out, input)
}

fn phone_test_with(
    usbmux: Option<&str>,
    a: &phone_test::Args,
    out: Sink,
    input: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> i32 {
    let cfg = match resolve_config(usbmux) {
        Ok(c) => c,
        Err(e) => {
            out(&format!("error: {e}"));
            return EXIT_BAD_OPTIONS;
        }
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => {
            out(&format!("error: {e}"));
            return EXIT_FAILURE;
        }
    };
    let o = phone_test::Options::new(cfg, usbmux.is_some(), a);
    i32::from(rt.block_on(phone_test::run_with(o, out, input)))
}
