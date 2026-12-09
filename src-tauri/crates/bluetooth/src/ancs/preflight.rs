//! Launch checks: Windows APIs, adapter, radio, BLE roles, toast registration.
//! Read-only (never toggles Bluetooth); any failure means exit code 3.

use crate::adapter;
use windows::core::HSTRING;
use windows::Devices::Radios::{Radio, RadioState};

pub struct Check {
    pub name: String,
    pub passed: bool,
    pub hint: Option<String>,
    pub detail: Option<String>,
}

impl Check {
    pub fn pass(name: &str, detail: Option<String>) -> Self {
        Check {
            name: name.to_string(),
            passed: true,
            hint: None,
            detail,
        }
    }
    pub fn fail(name: &str, hint: &str) -> Self {
        Check {
            name: name.to_string(),
            passed: false,
            hint: Some(hint.to_string()),
            detail: None,
        }
    }
}

/// WinRT members the bridge calls, probed rather than read off the build number.
/// GATT server and sessions are 1703; `BluetoothLEDevice.BluetoothDeviceId` is 1709, and on
/// 1703 the session comes from `GattDeviceService.Session` instead (`devices::maintained_session`).
pub fn missing_apis() -> Option<&'static str> {
    use windows::Foundation::Metadata::ApiInformation;
    let ty = |t: &str| ApiInformation::IsTypePresent(&HSTRING::from(t)).unwrap_or(false);
    let prop = |t: &str, p: &str| {
        ApiInformation::IsPropertyPresent(&HSTRING::from(t), &HSTRING::from(p)).unwrap_or(false)
    };
    const GATT: &str = "Windows.Devices.Bluetooth.GenericAttributeProfile.";
    if !ty(&format!("{GATT}GattServiceProvider")) {
        return Some("a Bluetooth LE GATT server (GattServiceProvider)");
    }
    if !ty(&format!("{GATT}GattSession")) {
        return Some("Bluetooth LE GATT sessions (GattSession)");
    }
    if !prop("Windows.Devices.Bluetooth.BluetoothLEDevice", "BluetoothDeviceId")
        && !prop(&format!("{GATT}GattDeviceService"), "Session")
    {
        return Some("a way to open a GATT session (BluetoothDeviceId or GattDeviceService.Session)");
    }
    None
}

fn check_windows_apis() -> Check {
    match missing_apis() {
        None => Check::pass("Windows Bluetooth APIs", Some("present".into())),
        Some(what) => Check::fail(
            "Windows Bluetooth APIs",
            &format!("this Windows lacks {what}; the bridge needs Windows 10 version 1703 or later"),
        ),
    }
}

struct AdapterProbe {
    checks: Vec<Check>,
}

fn probe_adapter() -> AdapterProbe {
    let mut checks = Vec::new();

    let adapter = match adapter::default_adapter() {
        Ok(Some(a)) => a,
        _ => {
            checks.push(Check::fail(
                "Bluetooth adapter",
                "no default Bluetooth adapter found; plug in or enable a Bluetooth 4.0+ adapter",
            ));
            checks.push(Check::fail("Peripheral role", "unavailable: no adapter"));
            checks.push(Check::fail("Central role", "unavailable: no adapter"));
            return AdapterProbe { checks };
        }
    };

    let addr = adapter
        .BluetoothAddress()
        .map(crate::addr::format_bt_address)
        .unwrap_or_else(|_| "unknown".to_string());
    checks.push(Check::pass(
        "Bluetooth adapter",
        Some(format!("address {addr}")),
    ));

    // read only: turning Bluetooth on is the user's call
    if let Ok(radio) = adapter.GetRadioAsync().and_then(|op| op.join()) {
        checks.push(check_radio(&radio));
    }

    match adapter.IsPeripheralRoleSupported() {
        Ok(true) => checks.push(Check::pass("Peripheral role", Some("supported".into()))),
        Ok(false) => checks.push(Check::fail(
            "Peripheral role",
            "this adapter's driver does not support the BLE peripheral role, which ancs-bridge requires; see the tested-adapter list in the README",
        )),
        Err(e) => checks.push(Check::fail(
            "Peripheral role",
            &format!("could not query peripheral role support: {e}"),
        )),
    }

    match adapter.IsCentralRoleSupported() {
        Ok(true) => checks.push(Check::pass("Central role", Some("supported".into()))),
        Ok(false) => checks.push(Check::fail(
            "Central role",
            "this adapter does not support the BLE central role, needed to read ANCS as a GATT client",
        )),
        Err(e) => checks.push(Check::fail(
            "Central role",
            &format!("could not query central role support: {e}"),
        )),
    }

    AdapterProbe { checks }
}

pub const BLUETOOTH_OFF_HINT: &str = "Bluetooth is turned off. Turn it on yourself (Quick Settings, or Settings > Bluetooth & devices), then run ancs-bridge again";

fn check_radio(radio: &Radio) -> Check {
    match radio.State() {
        Ok(RadioState::On) => Check::pass("Bluetooth radio", Some("on".to_string())),
        Ok(_) => Check::fail("Bluetooth radio", BLUETOOTH_OFF_HINT),
        Err(e) => Check::fail(
            "Bluetooth radio",
            &format!("could not read the Bluetooth radio state: {e}"),
        ),
    }
}

/// The caller renders the results (through the output sink, so `--json` stays NDJSON).
/// `toast_registration` is the toast identity check, run last (it lives with the toaster).
pub fn run(toast_registration: impl FnOnce() -> Check) -> Vec<Check> {
    let mut checks = vec![check_windows_apis()];
    let probe = probe_adapter();
    checks.extend(probe.checks);
    checks.push(toast_registration());
    checks
}

pub fn all_passed(checks: &[Check]) -> bool {
    checks.iter().all(|c| c.passed)
}
