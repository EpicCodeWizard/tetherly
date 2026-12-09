//! The local Bluetooth adapter and radio, read only (was `remote::ble::adapter`,
//! `speaker::engine::radio` and the adapter half of `notifications::preflight`). Nothing here
//! switches Bluetooth on or off: that is the user's call.
//!
//! All calls block on WinRT; run them on an MTA thread.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Mirror of `Windows.Devices.Radios.RadioState` plus an "absent" case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum RadioState {
    On,
    Off,
    Disabled,
    Unknown,
    /// No Bluetooth radio present on the machine.
    Absent,
}

impl fmt::Display for RadioState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RadioState::On => "On",
            RadioState::Off => "Off",
            RadioState::Disabled => "Disabled",
            RadioState::Unknown => "Unknown",
            RadioState::Absent => "Absent",
        })
    }
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::RadioState;
    use windows::core::{IInspectable, Ref};
    use windows::Devices::Bluetooth::BluetoothAdapter;
    use windows::Devices::Radios::{Radio, RadioKind, RadioState as WinRadioState};
    use windows::Foundation::TypedEventHandler;

    /// The default adapter. `Ok(None)` when there is none (a null result, which windows 0.62
    /// reports as a `join()` error); `Err` only when the request itself could not be made.
    pub fn default_adapter() -> windows::core::Result<Option<BluetoothAdapter>> {
        let op = BluetoothAdapter::GetDefaultAsync()?;
        Ok(op.join().ok())
    }

    #[derive(Debug, Clone)]
    pub struct AdapterInfo {
        pub name: String,
        pub address: u64,
        pub peripheral_supported: bool,
        pub central_supported: bool,
        pub low_energy_supported: bool,
        pub powered_on: bool,
    }

    impl AdapterInfo {
        pub fn address_string(&self) -> String {
            crate::addr::format_bt_address(self.address)
        }
    }

    /// The default adapter's roles and radio. `Ok(None)` when there is no adapter or its address
    /// cannot be read.
    pub fn adapter_info() -> windows::core::Result<Option<AdapterInfo>> {
        let Some(adapter) = default_adapter()? else {
            return Ok(None);
        };
        let Ok(address) = adapter.BluetoothAddress() else {
            return Ok(None);
        };
        let peripheral_supported = adapter.IsPeripheralRoleSupported().unwrap_or(false);
        let central_supported = adapter.IsCentralRoleSupported().unwrap_or(false);
        let low_energy_supported = adapter.IsLowEnergySupported().unwrap_or(false);

        let (name, powered_on) = match adapter.GetRadioAsync().and_then(|op| op.join()) {
            Ok(radio) => {
                let name = radio.Name().map(|h| h.to_string_lossy()).unwrap_or_default();
                let on = radio.State().map(|s| s == WinRadioState::On).unwrap_or(false);
                (name, on)
            }
            Err(_) => (String::new(), false),
        };
        let name = if name.is_empty() { "Bluetooth Adapter".to_string() } else { name };

        Ok(Some(AdapterInfo {
            name,
            address,
            peripheral_supported,
            central_supported,
            low_energy_supported,
            powered_on,
        }))
    }

    pub fn radios() -> windows::core::Result<Vec<Radio>> {
        let radios = Radio::GetRadiosAsync()?.join()?;
        let n = radios.Size()?;
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            out.push(radios.GetAt(i)?);
        }
        Ok(out)
    }

    /// Every radio as `name [kind]: state`.
    pub fn list_radios() -> windows::core::Result<Vec<String>> {
        Ok(radios()?
            .into_iter()
            .map(|radio| {
                let name = radio.Name().map(|h| h.to_string_lossy()).unwrap_or_default();
                let kind = radio.Kind().map(|k| format!("{k:?}")).unwrap_or_default();
                let state = radio.State().map(|s| format!("{s:?}")).unwrap_or_default();
                format!("{name} [{kind}]: {state}")
            })
            .collect())
    }

    /// The first Bluetooth radio.
    pub fn bluetooth_radio() -> windows::core::Result<Option<Radio>> {
        for r in radios()? {
            if r.Kind()? == RadioKind::Bluetooth {
                return Ok(Some(r));
            }
        }
        Ok(None)
    }

    pub fn map_state(s: WinRadioState) -> RadioState {
        match s {
            WinRadioState::On => RadioState::On,
            WinRadioState::Off => RadioState::Off,
            WinRadioState::Disabled => RadioState::Disabled,
            _ => RadioState::Unknown,
        }
    }

    /// `Absent` if there is no radio.
    pub fn radio_state() -> windows::core::Result<RadioState> {
        match bluetooth_radio()? {
            None => Ok(RadioState::Absent),
            Some(r) => Ok(map_state(r.State()?)),
        }
    }

    pub fn radio_name() -> windows::core::Result<Option<String>> {
        match bluetooth_radio()? {
            None => Ok(None),
            Some(r) => Ok(Some(r.Name()?.to_string())),
        }
    }

    /// Calls `on_change(true)` when the radio turns On, `false` otherwise. Keep the returned
    /// `Radio` alive or the subscription ends. `Ok(None)` when there is no radio.
    pub fn subscribe_radio_state(
        on_change: impl Fn(bool) + Send + 'static,
    ) -> windows::core::Result<Option<(Radio, i64)>> {
        let radio = match bluetooth_radio()? {
            Some(r) => r,
            None => return Ok(None),
        };
        let handler = TypedEventHandler::<Radio, IInspectable>::new(
            move |sender: Ref<Radio>, _args: Ref<IInspectable>| {
                if let Some(r) = sender.as_ref() {
                    on_change(r.State().map(|s| s == WinRadioState::On).unwrap_or(false));
                }
                Ok(())
            },
        );
        let token = radio.StateChanged(&handler)?;
        Ok(Some((radio, token)))
    }
}
