//! The startup timeline: [`mark`] writes `startup: <what> at <ms> ms` to stderr, counted from the
//! moment Windows created the process, so a slow start names the step it waited on. A few lines
//! per run, startup only.

use std::sync::OnceLock;
use std::time::Instant;

/// The process's creation time against this process's monotonic clock, read once.
fn anchor() -> &'static (Instant, f64) {
    static A: OnceLock<(Instant, f64)> = OnceLock::new();
    A.get_or_init(|| (Instant::now(), age_ms()))
}

/// How long ago Windows created this process, in ms (0 if unknown).
fn age_ms() -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    let ticks = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_err() {
            return 0.;
        }
        let now = GetSystemTimePreciseAsFileTime();
        ticks(now).saturating_sub(ticks(c)) as f64 / 10_000.
    }
}

/// Milliseconds since the process was created.
pub fn now_ms() -> f64 {
    let (at, age) = anchor();
    age + at.elapsed().as_secs_f64() * 1000.
}

/// Logs one point of the startup timeline.
pub fn mark(what: &str) {
    eprintln!("startup: {what} at {:.0} ms", now_ms());
}

/// Logs a step that ran from `since` (a [`now_ms`] value) until now.
pub fn span(what: &str, since: f64) {
    let now = now_ms();
    eprintln!("startup: {what} at {now:.0} ms (took {:.0} ms)", now - since);
}
