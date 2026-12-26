//! The Wi-Fi radio, read only. A failed start reports Wi-Fi being off so the window can say so;
//! Tetherly never switches the Wi-Fi radio on itself.

use windows::Devices::Radios::{Radio, RadioAccessStatus, RadioKind, RadioState};

fn wifi_radios() -> Vec<Radio> {
    let access = match Radio::RequestAccessAsync().and_then(|op| op.join()) {
        Ok(status) => status,
        Err(_) => return Vec::new(),
    };
    if access != RadioAccessStatus::Allowed {
        return Vec::new();
    }
    let radios = match Radio::GetRadiosAsync().and_then(|op| op.join()) {
        Ok(radios) => radios,
        Err(_) => return Vec::new(),
    };
    radios.into_iter().filter(|r| r.Kind().map(|k| k == RadioKind::WiFi).unwrap_or(false)).collect()
}

/// `None`: no Wi-Fi radio could be read (none, or access refused).
pub fn wifi_on() -> Option<bool> {
    let radios = wifi_radios();
    if radios.is_empty() {
        return None;
    }
    Some(radios.iter().any(|r| r.State().map(|s| s == RadioState::On).unwrap_or(false)))
}
