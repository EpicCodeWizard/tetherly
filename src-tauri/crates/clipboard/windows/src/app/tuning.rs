//! Power throttling (EcoQoS, timer coalescing) off for the life of `run`, shared with the other
//! features through `tetherly_windows::process`. The power plan is never switched.

use tetherly_windows::process;

pub fn no_power_throttling() -> process::Shared {
    process::throttling_guard().0
}
