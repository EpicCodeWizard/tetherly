//! QueryPerformanceCounter helpers (the one copy is `tetherly_windows::qpc`). Raw ticks
//! everywhere; convert only when reporting.

pub use tetherly_windows::qpc::{freq, now, spin_until, ticks_to_us, us_to_ticks};
