//! Windows' own Phone Link / "Mobile devices" competes with Tetherly for the iPhone: it takes the
//! phone's audio over Bluetooth and holds the Hands-Free, contacts (PBAP) and messages services.
//! Read only: the page warns while either switch is on, and offers the Settings page.
//!
//! `phonelink_status` -> `{ on: bool }`; event `phonelink://status` with the same payload whenever
//! the switches change (registry change notification, no polling).

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET, RRF_RT_REG_DWORD,
    RegCloseKey, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows::core::{HSTRING, PCWSTR, w};

const KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Mobility");

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status {
    pub on: bool,
}

fn dword(name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut len = 4u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, KEY, &HSTRING::from(name), RRF_RT_REG_DWORD, None, Some((&mut v as *mut u32).cast()), Some(&mut len))
    };
    r.is_ok().then_some(v)
}

/// Either switch on (a missing value counts as off: never set up).
pub fn status() -> Status {
    let on = |n: &str| dword(n).is_some_and(|v| v != 0);
    Status { on: on("PhoneLinkEnabled") || on("CrossDeviceEnabled") }
}

#[tauri::command]
pub fn phonelink_status() -> Status {
    status()
}

/// Opens Settings > Bluetooth & devices > Mobile devices.
#[tauri::command]
pub fn phonelink_open_settings() -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let r = unsafe { ShellExecuteW(None, w!("open"), w!("ms-settings:mobile-devices"), None, None, SW_SHOWNORMAL) };
    if r.0 as isize > 32 { Ok(()) } else { Err(i18n::t("errors.backend.cannotOpenSettings").into()) }
}

/// Emits `phonelink://status` on every change of the Mobility key. Call once from setup.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    let _ = std::thread::Builder::new().name("phonelink-watch".into()).spawn(move || {
        let mut key = HKEY::default();
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, KEY, None, KEY_READ | KEY_NOTIFY, &mut key) }.is_err() {
            return;
        }
        let mut last = status();
        let _ = app.emit("phonelink://status", last);
        loop {
            // blocks until a value under the key changes
            if unsafe { RegNotifyChangeKeyValue(key, false, REG_NOTIFY_CHANGE_LAST_SET, Some(HANDLE::default()), false) }.is_err() {
                break;
            }
            let now = status();
            if now != last {
                let _ = app.emit("phonelink://status", now);
                last = now;
            }
        }
        unsafe {
            let _ = RegCloseKey(key);
        }
    });
}
