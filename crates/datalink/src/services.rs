//! Service facts the bandwidth gate needs.

/// Refused while the active transport is low class (Bluetooth).
pub const HIGH_BANDWIDTH: &[&str] = &["camera", "screen"];

pub fn high_bandwidth(service: &str) -> bool {
    HIGH_BANDWIDTH.contains(&service)
}
