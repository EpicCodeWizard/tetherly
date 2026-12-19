//! In-process API for the Tetherly host: the mirror and csmuxd as functions on a host thread,
//! plus the one-shots. The self test, the preflight checks and the guided phone test are in
//! `tetherly_tests::mirror`.

use crate::log::{self, Chan};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use tetherly_windows::Ctx;

/// Every flag, typed; `Options::default()` is the exe with no arguments.
pub use crate::options::{
    GpuWait, Ingest, Keepalive, Options, PresentMode, PresentThread, Sync, UsbBackend, UsbPoll,
    UsbWait,
};

/// Live audio switch for a mirror started with audio ([`Options::audio`]): play or drop.
pub use crate::app::{play_audio, set_play_audio};

/// `run`'s exit code when a mirror is already running in this process.
pub const ALREADY_RUNNING_IN_PROCESS: i32 = 9;

static MIRROR_BUSY: AtomicBool = AtomicBool::new(false);

struct Busy(&'static AtomicBool);
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn guarded(chan: Chan, ctx: &Ctx, verbose: bool, f: impl FnOnce() -> i32) -> i32 {
    log::begin(chan, ctx, verbose);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    let code = match r {
        Ok(c) => c,
        Err(_) => {
            crate::error!("internal error: a worker panicked");
            4
        }
    };
    log::end(chan);
    code
}

/// Runs the mirror (or the selected one-shot) until stopped; returns the exe's exit code.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    if MIRROR_BUSY.swap(true, Ordering::SeqCst) {
        ctx.err("screen-mirror is already running in this process");
        return ALREADY_RUNNING_IN_PROCESS;
    }
    let _busy = Busy(&MIRROR_BUSY);
    let v = opts.verbose;
    guarded(Chan::Mirror, &ctx, v, move || crate::app::run(opts))
}

/// Screen audio over the cable ([`crate::audio_only`]): the phone streams audio only, played on
/// the output chosen in [`crate::audio_settings`]. Shares the mirror's guard: one capture session.
pub fn run_audio(ctx: Ctx) -> i32 {
    if MIRROR_BUSY.swap(true, Ordering::SeqCst) {
        ctx.err("screen mirror or screen audio is already running in this process");
        return ALREADY_RUNNING_IN_PROCESS;
    }
    let _busy = Busy(&MIRROR_BUSY);
    crate::audio_settings::load();
    let c = ctx.clone();
    guarded(Chan::Mirror, &ctx, false, move || crate::audio_only::run(&c))
}

/// Runs `f` with this crate's log lines captured; returns its exit code and the lines.
pub fn captured(f: impl FnOnce() -> i32) -> (i32, String) {
    let (code, lines) = log::capture(f);
    (code, lines.join("\n"))
}

/// `--usb-probe` report (read-only); Err if no Apple device is present.
pub fn usb_probe() -> Result<String, String> {
    let (code, text) = captured(crate::usb::probe::run_usb_probe);
    if code == 0 { Ok(text) } else { Err(text) }
}

/// `--usb-restore`: a phone stuck in QuickTime mode back to normal (`udid` empty: first device).
pub fn usb_restore(udid: &str) -> Result<String, String> {
    let o = Options {
        udid: udid.to_string(),
        ..Default::default()
    };
    let (code, text) = captured(|| crate::ingest::usb::run_usb_restore(&o));
    if code == 0 { Ok(text) } else { Err(text) }
}

/// The `--selftest` run (`tetherly_tests::mirror::selftest::run_selftest`): it lives in the tests
/// crate, which depends on this one, so the host registers it before `run`.
pub type SelftestFn = fn(&Options) -> i32;

static SELFTEST: OnceLock<SelftestFn> = OnceLock::new();

/// Registers the self test `--selftest` runs; the first registration wins.
pub fn set_selftest(f: SelftestFn) {
    let _ = SELFTEST.set(f);
}

pub(crate) fn run_selftest(o: &Options) -> i32 {
    match SELFTEST.get() {
        Some(f) => f(o),
        None => {
            crate::error!("--selftest: the self test is not linked into this build");
            1
        }
    }
}

/// Ok if the process holds no socket but the loopback lockdown connection (standalone exe only).
pub fn verify_no_network() -> Result<(), String> {
    crate::net_guard::check_no_sockets()
}

pub mod muxd {
    //! csmuxd in process; it shares its named mutexes with the mirror, as two processes would.

    use super::*;

    /// csmuxd's flags: `--serial`, `-v`, `--priority high|normal`.
    pub use ::usb::csmuxd::MuxdArgs as Options;

    static MUXD_BUSY: AtomicBool = AtomicBool::new(false);

    /// Serves usbmuxd on csmuxd's port until `ctx.stop`; 0 also when csmuxd already runs.
    pub fn run(opts: Options, ctx: Ctx) -> i32 {
        if MUXD_BUSY.swap(true, Ordering::SeqCst) {
            ctx.out("csmuxd is already running");
            return 0;
        }
        let _busy = Busy(&MUXD_BUSY);
        let v = opts.verbose;
        guarded(Chan::Muxd, &ctx, v, move || ::usb::csmuxd::run_muxd(opts))
    }
}
