//! HID over GATT for remote control (was `remote`, blehid `ble`, `doctor`, `error` and the HID GATT
//! service's report map and assigned numbers): the BLE HID peripheral (HOGP) on WinRT.
//! Capture, hooks, coalescing, the coordinator and report encoding stay in
//! `remote-control-windows`.

pub mod diag;
pub mod error;
pub mod report_map;
pub mod usage;

#[cfg(windows)]
pub mod ble;
#[cfg(windows)]
pub mod doctor;

use serde::Serialize;

/// One input report to notify; `report_id` picks the characteristic (was in blehid `hid::encoder`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedReport {
    pub report_id: u8,
    pub payload: Vec<u8>,
}

impl EncodedReport {
    pub fn new(report_id: u8, payload: Vec<u8>) -> Self {
        Self { report_id, payload }
    }
}

/// What the GATT server and BLE thread read from remote control's `Config`
/// (`remote_control_windows::config::Config::gatt`).
#[derive(Debug, Clone)]
pub struct GattConfig {
    pub consumer: bool,
    /// The mouse report (and boot mouse) exist. Off: a keyboard-only accessory
    /// ([`report_map::build_for`]).
    pub mouse: bool,
    /// The mouse report carries the Resolution Multiplier feature (`hires_scroll != Off`).
    pub hires_scroll: bool,
    /// Feature report value at connect: bits 0-1 wheel, bits 2-3 pan multiplier.
    pub initial_resolution: u8,
    pub vid: u16,
    pub pid: u16,
    pub version: u16,
    pub battery_level: u8,
    pub fast_link: bool,
    pub tuning: bool,
}

/// A central bonded to (or connected to) this PC.
#[derive(Clone, Debug, Serialize)]
pub struct TargetInfo {
    pub name: String,
    pub address: String,
    pub bonded: bool,
    pub connected: bool,
    /// Windows device id, also accepted by `unpair`.
    pub id: String,
}

#[cfg(windows)]
impl From<&ble::Target> for TargetInfo {
    fn from(t: &ble::Target) -> Self {
        TargetInfo {
            name: t.name.clone(),
            address: t.address_string(),
            bonded: t.bonded,
            connected: t.connected,
            id: t.id.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AdapterReport {
    pub name: String,
    pub address: String,
    pub peripheral_supported: bool,
    pub central_supported: bool,
    pub low_energy_supported: bool,
    pub powered_on: bool,
}

/// What `doctor` found.
#[derive(Clone, Debug, Serialize)]
pub struct DoctorReport {
    /// The adapter, or why it could not be read.
    pub adapter: Result<AdapterReport, String>,
    pub radios: Vec<String>,
    /// `Ok` when the GATT server stood up and advertised briefly.
    pub advertising_test: Result<(), String>,
    pub report_map_bytes: usize,
    pub targets: Vec<TargetInfo>,
}
