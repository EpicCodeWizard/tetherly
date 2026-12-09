//! ClipBridge: the guided phone test and its preflight (was `clipboard::app::phone_test` and the
//! `api::preflight` / `api::phone_test_main` entries).

pub mod fake;
pub mod phone_test;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use clipboard_windows::api::{DEFAULT_INSTANCE, block};

pub use phone_test::LineSink;

/// The phone-test preflight as JSON lines; Err when a reported check failed.
pub fn preflight(install_only: bool) -> Result<String, String> {
    let checks = block(|| async { phone_test::preflight(None, None, DEFAULT_INSTANCE).await })?;
    let mut ok = true;
    let mut lines = Vec::new();
    for c in checks.iter().filter(|c| c.install || !install_only) {
        ok &= c.ok;
        lines.push(serde_json::json!({"check": c.id, "install": c.install, "ok": c.ok, "detail": c.detail}).to_string());
    }
    let s = lines.join("\n");
    if ok {
        Ok(s)
    } else {
        Err(s)
    }
}

#[derive(Parser)]
#[command(no_binary_name = true)]
struct PhoneTestArgs {
    #[arg(long, conflicts_with = "from")]
    step: Option<u32>,
    #[arg(long)]
    from: Option<u32>,
    #[arg(long)]
    non_interactive: bool,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    preflight_only: bool,
    #[arg(long, value_name = "ADDR")]
    usbmux: Option<SocketAddr>,
    #[arg(long, value_name = "DIR")]
    report_dir: Option<PathBuf>,
    #[arg(long, value_name = "DIR")]
    imaging_dir: Option<PathBuf>,
}

/// The phone test with its lines sent to `sink` (stdout when None); its exit code (2 on bad arguments).
pub fn phone_test(args: &[String], sink: Option<LineSink>) -> i32 {
    let a = match PhoneTestArgs::try_parse_from(args) {
        Ok(a) => a,
        Err(e) => {
            match &sink {
                Some(s) => e.to_string().lines().for_each(|l| s(l)),
                None => {
                    let _ = e.print();
                }
            }
            return 2;
        }
    };
    let instance_name = std::env::var("CLIPBRIDGE_INSTANCE_NAME").unwrap_or_else(|_| DEFAULT_INSTANCE.into());
    let o = phone_test::PhoneTestOptions {
        step: a.step,
        from: a.from,
        non_interactive: a.non_interactive,
        json: a.json,
        preflight_only: a.preflight_only,
        usbmux: a.usbmux,
        report_dir: a.report_dir,
        imaging_dir: a.imaging_dir,
        instance_name,
        sink,
    };
    block(move || phone_test::run(o)).unwrap_or(1)
}

/// The phone test with each line passed to `line` (for the window).
pub fn phone_test_lines(args: &[String], line: impl Fn(&str) + Send + Sync + 'static) -> i32 {
    phone_test(args, Some(Arc::new(line)))
}

/// `clipboard phone-test <args>` on the process console, as the old exe ran it.
pub fn phone_test_main(args: &[String]) -> i32 {
    phone_test(args, None)
}
