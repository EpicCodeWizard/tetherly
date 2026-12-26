//! Startup report (OS, CPU, GPU and NVDEC, displays, HAGS, power plan), so every measurement
//! has its machine context.

use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::Win32::System::Registry::*;
use windows::core::{Interface, PCWSTR, w};

fn reg_string(path: PCWSTR, name: PCWSTR) -> String {
    let mut buf = [0u16; 512];
    let mut sz = std::mem::size_of_val(&buf) as u32;
    unsafe {
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            path,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut sz),
        )
        .is_err()
        {
            return String::new();
        }
    }
    String::from_utf16_lossy(&buf)
        .trim_end_matches('\0')
        .to_string()
}

pub fn reg_dword(root: HKEY, path: PCWSTR, name: PCWSTR, def: u32) -> u32 {
    let mut v = 0u32;
    let mut sz = 4u32;
    unsafe {
        if RegGetValueW(
            root,
            path,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut sz),
        )
        .is_err()
        {
            return def;
        }
    }
    v
}

#[cfg(target_arch = "x86")]
use std::arch::x86::__cpuid;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::__cpuid;

fn cpu_name() -> String {
    let mut b = [0u8; 48];
    for i in 0..3u32 {
        let r = __cpuid(0x8000_0002 + i);
        for (k, v) in [r.eax, r.ebx, r.ecx, r.edx].iter().enumerate() {
            b[i as usize * 16 + k * 4..i as usize * 16 + k * 4 + 4]
                .copy_from_slice(&v.to_le_bytes());
        }
    }
    String::from_utf8_lossy(&b)
        .trim_matches(char::from(0))
        .trim()
        .to_string()
}

fn wide(s: &[u16]) -> String {
    String::from_utf16_lossy(s)
        .trim_end_matches('\0')
        .to_string()
}

pub fn display_report() -> String {
    let mut s = String::new();
    unsafe {
        let Ok(f) = CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) else {
            return "DXGI unavailable".into();
        };
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            let d = a.GetDesc1().unwrap_or_default();
            i += 1;
            if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            s += &format!(
                "\n  adapter {}: {} ({} MB VRAM)",
                i - 1,
                wide(&d.Description),
                d.DedicatedVideoMemory >> 20
            );
            let mut k = 0;
            while let Ok(o) = a.EnumOutputs(k) {
                k += 1;
                let od = o.GetDesc().unwrap_or_default();
                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let _ = EnumDisplaySettingsW(
                    PCWSTR(od.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                );
                let mut hdr = "";
                if let Ok(o6) = o.cast::<IDXGIOutput6>() {
                    if let Ok(d1) = o6.GetDesc1() {
                        if d1.ColorSpace == windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                            hdr = ", HDR ON";
                        }
                    }
                }
                let dc = od.DesktopCoordinates;
                s += &format!(
                    "\n    output {}: {}x{} @ {} Hz{}",
                    wide(&od.DeviceName),
                    dc.right - dc.left,
                    dc.bottom - dc.top,
                    dm.dmDisplayFrequency,
                    hdr
                );
            }
        }
    }
    s
}

/// `power_plan`: the active power plan's name; `gpu_decode`: the GPU decoder report (both asked
/// in order).
pub fn system_report(
    power_plan: impl FnOnce() -> Option<String>,
    gpu_decode: impl FnOnce() -> Result<String, String>,
) -> String {
    let cv = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let logical = unsafe { windows::Win32::System::Threading::GetActiveProcessorCount(0xFFFF) };
    let mut s = format!(
        "system: {} build {}.{}, CPU {}, {} logical processors",
        reg_string(cv, w!("ProductName")),
        reg_string(cv, w!("CurrentBuild")),
        reg_dword(HKEY_LOCAL_MACHINE, cv, w!("UBR"), 0),
        cpu_name(),
        logical
    );
    let hags = reg_dword(
        HKEY_LOCAL_MACHINE,
        w!("SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers"),
        w!("HwSchMode"),
        0,
    );
    s += &format!(
        "\nHAGS (hardware-accelerated GPU scheduling): {}",
        match hags {
            2 => "ON",
            1 => "OFF",
            _ => "default",
        }
    );
    if let Some(n) = power_plan() {
        s += &format!("\npower plan: {n}");
    }
    let mut ps = windows::Win32::System::Power::SYSTEM_POWER_STATUS::default();
    if unsafe { windows::Win32::System::Power::GetSystemPowerStatus(&mut ps) }.is_ok() {
        s += if ps.ACLineStatus == 1 {
            " (on AC)"
        } else {
            " (ON BATTERY: expect lower clocks)"
        };
    }
    match gpu_decode() {
        Ok(nv) => s += &format!("\nGPU decode: {nv}"),
        Err(e) => s += &format!("\nGPU decode: unavailable: {e}"),
    }
    s += "\ndisplays:";
    s += &display_report();
    s
}
