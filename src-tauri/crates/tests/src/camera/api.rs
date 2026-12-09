//! Entry points the host and the window call: self test, bench, guided phone test, preflight.
//! Logs go through a `Ctx` (self test, bench) or a line sink (phone test).

use super::{bench, phone_test, selftest};
use camera_windows::api::{captured, guarded};
use camera_windows::log::Sink;
use camera_windows::options::{Options, PhoneTestArgs};
use std::sync::atomic::Ordering;
use tetherly_windows::Ctx;

/// `--self-test`; a shared host passes `allow_process_env` false (skips the in-process MF test).
pub fn self_test_with(opts: Options, ctx: Ctx, allow_process_env: bool) -> i32 {
    let v = opts.verbose;
    guarded(Sink::Host(ctx), v, || {
        selftest::run(&opts, allow_process_env)
    })
}

/// `--self-test` without the test that needs a process environment variable.
pub fn self_test(opts: Options) -> Result<String, String> {
    let v = opts.verbose;
    captured(v, true, || selftest::run(&opts, false))
}

/// `--bench` / `--bench-micro` with logs through `ctx`.
pub fn bench_with(opts: Options, ctx: Ctx) -> i32 {
    let v = opts.verbose;
    guarded(Sink::Host(ctx), v, || bench::run(&opts))
}

/// `--bench` (`opts.bench_micro_only` for `--bench-micro`). Ok(tables).
pub fn bench(opts: Options) -> Result<String, String> {
    let v = opts.verbose;
    captured(v, true, || bench::run(&opts))
}

/// The preflight checks as JSON lines; `install_only` keeps the install items. Err when one failed.
pub fn preflight(install_only: bool) -> Result<String, String> {
    let (failed, text) = phone_test::preflight_json(install_only);
    if failed { Err(text) } else { Ok(text) }
}

/// `phone-test <args>`; the receiver runs in this process. Every printed line goes to `sink`
/// (the console without one).
pub fn phone_test_main(args: &[String], sink: Option<&dyn Fn(&str)>) -> i32 {
    let go = || {
        use clap::Parser;
        #[derive(Parser)]
        #[command(name = "camera phone-test")]
        struct A {
            #[command(flatten)]
            a: PhoneTestArgs,
        }
        match A::try_parse_from(
            std::iter::once("camera phone-test".to_string()).chain(args.iter().cloned()),
        ) {
            Ok(a) => {
                phone_test::ABORT.store(false, Ordering::SeqCst);
                phone_test::run(&a.a)
            }
            Err(e) => {
                println!("{e}");
                if e.use_stderr() { 2 } else { 0 }
            }
        }
    };
    match sink {
        Some(s) => super::out::with_sink(s, go),
        None => go(),
    }
}
