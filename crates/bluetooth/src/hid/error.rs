//! Typed errors for the library core. The binary layers `anyhow` context on top.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum BleHidError {
    #[error("no Bluetooth adapter found or the radio is powered off")]
    NoAdapter,

    #[error(
        "the local Bluetooth adapter ({adapter}) does not support the LE peripheral role, \
         so it cannot advertise as a HID keyboard/mouse. Use an external BLE dongle whose \
         radio supports the peripheral role (e.g. a CSR8510 / recent Realtek or Intel USB \
         adapter that reports peripheral support)."
    )]
    PeripheralUnsupported { adapter: String },

    #[error("advertising could not be started: {0} (another app or the OS may hold the radio)")]
    AdvertisingFailed(String),

    #[error("pairing/bonding failed: {0}")]
    PairingFailed(String),

    #[error("no such target: {0}")]
    UnknownTarget(String),

    #[error("the selected target is not connected")]
    TargetNotConnected,

    #[error("GATT server error: {0}")]
    Gatt(String),

    #[error("input capture error: {0}")]
    Capture(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[cfg(windows)]
    #[error("Windows API error: {0}")]
    Windows(#[from] windows_core::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, BleHidError>;
