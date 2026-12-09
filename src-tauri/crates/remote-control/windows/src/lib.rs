//! remote-control, Windows side (was blehid): the PC as a Bluetooth LE HID keyboard and mouse
//! (HOGP). The `hid` core builds everywhere; the Windows-only modules are behind `cfg(windows)`.
//! The BLE peripheral itself lives in `bluetooth::hid`. Over the cable the phone is driven through
//! Apple's developer HID service instead (`wired`); `transport` picks between the two.

pub mod api;
pub mod cli;
pub mod config;
pub mod error;
pub mod hid;
pub mod keyhook;
pub mod signal;
pub mod wired;

pub use logging::stats;

#[cfg(windows)]
pub use bluetooth::hid::ble;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod coordinator;
#[cfg(windows)]
pub use bluetooth::hid::doctor;
#[cfg(windows)]
pub mod tuning;
#[cfg(windows)]
mod transport;
