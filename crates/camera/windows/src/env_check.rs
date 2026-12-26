//! Startup environment checks. Hard failures say exactly what to do.

use crate::options::Options;
use crate::vcam::{ComRegistration, DS_FILTER_CLSID, MF_SOURCE_CLSID, query_com_server};
use crate::{tuning, usbmux};
use windows::Win32::System::Registry::{KEY_WOW64_32KEY, KEY_WOW64_64KEY};

#[derive(Default)]
pub struct EnvResult {
    pub ok: bool,
    pub os_build: u32,
    pub amds: bool,
}

pub fn windows_build() -> u32 {
    use windows::Win32::System::LibraryLoader::*;
    type RtlGetVersion = unsafe extern "system" fn(
        *mut windows::Win32::System::SystemInformation::OSVERSIONINFOW,
    ) -> i32;
    unsafe {
        let Ok(nt) = GetModuleHandleW(windows::core::w!("ntdll.dll")) else {
            return 0;
        };
        let Some(f) = GetProcAddress(nt, windows::core::s!("RtlGetVersion")) else {
            return 0;
        };
        let f: RtlGetVersion = std::mem::transmute(f);
        let mut v = windows::Win32::System::SystemInformation::OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<
                windows::Win32::System::SystemInformation::OSVERSIONINFOW,
            >() as u32,
            ..Default::default()
        };
        if f(&mut v) == 0 { v.dwBuildNumber } else { 0 }
    }
}

/// Why AMDS might list no iPhone: the driver owning each Apple (VID_05AC) USB device.
pub fn apple_usb_driver_hint() -> String {
    use windows::Win32::Devices::DeviceAndDriverInstallation::*;
    let mut hint = String::new();
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(
            None,
            windows::core::w!("USB"),
            None,
            DIGCF_PRESENT | DIGCF_ALLCLASSES,
        ) else {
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
            let id_s =
                String::from_utf16_lossy(&id[..id.iter().position(|&c| c == 0).unwrap_or(0)]);
            let up = id_s.to_uppercase();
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
            let w: Vec<u16> = svc
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            let service = String::from_utf16_lossy(&w);
            if service.eq_ignore_ascii_case("VBoxUSB") || service.eq_ignore_ascii_case("usbipd") {
                hint = format!(
                    "the iPhone ({id_s}) is bound to usbipd's capture driver ({service}), so Windows' Apple driver and Apple Mobile Device Service cannot see it. A forced bind (\"Shared (forced)\" in `usbipd list`) keeps it captured even after `usbipd detach`. Fix, in an elevated prompt: `usbipd unbind --busid <BUSID>` (BUSID from `usbipd list`)."
                );
                break;
            }
            if service.is_empty() {
                hint = format!(
                    "an Apple USB device ({id_s}) is present but has no driver. Install the Apple Devices app from the Microsoft Store, then unplug and replug the iPhone."
                );
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    hint
}

/// The decoder caps, asked in the decode device the pipeline already holds: a context of its own
/// cost 85 to 215 ms of every start. Err text was logged.
pub fn check_gpu(o: &Options) -> Result<String, ()> {
    match gpu::report(gpu::Job::H264Decode, gpu::pref(), o.gpu_ordinal, true) {
        Ok(rep) => {
            info!("  [ok]   GPU decode: {rep}");
            Ok(rep)
        }
        Err(e) => {
            error!("GPU decode: {e}");
            Err(())
        }
    }
}

pub fn check_environment(o: &Options, need_amds: bool) -> EnvResult {
    let mut r = EnvResult {
        ok: true,
        ..Default::default()
    };
    info!("Environment:");
    r.os_build = windows_build();
    if r.os_build >= 22000 {
        info!(
            "  [ok]   Windows build {} (>= 22000: MFCreateVirtualCamera available)",
            r.os_build
        );
    } else {
        error!(
            "Windows build {}: MFCreateVirtualCamera needs Windows 11 (build 22000+); it returns E_NOINTERFACE here. The Media Foundation camera is impossible on this OS.",
            r.os_build
        );
        r.ok = false;
    }
    let vcam_api = unsafe {
        use windows::Win32::System::LibraryLoader::*;
        LoadLibraryExW(
            windows::core::w!("mfsensorgroup.dll"),
            None,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
        .ok()
        .and_then(|m| GetProcAddress(m, windows::core::s!("MFCreateVirtualCamera")))
        .is_some()
    };
    info!(
        "  [{}]   mfsensorgroup!MFCreateVirtualCamera {}",
        if vcam_api { "ok" } else { "FAIL" },
        if vcam_api { "present" } else { "missing" }
    );
    if !vcam_api {
        r.ok = false;
    }
    r.amds = usbmux::CLIENT.probe();
    if r.amds {
        info!("  [ok]   csmuxd listening on 127.0.0.1:{}", usbmux::CLIENT.port());
    } else if need_amds {
        error!(
            "csmuxd is not reachable on 127.0.0.1:{}. Connect the iPhone by cable, accept the driver prompt and unlock it.",
            usbmux::CLIENT.port()
        );
        r.ok = false;
    } else {
        info!("  [--]   csmuxd not reachable (not needed for this mode)");
    }
    // the GPU line comes from `check_gpu` once the pipeline holds its device
    let mf = query_com_server(MF_SOURCE_CLSID, KEY_WOW64_64KEY);
    let ds64 = query_com_server(DS_FILTER_CLSID, KEY_WOW64_64KEY);
    let ds32 = query_com_server(DS_FILTER_CLSID, KEY_WOW64_32KEY);
    if !o.no_mf {
        let c = &mf;
        if c.present && c.file_exists {
            info!("  [ok]   camerafy_mf.dll (x64) registered: {}", c.path);
        } else if c.present {
            warn!(
                "camerafy_mf.dll (x64) registered at {}, but that file does not exist",
                c.path
            );
        } else {
            warn!("camerafy_mf.dll (x64) is not registered (run `camera install` elevated)");
        }
    }
    if !o.no_ds {
        let show = |what: &str, c: &ComRegistration| {
            if c.present && c.file_exists {
                info!("  [ok]   {what} registered machine-wide: {}", c.path);
            } else {
                info!(
                    "  [ok]   {what}: not registered machine-wide; registered per user at runtime (no admin)"
                );
            }
        };
        show("camerafy_ds.dll (x64)", &ds64);
        show("camerafy_ds.dll (x86)", &ds32);
    }
    info!("  {}", tuning::power_advisory());
    r
}
