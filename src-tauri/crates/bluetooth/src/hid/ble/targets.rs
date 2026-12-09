//! Bonded and connected centrals (the targets that paired with us) and bond removal.
//! They connect to this PC; this is not the generic Windows paired-devices list.

use windows::core::HSTRING;
use windows::Devices::Bluetooth::GenericAttributeProfile::GattSession;
use windows::Devices::Bluetooth::BluetoothLEDevice;

use crate::devices;

use crate::hid::error::{BleHidError, Result};

#[derive(Debug, Clone)]
pub struct Target {
    pub name: String,
    /// Opaque DeviceInformation id (used for unpair / reconnect).
    pub id: String,
    pub address: Option<u64>,
    pub bonded: bool,
    pub connected: bool,
}

impl Target {
    pub fn address_string(&self) -> String {
        match self.address {
            Some(a) => crate::addr::format_bt_address(a),
            None => "--:--:--:--:--:--".to_string(),
        }
    }

    /// Name (exact or substring), address or device id, case-insensitive.
    pub fn matches(&self, sel: &str) -> bool {
        let sel_l = sel.to_ascii_lowercase();
        self.name.to_ascii_lowercase() == sel_l
            || self.name.to_ascii_lowercase().contains(&sel_l)
            || self.address_string().to_ascii_lowercase() == sel_l
            || self.id.to_ascii_lowercase() == sel_l
    }
}

/// Blocking WinRT; call via `ble::on_winrt`.
pub fn list_targets() -> Result<Vec<Target>> {
    let mut targets = Vec::new();
    for di in devices::find_le_by_pairing(true)? {
        let name = di.Name().map(|h| h.to_string_lossy()).unwrap_or_default();
        let id = di.Id().map(|h| h.to_string_lossy()).unwrap_or_default();
        // IsPaired on an enumeration result is unreliable (defaults to false); fallback only
        let mut bonded = di.Pairing().and_then(|p| p.IsPaired()).unwrap_or(false);

        // the opened device has the authoritative pairing state
        let (address, connected) = match devices::open_le(&di.Id()?) {
            Ok(dev) => {
                if devices::le_paired(&dev) == Some(true) {
                    bonded = true;
                }
                (dev.BluetoothAddress().ok(), devices::le_connected(&dev))
            }
            Err(_) => (None, false),
        };

        targets.push(Target { name: display_name(&name), id, address, bonded, connected });
    }
    Ok(targets)
}

fn display_name(name: &str) -> String {
    if name.trim().is_empty() {
        "(unnamed device)".to_string()
    } else {
        name.to_string()
    }
}

/// Opens the LE link to a bonded device with a maintained `GattSession`.
/// Keep the returned device and session alive to hold the link.
pub fn open_maintained_session(device_id: &str) -> Result<(BluetoothLEDevice, GattSession)> {
    let device = devices::open_le(&HSTRING::from(device_id))?;
    let session = devices::maintained_session(&device, true)?;
    let connected = devices::le_connected(&device);
    tracing::info!(
        "[LINK] opened maintained GattSession to {} (connected={connected})",
        device.Name().map(|h| h.to_string_lossy()).unwrap_or_default()
    );
    Ok((device, session))
}

/// Blocking WinRT; call via `ble::on_winrt`.
pub fn unpair(selector: &str) -> Result<()> {
    let targets = list_targets()?;
    let target = targets
        .into_iter()
        .find(|t| t.matches(selector))
        .ok_or_else(|| BleHidError::UnknownTarget(selector.to_string()))?;

    let status = devices::unpair(&HSTRING::from(&target.id), false)?;
    tracing::info!("unpair '{}' -> {:?}", target.name, status);
    Ok(())
}
