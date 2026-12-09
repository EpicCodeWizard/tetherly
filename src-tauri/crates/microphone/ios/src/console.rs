//! The microphone's console (`logging::console::MICROPHONE`), worker panic handling and the
//! hot-path event log.

use std::sync::atomic::{AtomicBool, Ordering};

use logging::console::{MICROPHONE, Sink};
use logging::hot::HotEvents;

pub use logging::hr::{of as hr_of, text as hr_string};

pub static VERBOSE: &AtomicBool = &MICROPHONE.verbose;
/// Set by a stop of the run's `Ctx`, a worker panic, or the feature itself.
pub static QUIT: &AtomicBool = &MICROPHONE.quit;

pub fn quit() -> bool {
    MICROPHONE.quit.load(Ordering::SeqCst)
}

/// Lines go to `ctx` (stdout/stderr for `None`) until the guard drops.
pub fn set_sink(ctx: Option<tetherly_windows::Ctx>) -> logging::console::Scope {
    MICROPHONE.route(ctx.map_or(Sink::Stdio, Sink::Host))
}

pub fn ready(detail: &str) {
    MICROPHONE.ready(detail);
}

/// Dropped without a host.
pub fn event(kind: &str, json: &str) {
    MICROPHONE.event(kind, json);
}

/// Set when a worker thread unwinds; fatal for the receiver loop.
pub static PANICKED: AtomicBool = AtomicBool::new(false);

pub struct WorkerGuard;

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            PANICKED.store(true, Ordering::SeqCst);
            QUIT.store(true, Ordering::SeqCst);
        }
    }
}

pub fn write_line(err: bool, prefix: &str, msg: &str) {
    MICROPHONE.write_line(err, prefix, msg);
}

#[macro_export]
macro_rules! log_info {
    ($($a:tt)*) => { $crate::console::write_line(false, "", &format!($($a)*)) };
}
#[macro_export]
macro_rules! log_warn {
    ($($a:tt)*) => { $crate::console::write_line(false, "\x1b[33mwarning:\x1b[0m ", &format!($($a)*)) };
}
#[macro_export]
macro_rules! log_error {
    ($($a:tt)*) => { $crate::console::write_line(true, "\x1b[31merror:\x1b[0m ", &format!($($a)*)) };
}
#[macro_export]
macro_rules! log_verbose {
    ($($a:tt)*) => {
        if $crate::console::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            $crate::console::write_line(false, "  ", &format!($($a)*))
        }
    };
}

// hot-path events: no formatting, allocation or syscalls on the producing side

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Ev {
    ProtocolError = 1,
    SeqGap,
    Discontinuity,
    FormatChange,
    RecvError,
    TelemetryRingFull,
    HwUnderrun,
    HwCatchUp,
    HwDeviceError,
}

pub const EV_RECV: usize = 0;
pub const EV_HW: usize = 1;
pub const EV_SIDEBAND: usize = 2;
pub const EV_SOURCE_COUNT: usize = 3;

pub static EVENTS: HotEvents<Ev, EV_SOURCE_COUNT> = HotEvents::new();

#[inline]
pub fn hot_event(src: usize, code: Ev, a: u32, b: u64) {
    EVENTS.push(src, code, a, b);
}

pub fn ev_name(e: Ev) -> &'static str {
    match e {
        Ev::ProtocolError => "audio stream protocol error",
        Ev::SeqGap => "packet seq gap (the phone dropped packets)",
        Ev::Discontinuity => "discontinuity flagged by the phone",
        Ev::FormatChange => "format change",
        Ev::RecvError => "recv error",
        Ev::TelemetryRingFull => "telemetry ring full",
        Ev::HwUnderrun => "hw output underrun",
        Ev::HwCatchUp => "hw output dropped old audio to catch up",
        Ev::HwDeviceError => "hw output device error",
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}
