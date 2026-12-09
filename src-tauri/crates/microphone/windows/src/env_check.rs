//! Startup environment check and the "why is no iPhone listed" hint.

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_ALLCLASSES, DIGCF_PRESENT, SP_DEVINFO_DATA, SPDRP_SERVICE, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
    SetupDiGetDeviceRegistryPropertyW,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{KEY_WOW64_32KEY, KEY_WOW64_64KEY};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::core::{s, w};

use crate::console::from_wide;
use crate::hwout::choose_hw_output;
use crate::options::Options;
use crate::vmic::{ComRegistration, query_com_server};
use crate::{ids, usbmux};

pub fn windows_build() -> u32 {
    type RtlGetVersion = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    unsafe {
        let Ok(ntdll) = GetModuleHandleW(w!("ntdll.dll")) else {
            return 0;
        };
        let Some(f) = GetProcAddress(ntdll, s!("RtlGetVersion")) else {
            return 0;
        };
        let f: RtlGetVersion = std::mem::transmute(f);
        let mut v = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        if f(&mut v) == 0 { v.dwBuildNumber } else { 0 }
    }
}

/// Why usbmuxd lists no iPhone although one is plugged in (which driver owns it); empty if none.
pub fn apple_usb_driver_hint() -> String {
    let mut hint = String::new();
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(None, w!("USB"), None, DIGCF_PRESENT | DIGCF_ALLCLASSES)
        else {
            return hint;
        };
        let mut d = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        let mut i = 0;
        while SetupDiEnumDeviceInfo(set, i, &mut d).is_ok() {
            i += 1;
            let mut id = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(set, &d, Some(&mut id), None).is_err() {
                continue;
            }
            let id = from_wide(&id);
            let up = id.to_uppercase();
            if !up.contains("VID_05AC") || up.contains("&MI_") {
                continue;
            }
            let mut svc = [0u8; 256];
            let _ = SetupDiGetDeviceRegistryPropertyW(
                set,
                &d,
                SPDRP_SERVICE,
                None,
                Some(&mut svc),
                None,
            );
            let units: Vec<u16> = svc
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let service = from_wide(&units);
            if service.eq_ignore_ascii_case("VBoxUSB") || service.eq_ignore_ascii_case("usbipd") {
                hint = format!(
                    "the iPhone ({id}) is bound to usbipd's capture driver ({service}), so Windows' Apple driver and Apple Mobile Device Service cannot see it. A forced bind (\"Shared (forced)\" in `usbipd list`) keeps it captured even after `usbipd detach`. Fix, in an elevated prompt: `usbipd unbind --busid <BUSID>` (BUSID from `usbipd list`)."
                );
                break;
            }
            if service.is_empty() {
                hint = format!(
                    "an Apple USB device ({id}) is present but has no driver. Install the Apple Devices app from the Microsoft Store, then unplug and replug the iPhone."
                );
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    hint
}

/// False when a hard requirement is missing.
pub fn check_environment(o: &Options, need_usbmuxd: bool) -> bool {
    let mut ok = true;
    crate::log_info!("Environment:");
    crate::log_info!("  [ok]   Windows build {}", windows_build());
    if !need_usbmuxd {
        crate::log_info!("  [--]   usbmuxd not checked (not needed for this mode)");
    } else if usbmux::CLIENT.probe() {
        crate::log_info!(
            "  [ok]   usbmuxd listening on 127.0.0.1:27015 (Apple Mobile Device Service or csmuxd)"
        );
    } else {
        crate::log_error!(
            "nothing is listening on 127.0.0.1:27015. Install the Apple Devices app from the Microsoft Store (or iTunes), or start csmuxd.exe, then connect and unlock the iPhone."
        );
        ok = false;
    }
    if !o.no_sw {
        let show = |what: &str, c: &ComRegistration| {
            if c.present && c.file_exists {
                crate::log_info!("  [ok]   {what} registered machine-wide: {}", c.path);
            } else {
                crate::log_info!(
                    "  [ok]   {what}: not registered machine-wide; registered per user at runtime (no admin)"
                );
            }
        };
        show(
            "continuitymicrophone_ds.dll (x64)",
            &query_com_server(ids::DS_FILTER_CLSID_STR, KEY_WOW64_64KEY),
        );
        show(
            "continuitymicrophone_ds.dll (x86)",
            &query_com_server(ids::DS_FILTER_CLSID_STR, KEY_WOW64_32KEY),
        );
    }
    if !o.no_hw {
        match choose_hw_output(o, "<phone name>", "") {
            Ok(ep) => crate::log_info!(
                "  [ok]   hw microphone: {}",
                if ep.usbip {
                    "USB microphone \"<phone name> Microphone (Tether)\" (usbip-win2)".to_string()
                } else {
                    ep.name
                }
            ),
            Err(why) => crate::log_info!("  [--]   hw microphone: {why}"),
        }
    }
    ok
}
