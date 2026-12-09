//! Finding, opening and unpairing Bluetooth devices, for every module (was the enumeration in
//! `notifications::pairing`, `remote::ble::targets` and `speaker::engine::discovery`). The
//! records each feature builds from these (ANCS candidates, HID targets, A2DP devices) stay with
//! the feature: they read different properties.
//!
//! All calls block on WinRT; run them on an MTA thread, never from a WinRT callback. Finding a
//! device never gates on `IsPaired`: an iPhone's BLE record sits at a resolvable private address and reads
//! unpaired even when bonded.

use windows::core::HSTRING;
use windows::Devices::Bluetooth::GenericAttributeProfile::GattSession;
use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
use windows::Devices::Enumeration::{DeviceInformation, DeviceUnpairingResultStatus};

/// Every device matching an AQS selector.
pub fn find_all(selector: &HSTRING) -> windows::core::Result<Vec<DeviceInformation>> {
    collect(DeviceInformation::FindAllAsyncAqsFilter(selector)?.join()?)
}

/// [`find_all`], also fetching the named AEP properties up front (no per-device round trips).
pub fn find_all_with_properties(
    selector: &HSTRING,
    properties: &[&str],
) -> windows::core::Result<Vec<DeviceInformation>> {
    let props: windows_collections::IIterable<HSTRING> =
        properties.iter().map(|p| HSTRING::from(*p)).collect::<Vec<_>>().into();
    collect(DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(selector, &props)?.join()?)
}

fn collect(
    coll: windows::Devices::Enumeration::DeviceInformationCollection,
) -> windows::core::Result<Vec<DeviceInformation>> {
    let n = coll.Size()?;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        out.push(coll.GetAt(i)?);
    }
    Ok(out)
}

/// Every BLE device Windows knows (paired or not).
pub fn find_le() -> windows::core::Result<Vec<DeviceInformation>> {
    find_all(&BluetoothLEDevice::GetDeviceSelector()?)
}

/// BLE devices by pairing state.
pub fn find_le_by_pairing(paired: bool) -> windows::core::Result<Vec<DeviceInformation>> {
    find_all(&BluetoothLEDevice::GetDeviceSelectorFromPairingState(paired)?)
}

pub fn device_info(id: &HSTRING) -> windows::core::Result<DeviceInformation> {
    DeviceInformation::CreateFromIdAsync(id)?.join()
}

pub fn open_le(id: &HSTRING) -> windows::core::Result<BluetoothLEDevice> {
    BluetoothLEDevice::FromIdAsync(id)?.join()
}

pub fn open_classic(id: &HSTRING) -> windows::core::Result<BluetoothDevice> {
    BluetoothDevice::FromIdAsync(id)?.join()
}

pub fn le_connected(device: &BluetoothLEDevice) -> bool {
    device
        .ConnectionStatus()
        .map(|s| s == BluetoothConnectionStatus::Connected)
        .unwrap_or(false)
}

pub fn classic_connected(device: &BluetoothDevice) -> bool {
    device
        .ConnectionStatus()
        .map(|s| s == BluetoothConnectionStatus::Connected)
        .unwrap_or(false)
}

/// The opened device's pairing state (authoritative, unlike an enumeration result's).
pub fn le_paired(device: &BluetoothLEDevice) -> Option<bool> {
    device
        .DeviceInformation()
        .and_then(|d| d.Pairing())
        .and_then(|p| p.IsPaired())
        .ok()
}

/// A `GattSession` to the device with `SetMaintainConnection(true)`: holding it is what opens
/// and keeps the link, so take it before discovery and keep it alive. With `require_maintain`
/// a failed `SetMaintainConnection` is an error; without, the session is returned anyway.
pub fn maintained_session(
    device: &BluetoothLEDevice,
    require_maintain: bool,
) -> windows::core::Result<GattSession> {
    let session = match device.BluetoothDeviceId() {
        Ok(id) => shared_session(&id)?,
        // 1703 has no BluetoothDeviceId: any service's session is the device's session
        Err(_) => session_from_services(device)?,
    };
    let maintained = session.SetMaintainConnection(true);
    if require_maintain {
        maintained?;
    }
    Ok(session)
}

/// Live sessions by device id, held weakly: the holders (ANCS/AMS, data link, native status) own
/// them, so the link closes when the last one lets go.
static SESSIONS: std::sync::Mutex<Vec<(String, windows::core::Weak<GattSession>)>> =
    std::sync::Mutex::new(Vec::new());

/// One `GattSession` per device for the whole process while it is active, so every module rides
/// one LE link instead of each opening its own.
fn shared_session(
    id: &windows::Devices::Bluetooth::BluetoothDeviceId,
) -> windows::core::Result<GattSession> {
    use windows::core::Interface;
    use windows::Devices::Bluetooth::GenericAttributeProfile::GattSessionStatus;
    let key = id.Id()?.to_string();
    let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(_, w)| w.upgrade().is_some());
    if let Some(s) = map.iter().find(|(k, _)| *k == key).and_then(|(_, w)| w.upgrade()) {
        if s.SessionStatus() == Ok(GattSessionStatus::Active) {
            return Ok(s);
        }
    }
    let s = GattSession::FromDeviceIdAsync(id)?.join()?;
    map.retain(|(k, _)| *k != key);
    if let Ok(w) = s.downgrade() {
        map.push((key, w));
    }
    Ok(s)
}

/// The 1703 path: `GetGattServicesAsync` then `GattDeviceService.Session`.
fn session_from_services(device: &BluetoothLEDevice) -> windows::core::Result<GattSession> {
    let services = device.GetGattServicesAsync()?.join()?.Services()?;
    if services.Size()? == 0 {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "the device lists no GATT services",
        ));
    }
    services.GetAt(0)?.Session()
}

/// Removes the bond. With `only_if_paired`, a device that reads unpaired is left alone and
/// reported as `AlreadyUnpaired`.
pub fn unpair(
    id: &HSTRING,
    only_if_paired: bool,
) -> windows::core::Result<DeviceUnpairingResultStatus> {
    unpair_info(&device_info(id)?, only_if_paired)
}

pub fn unpair_info(
    info: &DeviceInformation,
    only_if_paired: bool,
) -> windows::core::Result<DeviceUnpairingResultStatus> {
    let pairing = info.Pairing()?;
    if only_if_paired && !pairing.IsPaired()? {
        return Ok(DeviceUnpairingResultStatus::AlreadyUnpaired);
    }
    pairing.UnpairAsync()?.join()?.Status()
}
