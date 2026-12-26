//! Phones on the cable, through Apple's usbmux ([`crate::backend::endpoint`]), with
//! the trust and lock state and, when the phone answers, Developer Mode. Nothing here reads or
//! prints the pair record: trust and lock come from lockdownd's unpaired answers
//! (`linkprobe::probe::phone_state`), the rest from idevice, which uses the record in process.

use crate::backend::{err_text, muxd, provider_for};
use crate::outcome::{classify, Outcome};
use idevice::amfi::AmfiClient;
use idevice::lockdown::LockdownClient;
use idevice::usbmuxd::Connection;
use idevice::IdeviceService;
use serde::{Deserialize, Serialize};

/// Who hears each lockdown `DeviceName` read here, with the phone's UDID (the app's identity,
/// for its status bar: the install runs before general info does). Set once, by the app.
static NAME_LISTENER: std::sync::OnceLock<Box<dyn Fn(&str, &str) + Send + Sync>> = std::sync::OnceLock::new();

/// Called with (UDID, DeviceName) for every name read from a phone on the cable.
pub fn on_name(f: impl Fn(&str, &str) + Send + Sync + 'static) {
    let _ = NAME_LISTENER.set(Box::new(f));
}

pub(crate) fn heard_name(udid: &str, name: &str) {
    if name.trim().is_empty() {
        return;
    }
    if let Some(f) = NAME_LISTENER.get() {
        f(udid, name);
    }
}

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
    let c = crate::backend::probe_client();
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
    let mut c = match muxd().await {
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
                heard_name(&d.udid, &name);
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

/// Pure: the phone counts as listed (any USB phone when `udid` is None).
pub fn listed(udids: &[String], udid: Option<&str>) -> bool {
    match udid {
        Some(u) => udids.iter().any(|x| x == u),
        None => !udids.is_empty(),
    }
}

/// Waits (bounded, 300 ms polls) until Apple's usbmux lists the phone on USB: right after a
/// driver switch it takes a few seconds to see it. True when it does.
pub async fn wait_listed(udid: Option<&str>, max: std::time::Duration) -> bool {
    let end = tokio::time::Instant::now() + max;
    loop {
        if let Ok(mut c) = muxd().await {
            if let Ok(devs) = c.get_devices().await {
                let usb: Vec<String> = devs.into_iter().filter(|d| matches!(d.connection_type, Connection::Usb)).map(|d| d.udid).collect();
                if listed(&usb, udid) {
                    return true;
                }
            }
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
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

    #[test]
    fn listed_matches_the_udid_or_any_phone() {
        let v = vec!["a".to_string(), "b".to_string()];
        assert!(listed(&v, Some("b")));
        assert!(!listed(&v, Some("c")));
        assert!(listed(&v, None));
        assert!(!listed(&[], None));
    }

    #[test]
    fn sideload_talks_to_apples_usbmux_whatever_the_cable_route() {
        let apple = std::net::SocketAddr::from(([127, 0, 0, 1], usb::usbmux::APPLE_PORT));
        usb::usbmux::set_route(Some(usb::usbmux::Mode::Csmuxd));
        assert_eq!(usb::usbmux::endpoint().port(), usb::usbmux::CSMUXD_PORT);
        assert_eq!(crate::backend::endpoint(), apple);
        assert_eq!(crate::backend::probe_client().endpoint, apple);
        assert!(matches!(crate::backend::muxd_addr(), idevice::usbmuxd::UsbmuxdAddr::TcpSocket(a) if a == apple));
        usb::usbmux::set_route(None);
    }
}
