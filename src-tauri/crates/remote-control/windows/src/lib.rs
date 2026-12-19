//! remote-control, Windows side (was blehid): the PC as a Bluetooth LE HID keyboard and mouse
//! (HOGP). The `hid` core builds everywhere; the Windows-only modules are behind `cfg(windows)`.
//! The BLE peripheral itself lives in `bluetooth::hid`.

pub mod api;
pub mod cli;
pub mod config;
pub mod error;
pub mod hid;
pub mod keyhook;
pub mod signal;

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
