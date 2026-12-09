//! All Bluetooth code. Shared jobs: [`com`] (COM/WinRT apartments and helpers), [`addr`] (the
//! device address), [`adapter`] (adapter and radio, read only), [`devices`] (enumeration, opening
//! and unpairing devices), [`link`] (BLE connection parameters), [`coord`] and [`datalink`] (the
//! Tetherly GATT service: coordination and data characteristic pairs), [`native`] (the iPhone's own
//! battery, device information and time services). Protocols: [`ancs`] (ANCS and AMS
//! GATT clients for notifications and media), [`hid`] (BLE HID GATT server for remote control),
//! [`a2dp`] (the Bluetooth speaker sink), [`hfp`] (RFCOMM sockets for call control).
//!
//! Never switches Bluetooth on or off.

pub mod addr;
pub mod adapter;
#[cfg(windows)]
pub mod com;
#[cfg(windows)]
pub mod coord;
#[cfg(windows)]
pub mod datalink;
#[cfg(windows)]
pub mod devices;
pub mod link;
/// The iPhone's own GATT services (battery, device information, current time) for device status.
pub mod native;

pub mod a2dp;
pub mod ancs;
pub mod hfp;
pub mod hid;
