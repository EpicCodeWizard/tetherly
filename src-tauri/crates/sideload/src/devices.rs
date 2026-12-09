//! Phones on the cable, through Apple Mobile Device Service (usbmux on 127.0.0.1:27015), with
//! the trust and lock state and, when the phone answers, Developer Mode. Nothing here reads or
//! prints the pair record: trust and lock come from lockdownd's unpaired answers
//! (`linkprobe::probe::phone_state`), the rest from idevice, which uses the record in process.

use crate::backend::{err_text, provider_for};
use crate::outcome::{classify, Outcome};
use idevice::amfi::AmfiClient;
use idevice::lockdown::LockdownClient;
use idevice::usbmuxd::{Connection, UsbmuxdConnection};
use idevice::IdeviceService;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneState {
    Ready,
    /// Screen locked (passcode): unlock it.
    Locked,
    /// Has not trusted this PC: tap Trust.
    NotTrusted,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub udid: String,
    /// usbmux id of this connection (changes when the cable is replugged).
    pub device_id: u32,
    pub name: String,
    pub ios_version: Option<String>,
    pub product_type: Option<String>,
    pub state: PhoneState,
    /// `ok` or `phone_locked` (locked or not trusted).
    pub outcome: Outcome,
    /// Developer Mode, when readable (needs a ready phone).
    pub developer_mode: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DevicesReport {
    /// `ok` (at least one phone), `no_cable`, `apple_service_missing`.
    pub outcome: Outcome,
    pub message: String,
    pub devices: Vec<DeviceInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeveloperModeReport {
    pub outcome: Outcome,
    pub message: String,
    /// None: not readable (phone locked, not trusted, or too old for the AMFI service).
    pub enabled: Option<bool>,
}

pub fn state_outcome(s: PhoneState) -> Outcome {
    match s {
        PhoneState::Locked | PhoneState::NotTrusted => Outcome::PhoneLocked,
        _ => Outcome::Ok,
    }
}

pub async fn state_of(device_id: u32) -> PhoneState {
    let c = usb::usbmux::aio::UsbmuxClient::new(
        None,
        usb::usbmux::aio::ident("Tetherly", usb::usbmux::KeyOrder::TypeFirst, usb::plist::Layout::Compact),
        std::time::Duration::from_secs(5),
    );
    match linkprobe::probe::phone_state(&c, i64::from(device_id)).await {
        linkprobe::probe::CableState::Ready => PhoneState::Ready,
        linkprobe::probe::CableState::Locked => PhoneState::Locked,
        linkprobe::probe::CableState::NotTrusted => PhoneState::NotTrusted,
        linkprobe::probe::CableState::Unknown => PhoneState::Unknown,
    }
}

pub async fn list() -> DevicesReport {
    let fail = |text: String| {
        let o = match classify(&text) {
            Outcome::Failed => Outcome::AppleServiceMissing,
            o => o,
        };
        DevicesReport { outcome: o, message: o.text().to_string(), devices: Vec::new() }
    };
    let mut c = match UsbmuxdConnection::default().await {
        Ok(c) => c,
        Err(e) => return fail(err_text(e)),
    };
    let raw = match c.get_devices().await {
        Ok(d) => d,
        Err(e) => return fail(err_text(e)),
    };
    let mut devices = Vec::new();
    for d in raw.into_iter().filter(|d| matches!(d.connection_type, Connection::Usb)) {
        let state = state_of(d.device_id).await;
        let (mut name, mut ios_version, mut product_type, mut developer_mode) = (String::new(), None, None, None);
        if let Ok(p) = provider_for(&d.udid).await {
            if let Ok(mut lc) = LockdownClient::connect(&p).await {
                let get = |v: Result<plist::Value, idevice::IdeviceError>| v.ok().and_then(|v| v.as_string().map(str::to_string));
                name = get(lc.get_value(Some("DeviceName"), None).await).unwrap_or_default();
                ios_version = get(lc.get_value(Some("ProductVersion"), None).await);
                product_type = get(lc.get_value(Some("ProductType"), None).await);
            }
            if state == PhoneState::Ready {
                if let Ok(mut a) = AmfiClient::connect(&p).await {
                    developer_mode = a.get_developer_mode_status().await.ok();
                }
            }
        }
        devices.push(DeviceInfo { udid: d.udid, device_id: d.device_id, name, ios_version, product_type, state, outcome: state_outcome(state), developer_mode });
    }
    if devices.is_empty() {
        return DevicesReport { outcome: Outcome::NoCable, message: Outcome::NoCable.text().into(), devices };
    }
    DevicesReport { outcome: Outcome::Ok, message: format!("{} iPhone(s) on the cable", devices.len()), devices }
}

pub async fn developer_mode(udid: &str) -> DeveloperModeReport {
    let report = |o: Outcome, enabled: Option<bool>| DeveloperModeReport { outcome: o, message: o.text().into(), enabled };
    let rep = list().await;
    if rep.outcome != Outcome::Ok {
        return report(rep.outcome, None);
    }
    let Some(d) = rep.devices.iter().find(|d| d.udid == udid) else { return report(Outcome::NoCable, None) };
    if d.outcome != Outcome::Ok {
        return report(d.outcome, None);
    }
    match d.developer_mode {
        Some(on) => DeveloperModeReport {
            outcome: if on { Outcome::Ok } else { Outcome::NeedsDeveloperMode },
            message: if on { "Developer Mode is on".into() } else { Outcome::NeedsDeveloperMode.text().into() },
            enabled: Some(on),
        },
        None => DeveloperModeReport { outcome: Outcome::Ok, message: "Developer Mode could not be read".into(), enabled: None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_map_to_the_linkprobe_outcome_names() {
        assert_eq!(state_outcome(PhoneState::Locked), Outcome::PhoneLocked);
        assert_eq!(state_outcome(PhoneState::NotTrusted), Outcome::PhoneLocked);
        assert_eq!(state_outcome(PhoneState::Ready), Outcome::Ok);
        assert_eq!(state_outcome(PhoneState::Unknown), Outcome::Ok);
        assert_eq!(serde_json::to_string(&PhoneState::NotTrusted).unwrap(), "\"not_trusted\"");
    }
}
