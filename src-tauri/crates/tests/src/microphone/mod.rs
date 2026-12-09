//! The microphone's self test, bench and guided phone test, and the test helpers its integration
//! tests share.

// index loops and check!(!(a < b)) follow the C++ reference (microphone-windows native/cpp_ref)
#![allow(clippy::needless_range_loop, clippy::neg_cmp_op_on_partial_ord)]

pub mod bench;
pub mod common;
pub mod phone_test;
pub mod selftest;

pub use bench::run_bench;
pub use selftest::run_self_test;

use std::sync::Arc;

use microphone_windows::api::{self, EXIT_ALREADY_RUNNING, EXIT_BAD_OPTIONS, EXIT_FAILED, Options};
use microphone_windows::app::{self, Mode};
use microphone_windows::options::PhoneTestArgs;
use tetherly_windows::Ctx;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelfTestSummary {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// The self test (no phone needed), its lines through `ctx`; Err only when another receiver is
/// running.
pub fn self_test(opts: Options, ctx: Ctx) -> Result<SelfTestSummary, String> {
    let o = opts.to_internal()?;
    let rc = app::run_mode(&o, Mode::SelfTest(run_self_test), Some(ctx));
    if rc == EXIT_ALREADY_RUNNING {
        return Err("another receiver is running".into());
    }
    let (passed, failed, skipped) = *selftest::LAST.lock().unwrap_or_else(|e| e.into_inner());
    Ok(SelfTestSummary {
        passed,
        failed,
        skipped,
    })
}

/// The bench: jitter buffer, WASAPI output, DirectShow, iso scheduler; its lines through `ctx`.
pub fn bench(opts: Options, ctx: Ctx) -> Result<(), String> {
    api::one_shot(opts, ctx, Mode::Bench(run_bench))
}

/// `microphone phone-test <args>` (without the program name) on this process's console.
pub fn phone_test_main(args: &[String]) -> i32 {
    match parse_phone_test(args) {
        Ok(a) => phone_test_main_args(a),
        Err(e) => {
            eprintln!("{e}");
            EXIT_BAD_OPTIONS
        }
    }
}

/// The phone test's flags (without the program name).
pub fn parse_phone_test(args: &[String]) -> Result<PhoneTestArgs, String> {
    use clap::Parser;
    #[derive(Parser)]
    struct Pt {
        #[command(flatten)]
        a: PhoneTestArgs,
    }
    Pt::try_parse_from(std::iter::once("phone-test".to_string()).chain(args.iter().cloned()))
        .map(|p| p.a)
        .map_err(|e| e.to_string())
}

/// Asks a running phone test to stop after the current step.
pub fn stop_phone_test() {
    phone_test::STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The same with already parsed arguments.
pub fn phone_test_main_args(a: PhoneTestArgs) -> i32 {
    let a = Arc::new(a);
    microphone_windows::usbmux::set_port(a.usbmux_port);
    std::thread::spawn(move || {
        let com = unsafe {
            windows_mic::Win32::System::Com::CoInitializeEx(
                None,
                windows_mic::Win32::System::Com::COINIT_MULTITHREADED,
            )
            .is_ok()
        };
        let rc = phone_test::run(&a);
        if com {
            unsafe { windows_mic::Win32::System::Com::CoUninitialize() };
        }
        rc
    })
    .join()
    .unwrap_or(EXIT_FAILED)
}

/// The guided phone test for the window: every line goes to `ctx` (`out`), each progress record
/// to `ctx.event("phone-test", json)`, and its questions are answered by lines the host sends
/// (`y` or anything else; Enter for "press Enter"). A stop of `ctx` ends it after the current
/// step. Returns the exit code.
pub fn phone_test(a: PhoneTestArgs, ctx: Ctx) -> i32 {
    ctx.stop.on_stop(stop_phone_test);
    let _sink = phone_test::set_sink(Some(ctx));
    phone_test_main_args(a)
}
