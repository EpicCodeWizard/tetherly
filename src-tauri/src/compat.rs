//! Host compatibility: the Windows build, the baseline, and per feature whether the APIs it
//! needs exist here. Everything is probed (WinRT type and property presence, DLL exports,
//! COM interfaces, a real D3D11 device and its decoder profiles), never inferred from the
//! build number; the build only names what is missing. Rows carry the reason they are
//! unavailable, and the full report goes to `%LOCALAPPDATA%\Tetherly\logs\compatibility.log`
//! once per start. COMPATIBILITY.md is the table behind it.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;

/// The oldest build the exe loads on: nothing in its import table is newer (checked by
/// `tests/imports.rs`), Rust needs Windows 10, WebView2 supports LTSC 2016 (1607).
pub const START_BUILD: u32 = 14393;
/// Windows 10 1809 (LTSC 2019): the app starts and the core features work.
pub const BASELINE_BUILD: u32 = 17763;
pub const BASELINE_NAME: &str = "Windows 10 version 1809 (build 17763)";

#[derive(Clone, Copy)]
enum Check {
    /// `ApiInformation.IsTypePresent`.
    Type(&'static str),
    /// `ApiInformation.IsPropertyPresent(type, property)`.
    Property(&'static str, &'static str),
    /// A System32 DLL exports this function.
    Export(&'static str, &'static str),
    /// The build a third-party installer insists on (no API to probe for it).
    Build(u32),
    /// Any one of these.
    Any(&'static [Check]),
}

/// One thing a feature needs that is newer than the start build.
#[derive(Clone, Copy)]
pub struct Need {
    /// The text, from en.json for the needs shown in the UI.
    pub what: fn() -> &'static str,
    /// As Microsoft Learn (or the installer) states it.
    pub min: fn() -> &'static str,
    check: Check,
}

const fn need(what: fn() -> &'static str, min: fn() -> &'static str, check: Check) -> Need {
    Need { what, min, check }
}

const GATT_SESSION: Need = need(
    || i18n::t("errors.compat.what.gattSession"),
    || i18n::t("errors.compat.min.win1703"),
    Check::Type("Windows.Devices.Bluetooth.GenericAttributeProfile.GattSession"),
);
/// `GattSession.FromDeviceIdAsync(BluetoothLEDevice.BluetoothDeviceId)` from 1709; on 1703
/// `bluetooth::devices::maintained_session` takes a service's `GattDeviceService.Session`.
const GATT_SESSION_OPEN: Need = need(
    || i18n::t("errors.compat.what.gattSessionOpen"),
    || i18n::t("errors.compat.min.win1703"),
    Check::Any(&[
        Check::Property("Windows.Devices.Bluetooth.BluetoothLEDevice", "BluetoothDeviceId"),
        Check::Property("Windows.Devices.Bluetooth.GenericAttributeProfile.GattDeviceService", "Session"),
    ]),
);
const GATT_SERVER: Need = need(
    || i18n::t("errors.compat.what.gattServer"),
    || i18n::t("errors.compat.min.win1703"),
    Check::Type("Windows.Devices.Bluetooth.GenericAttributeProfile.GattServiceProvider"),
);
const A2DP_SINK: Need = need(
    || i18n::t("errors.compat.what.a2dpSink"),
    || i18n::t("errors.compat.min.win2004"),
    Check::Type("Windows.Media.Audio.AudioPlaybackConnection"),
);
/// Optional for the camera: without it only the DirectShow camera runs.
const MF_VCAM: Need = need(
    || i18n::t("errors.compat.what.mfVirtualCamera"),
    || i18n::t("errors.compat.min.win11"),
    Check::Export("mfsensorgroup.dll", "MFCreateVirtualCamera"),
);
/// Optional for the microphone: usbip-win2 0.9.8.0's setup.iss has `MinVersion=10.0.18362`.
/// Below it the microphone uses a virtual cable and the DirectShow filter.
const USBIP: Need = need(
    || i18n::t("errors.compat.what.usbip"),
    || i18n::t("errors.compat.min.win1903"),
    Check::Build(18362),
);

/// Hard requirements per feature or row id; a missing one makes the rows unavailable.
pub fn needs(id: &str) -> &'static [Need] {
    match id {
        "notifications" => &[GATT_SERVER, GATT_SESSION, GATT_SESSION_OPEN],
        "remote-control" => &[GATT_SERVER],
        "bluetooth-speaker" => &[A2DP_SINK],
        _ => &[],
    }
}

/// Whether `MFCreateVirtualCamera` exists here (Windows 11).
pub fn mf_virtual_camera_present() -> bool {
    static P: OnceLock<bool> = OnceLock::new();
    *P.get_or_init(|| satisfied(MF_VCAM.check))
}

/// What a row falls back to on this Windows, shown before its note.
pub fn row_notice(row: &str) -> Option<&'static str> {
    match row {
        "camera" if !mf_virtual_camera_present() => Some(
            i18n::t("errors.compat.cameraFallback"),
        ),
        "microphone" if !satisfied(USBIP.check) => Some(
            i18n::t("errors.compat.micFallback"),
        ),
        _ => None,
    }
}

fn type_present(name: &str) -> bool {
    use windows::Foundation::Metadata::ApiInformation;
    ApiInformation::IsTypePresent(&windows::core::HSTRING::from(name)).unwrap_or(false)
}

fn property_present(ty: &str, prop: &str) -> bool {
    use windows::Foundation::Metadata::ApiInformation;
    use windows::core::HSTRING;
    ApiInformation::IsPropertyPresent(&HSTRING::from(ty), &HSTRING::from(prop)).unwrap_or(false)
}

/// System32 only; the module stays loaded (they are system DLLs).
pub fn export_present(dll: &str, func: &str) -> bool {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    let d = windows::core::HSTRING::from(dll);
    let f = std::ffi::CString::new(func).unwrap_or_default();
    // SAFETY: plain loader calls with NUL-terminated strings.
    unsafe {
        LoadLibraryExW(&d, None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .ok()
            .and_then(|m| GetProcAddress(m, windows::core::PCSTR(f.as_ptr() as _)))
            .is_some()
    }
}

/// (major, minor, build) from RtlGetVersion, which no compatibility shim rewrites.
pub fn os_version() -> (u32, u32, u32) {
    static V: OnceLock<(u32, u32, u32)> = OnceLock::new();
    *V.get_or_init(|| {
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
        type RtlGetVersion = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
        // SAFETY: ntdll is always loaded; RtlGetVersion fills the struct it is given.
        unsafe {
            let Ok(nt) = GetModuleHandleW(windows::core::w!("ntdll.dll")) else { return (0, 0, 0) };
            let Some(f) = GetProcAddress(nt, windows::core::s!("RtlGetVersion")) else { return (0, 0, 0) };
            let f: RtlGetVersion = std::mem::transmute(f);
            let mut v = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
            if f(&mut v) != 0 {
                return (0, 0, 0);
            }
            (v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber)
        }
    })
}

pub fn os_name() -> String {
    let (maj, min, build) = os_version();
    let name = if build >= 22000 { i18n::t("errors.compat.windows11") } else if maj == 10 { i18n::t("errors.compat.windows10") } else { i18n::t("errors.compat.windows") };
    i18n::tf("errors.compat.osName", &[("name", &name), ("major", &maj), ("minor", &min), ("build", &build)])
}

fn satisfied(c: Check) -> bool {
    match c {
        Check::Type(t) => type_present(t),
        Check::Property(t, p) => property_present(t, p),
        Check::Export(d, f) => export_present(d, f),
        Check::Build(b) => os_version().2 >= b,
        Check::Any(l) => l.iter().any(|c| satisfied(*c)),
    }
}

/// Why this row of `feature` cannot run here, or None. Probed once per row.
pub fn unavailable_reason(feature: &str, row: &str) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let key = format!("{feature}/{row}");
    if let Some(r) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return r.clone();
    }
    let row_needs = if row == feature { &[][..] } else { needs(row) };
    let missing: Vec<&Need> = needs(feature).iter().chain(row_needs).filter(|n| !satisfied(n.check)).collect();
    let r = if missing.is_empty() {
        None
    } else {
        let list: Vec<String> = missing.iter().map(|n| i18n::tf("errors.compat.orLater", &[("what", &(n.what)()), ("min", &(n.min)())])).collect();
        Some(i18n::tf("errors.compat.needs", &[("list", &list.join(i18n::t("errors.compat.and"))), ("os", &os_name())]))
    };
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, r.clone());
    r
}

/// Optional extras: missing ones only cost speed or polish, never a feature.
const EXTRAS: &[Need] = &[
    MF_VCAM,
    USBIP,
    need(|| "precise timers (CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)", || "Windows 10 version 1803 (build 17134)", Check::Build(17134)),
    need(|| "race-free mirrored ring buffers (MapViewOfFile3)", || "Windows 10 version 1803 (build 17134)", Check::Export("kernelbase.dll", "MapViewOfFile3")),
    need(|| "per-monitor DPI v2 (SetProcessDpiAwarenessContext)", || "Windows 10 version 1703 (build 15063)", Check::Export("user32.dll", "SetProcessDpiAwarenessContext")),
    need(|| "driver removal through DiUninstallDriverW", || "Windows 10 version 1703 (build 15063)", Check::Export("newdev.dll", "DiUninstallDriverW")),
    need(|| "EcoQoS thread power throttling", || "Windows 11 (build 22000)", Check::Build(22000)),
    need(|| "Bluetooth LE preferred connection parameters", || "Windows 11 (build 22000)", Check::Type("Windows.Devices.Bluetooth.BluetoothLEPreferredConnectionParameters")),
    need(|| "excluding windows from capture (WDA_EXCLUDEFROMCAPTURE)", || "Windows 10 version 2004 (build 19041)", Check::Build(19041)),
];

/// The vendor-neutral GPU part: every DXGI hardware adapter, a real D3D11 device on it and its
/// DXVA decoder profiles; then each GPU backend's own check (driver DLLs, signatures, caps).
fn gpu_report(out: &mut String) {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::core::Interface;

    let _ = writeln!(out, "\nGPU (DXGI adapters, a D3D11 device on each, DXVA profiles)");
    let Ok(f) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        let _ = writeln!(out, "  DXGI unavailable: no GPU path");
        return;
    };
    let _ = writeln!(
        out,
        "  IDXGIFactory6 (GPU presenter, 1803+): {}",
        if f.cast::<IDXGIFactory6>().is_ok() { "yes" } else { "no" }
    );
    let mut i = 0;
    while let Ok(a) = unsafe { f.EnumAdapters1(i) } {
        i += 1;
        let Ok(d) = (unsafe { a.GetDesc1() }) else { continue };
        let name = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string();
        let software = d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
        let _ = write!(
            out,
            "  adapter {}: {name} (PCI {:04x}:{:04x}, LUID {:08x}:{:08x}{})",
            i - 1,
            d.VendorId,
            d.DeviceId,
            d.AdapterLuid.HighPart,
            d.AdapterLuid.LowPart,
            if software { ", software" } else { "" }
        );
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let mut dev: Option<ID3D11Device> = None;
        let r = unsafe {
            D3D11CreateDevice(
                &a,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
        };
        let dev = match (r, dev) {
            (Ok(()), Some(d)) => d,
            (r, _) => {
                let _ = writeln!(out, ": no D3D11 device ({})", r.err().map(|e| e.message()).unwrap_or_default());
                continue;
            }
        };
        let fl = unsafe { dev.GetFeatureLevel() }.0;
        let _ = write!(out, ": D3D11 FL {:x}.{:x}", fl >> 12, (fl >> 8) & 0xF);
        let _ = write!(out, ", ID3D11Device5 {}", if dev.cast::<ID3D11Device5>().is_ok() { "yes" } else { "no" });
        match dev.cast::<ID3D11VideoDevice>() {
            Ok(v) => {
                let has = |g: &windows::core::GUID| unsafe {
                    (0..v.GetVideoDecoderProfileCount()).any(|k| v.GetVideoDecoderProfile(k).is_ok_and(|p| p == *g))
                        && v.CheckVideoDecoderFormat(g, DXGI_FORMAT_NV12).is_ok_and(|b| b.as_bool())
                };
                let _ = writeln!(
                    out,
                    ", DXVA H.264 NV12 {}, HEVC Main NV12 {}",
                    if has(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT) { "yes" } else { "no" },
                    if has(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN) { "yes" } else { "no" }
                );
            }
            Err(_) => {
                let _ = writeln!(out, ", no video decode interface");
            }
        }
    }
    let pref = gpu::pref();
    let _ = writeln!(out, "  backends (hardware acceleration: {}):", pref.key());
    let present: Vec<u32> = gpu::adapters().iter().map(|a| a.pci_vendor_id).collect();
    for b in gpu::backends() {
        let info = b.info();
        let line = match b.probe() {
            Err(e) => format!("unavailable: {e}"),
            Ok(()) => match info.kind {
                // the driver's own caps, in the shared device; only for a GPU this PC has
                gpu::Kind::Vendor { pci_id } if present.contains(&pci_id) && pref.allows(info.kind) => {
                    match b.report(0, gpu::Job::H264Decode, true) {
                        Ok(r) => r,
                        Err(e) => format!("driver present, decode check failed: {e}"),
                    }
                }
                _ => "available".into(),
            },
        };
        let _ = writeln!(out, "    {}: {line}", info.name);
    }
    for job in [gpu::Job::H264Decode, gpu::Job::HevcDecode] {
        let _ = writeln!(
            out,
            "  {} uses: {}",
            job.name(),
            match gpu::choose(job, pref) {
                Ok(b) => b.info().name.to_string(),
                Err(e) => e,
            }
        );
    }
}

/// One feature row for the report: feature id, row id, label.
pub type ReportRow = (String, String, String);

/// The whole report as text.
pub fn report(rows: &[ReportRow], with_gpu: bool) -> String {
    let (_, _, build) = os_version();
    let mut out = String::new();
    let _ = writeln!(out, "Tetherly {} compatibility report", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "OS: {}", os_name());
    let _ = writeln!(out, "Baseline: {BASELINE_NAME}; the exe starts from build {START_BUILD}");
    if build != 0 && build < BASELINE_BUILD {
        let _ = writeln!(out, "This PC is older than the baseline: some features below are unavailable.");
    }
    let _ = writeln!(out, "\nFeatures");
    for (feature, row, label) in rows {
        let state = match (unavailable_reason(feature, row), row_notice(row)) {
            (Some(why), _) => why,
            (None, Some(n)) => format!("available. {n}"),
            (None, None) => "available".into(),
        };
        let _ = writeln!(out, "  {label}: {state}");
    }
    let _ = writeln!(out, "\nOptional extras");
    for n in EXTRAS {
        let _ = writeln!(out, "  {}: {}", (n.what)(), if satisfied(n.check) { "yes".to_string() } else { format!("no (needs {})", (n.min)()) });
    }
    if with_gpu {
        gpu_report(&mut out);
    }
    out
}

pub fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("logs").join("compatibility.log")
}

/// Writes the report off the UI path, after the warm start has had its turn at the GPU.
pub fn spawn_report(rows: Vec<ReportRow>) {
    let _ = std::thread::Builder::new().name("compat-report".into()).spawn(move || {
        crate::tuning::host_background_thread(tetherly_windows::cpu::Role::General);
        std::thread::sleep(std::time::Duration::from_secs(5));
        crate::win::pin_com_mta();
        let text = report(&rows, true);
        let p = log_path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&p, text);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_need_names_a_minimum_and_this_pc_is_reported() {
        for id in ["notifications", "remote-control", "bluetooth-speaker"] {
            assert!(!needs(id).is_empty(), "{id}");
        }
        for n in ["notifications", "remote-control", "bluetooth-speaker"].iter().flat_map(|id| needs(id)).chain(EXTRAS) {
            assert!((n.min)().starts_with("Windows 1"), "{}: {}", (n.what)(), (n.min)());
        }
        assert!(os_version().2 >= START_BUILD, "this test machine runs an older build than the exe supports");
        let r = report(&[("clipboard".into(), "clipboard".into(), "Clipboard sync".into())], false);
        assert!(r.contains("Clipboard sync: available"), "{r}");
    }

    #[test]
    fn older_windows_gets_the_fallbacks_not_an_unavailable_row() {
        // these run on any Windows 10: fallbacks, not hard needs
        for id in ["camera", "microphone", "phone-calls", "phone", "device-status"] {
            assert!(needs(id).is_empty(), "{id}");
        }
        // no build-number or contract gate for the bridge: probes only
        assert!(needs("notifications").iter().all(|n| !matches!(n.check, Check::Build(_))));
        assert_eq!(unavailable_reason("camera", "camera"), None);
        assert_eq!(unavailable_reason("device-status", "device-status"), None);
        assert_eq!(unavailable_reason("phone-calls", "phone"), None);
        // the camera notice shows exactly when the MF virtual camera is missing
        assert_eq!(row_notice("camera").is_some(), !mf_virtual_camera_present());
        assert_eq!(row_notice("microphone").is_some(), os_version().2 < 18362);
        for n in [row_notice("camera"), row_notice("microphone")].into_iter().flatten() {
            assert!(!n.contains('\u{2013}') && !n.contains('\u{2014}'), "{n}");
        }
        // this PC (1703 or later) can open a GATT session one way or the other
        assert!(satisfied(GATT_SESSION_OPEN.check));
    }

    #[test]
    fn a_missing_api_is_explained_not_failed() {
        assert!(!export_present("kernel32.dll", "NoSuchFunctionTetherly"));
        assert!(!type_present("Windows.NoSuch.Type"));
        assert!(export_present("kernel32.dll", "GetTickCount64"));
        assert!(type_present("Windows.Foundation.Uri"));
    }

    /// Read-only report of this PC, GPU included. Run with `--ignored --nocapture`.
    #[test]
    #[ignore = "prints this PC's report; probes the GPUs"]
    fn print_report() {
        let rows: Vec<ReportRow> = crate::features::registry()
            .iter()
            .flat_map(|f| {
                let s = f.spec();
                s.rows().into_iter().map(move |v| (s.id.to_string(), v.id.to_string(), v.label.to_string()))
            })
            .collect();
        println!("{}", report(&rows, true));
    }
}
