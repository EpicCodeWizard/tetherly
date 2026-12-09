//! QPC helpers (the one copy is `tetherly_windows::qpc`). Raw ticks everywhere; convert only
//! when reporting.

pub use tetherly_windows::qpc::{freq as qpc_freq, per_ms as qpc_per_ms, qpc, ticks_to_us, us_to_ticks};
