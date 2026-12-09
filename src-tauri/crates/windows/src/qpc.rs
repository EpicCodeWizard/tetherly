//! QueryPerformanceCounter helpers. Raw ticks everywhere; convert only when reporting.

use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

static FREQ: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn qpc() -> u64 {
    let mut t = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
    }
    t as u64
}

/// [`qpc`] under the name the camera crates use.
pub use self::qpc as now;

#[inline]
pub fn freq() -> u64 {
    let f = FREQ.load(Ordering::Relaxed);
    if f != 0 {
        return f;
    }
    let mut x = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut x);
    }
    FREQ.store(x as u64, Ordering::Relaxed);
    x as u64
}

#[inline]
pub fn ticks_to_us(ticks: i64) -> f64 {
    ticks as f64 * 1e6 / freq() as f64
}

#[inline]
pub fn us_to_ticks(us: f64) -> i64 {
    (us * freq() as f64 / 1e6) as i64
}

pub fn per_ms() -> u64 {
    freq() / 1000
}

/// Spins until `qpc() >= deadline`. Bounded spin windows only.
#[inline]
pub fn spin_until(deadline: u64) {
    while qpc() < deadline {
        std::hint::spin_loop();
    }
}
