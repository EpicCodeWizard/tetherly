//! Read-only system queries: device nodes and their properties (CfgMgr32), the Win32 Bluetooth
//! device record, elevation, whether Phone Link runs, and registry values. The only state change
//! here is the HFP service switch ([`set_service`]), always prompted and restored by the caller.

use crate::util::{hex, Fail, R};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, CM_Locate_DevNodeW,
    CM_DEVNODE_STATUS_FLAGS, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_NONE, CM_LOCATE_DEVNODE_PHANTOM, CM_PROB, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::DEVPROPTYPE;
use windows::Win32::Foundation::DEVPROPKEY;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Device instance IDs, optionally only one enumerator (`BTHENUM`, `BTHLE`, `BTHLEDEVICE`).
pub fn device_ids(enumerator: Option<&str>) -> R<Vec<String>> {
    let filt = enumerator.map(wide);
    let p = filt.as_ref().map(|v| PCWSTR(v.as_ptr())).unwrap_or(PCWSTR::null());
    let flags = if enumerator.is_some() { CM_GETIDLIST_FILTER_ENUMERATOR } else { CM_GETIDLIST_FILTER_NONE };
    unsafe {
        let mut len = 0u32;
        let cr = CM_Get_Device_ID_List_SizeW(&mut len, p, flags);
        if cr != CR_SUCCESS {
            return Err(Fail::new(format!("CONFIGRET 0x{:02X}", cr.0), "CM_Get_Device_ID_List_SizeW"));
        }
        let mut buf = vec![0u16; len as usize + 2];
        let cr = CM_Get_Device_ID_ListW(p, &mut buf, flags);
        if cr != CR_SUCCESS {
            return Err(Fail::new(format!("CONFIGRET 0x{:02X}", cr.0), "CM_Get_Device_ID_ListW"));
        }
        Ok(buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect())
    }
}

/// Instance IDs under `enumerator` whose ID contains every needle (case-insensitive).
pub fn find_ids(enumerator: &str, needles: &[&str]) -> Vec<String> {
    device_ids(Some(enumerator))
        .unwrap_or_default()
        .into_iter()
        .filter(|id| {
            let u = id.to_ascii_uppercase();
            needles.iter().all(|n| u.contains(&n.to_ascii_uppercase()))
        })
        .collect()
}

fn locate(id: &str) -> R<u32> {
    let w = wide(id);
    let mut dn = 0u32;
    let cr = unsafe { CM_Locate_DevNodeW(&mut dn, PCWSTR(w.as_ptr()), CM_LOCATE_DEVNODE_PHANTOM) };
    if cr != CR_SUCCESS {
        return Err(Fail::new(format!("CONFIGRET 0x{:02X}", cr.0), format!("CM_Locate_DevNodeW {id}")));
    }
    Ok(dn)
}

pub fn configret_name(c: u32) -> &'static str {
    match c {
        0x00 => "CR_SUCCESS",
        0x0D => "CR_NO_SUCH_DEVNODE",
        0x1A => "CR_BUFFER_SMALL",
        0x25 => "CR_NO_SUCH_VALUE",
        0x26 => "CR_WRONG_TYPE",
        0x33 => "CR_ACCESS_DENIED",
        _ => "",
    }
}

/// A device property as text, decoded by its DEVPROPTYPE.
pub fn prop(id: &str, key: &DEVPROPKEY) -> R<String> {
    let dn = locate(id)?;
    unsafe {
        let mut t = DEVPROPTYPE(0);
        let mut size = 0u32;
        let _ = CM_Get_DevNode_PropertyW(dn, key, &mut t, None, &mut size, 0);
        if size == 0 {
            let cr = CM_Get_DevNode_PropertyW(dn, key, &mut t, None, &mut size, 0);
            return Err(Fail::new(format!("CONFIGRET 0x{:02X} {}", cr.0, configret_name(cr.0)), "property absent"));
        }
        let mut buf = vec![0u8; size as usize];
        let cr = CM_Get_DevNode_PropertyW(dn, key, &mut t, Some(buf.as_mut_ptr()), &mut size, 0);
        if cr != CR_SUCCESS {
            return Err(Fail::new(format!("CONFIGRET 0x{:02X} {}", cr.0, configret_name(cr.0)), "CM_Get_DevNode_PropertyW"));
        }
        buf.truncate(size as usize);
        Ok(prop_text(t.0, &buf))
    }
}

/// DEVPROPTYPE decoding (pure).
pub fn prop_text(t: u32, b: &[u8]) -> String {
    let u16s = || -> Vec<u16> { b.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect() };
    match t {
        3 => format!("byte {}", b.first().copied().unwrap_or(0)),
        5 => format!("uint16 {}", u16::from_le_bytes([b[0], b[1]])),
        7 => {
            let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            format!("uint32 {v} (0x{v:X})")
        }
        9 => {
            let v = u64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8]));
            format!("uint64 {v} (0x{v:012X})")
        }
        13 if b.len() >= 16 => {
            let g = GUID::from_values(
                u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                u16::from_le_bytes([b[4], b[5]]),
                u16::from_le_bytes([b[6], b[7]]),
                b[8..16].try_into().unwrap_or([0; 8]),
            );
            format!("guid {{{g:?}}}")
        }
        16 => {
            let v = u64::from_le_bytes(b[..8].try_into().unwrap_or([0; 8]));
            format!("filetime {v} ({})", filetime_text(v))
        }
        17 => format!("bool {}", b.first().copied().unwrap_or(0) != 0),
        18 => format!("string {:?}", String::from_utf16_lossy(&u16s()).trim_end_matches('\0')),
        0x2012 => {
            let s = String::from_utf16_lossy(&u16s());
            format!("strings {:?}", s.split('\0').filter(|x| !x.is_empty()).collect::<Vec<_>>())
        }
        0x1003 => format!("binary {}", hex(b)),
        _ => format!("type 0x{t:X} {}", hex(b)),
    }
}

/// FILETIME (100 ns since 1601, UTC) as `YYYY-MM-DD hh:mm:ss UTC`.
pub fn filetime_text(ft: u64) -> String {
    if ft == 0 {
        return "never".into();
    }
    let secs = (ft / 10_000_000) as i64 - 11_644_473_600;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Howard Hinnant's civil_from_days.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (status flags, problem code) of a device node.
pub fn devnode_status(id: &str) -> R<(u32, u32)> {
    let dn = locate(id)?;
    let mut st = CM_DEVNODE_STATUS_FLAGS(0);
    let mut prob = CM_PROB(0);
    let cr = unsafe { CM_Get_DevNode_Status(&mut st, &mut prob, dn, 0) };
    if cr != CR_SUCCESS {
        return Err(Fail::new(format!("CONFIGRET 0x{:02X} {}", cr.0, configret_name(cr.0)), "CM_Get_DevNode_Status (not present?)"));
    }
    Ok((st.0, prob.0))
}

pub fn devpkey(fmtid: u128, pid: u32) -> DEVPROPKEY {
    DEVPROPKEY { fmtid: GUID::from_u128(fmtid), pid }
}

/// Every property worth printing for a Bluetooth device node, as (name, value or error).
pub fn node_props(id: &str) -> Vec<(String, String)> {
    use windows::Wdk::Devices::Bluetooth as b;
    use windows::Win32::Devices::Properties as p;
    let keys: Vec<(&str, DEVPROPKEY)> = vec![
        ("FriendlyName", p::DEVPKEY_Device_FriendlyName),
        ("DeviceDesc", p::DEVPKEY_Device_DeviceDesc),
        ("BusReportedDeviceDesc", p::DEVPKEY_Device_BusReportedDeviceDesc),
        ("Service", p::DEVPKEY_Device_Service),
        ("DriverVersion", p::DEVPKEY_Device_DriverVersion),
        ("DriverInfPath", p::DEVPKEY_Device_DriverInfPath),
        ("HardwareIds", p::DEVPKEY_Device_HardwareIds),
        ("ContainerId", p::DEVPKEY_Device_ContainerId),
        ("IsPresent", p::DEVPKEY_Device_IsPresent),
        ("LastArrivalDate", p::DEVPKEY_Device_LastArrivalDate),
        ("LastRemovalDate", p::DEVPKEY_Device_LastRemovalDate),
        ("Bluetooth_DeviceAddress", b::DEVPKEY_Bluetooth_DeviceAddress),
        ("Bluetooth_ServiceGUID", b::DEVPKEY_Bluetooth_ServiceGUID),
        ("Bluetooth_ClassOfDevice", b::DEVPKEY_Bluetooth_ClassOfDevice),
        ("Bluetooth_ClassOfDevice_Deprecated", b::DEVPKEY_Bluetooth_ClassOfDevice_Deprecated),
        ("Bluetooth_DeviceFlags", b::DEVPKEY_Bluetooth_DeviceFlags),
        ("Bluetooth_DeviceManufacturer", b::DEVPKEY_Bluetooth_DeviceManufacturer),
        ("Bluetooth_DeviceModelNumber", b::DEVPKEY_Bluetooth_DeviceModelNumber),
        ("Bluetooth_DeviceVID", b::DEVPKEY_Bluetooth_DeviceVID),
        ("Bluetooth_DevicePID", b::DEVPKEY_Bluetooth_DevicePID),
        ("Bluetooth_DeviceProductVersion", b::DEVPKEY_Bluetooth_DeviceProductVersion),
        ("Bluetooth_DeviceVIDSource", b::DEVPKEY_Bluetooth_DeviceVIDSource),
        ("Bluetooth_LastConnectedTime", b::DEVPKEY_Bluetooth_LastConnectedTime),
        ("Bluetooth_LastSeenTime", b::DEVPKEY_Bluetooth_LastSeenTime),
        ("Battery percentage {104EA319-...} 2", devpkey(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5, 2)),
    ];
    keys.into_iter().map(|(n, k)| (n.to_string(), prop(id, &k).unwrap_or_else(|f| format!("absent ({})", f.code)))).collect()
}

pub fn is_admin() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

/// Running processes whose image name contains `needle` (case-insensitive).
pub fn processes_matching(needle: &str) -> Vec<String> {
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = String::from_utf16_lossy(&e.szExeFile).trim_end_matches('\0').to_string();
                if n.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()) {
                    out.push(format!("{n} (pid {})", e.th32ProcessID));
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
    }
    out
}

pub fn phone_link_text() -> String {
    let p = processes_matching("PhoneExperienceHost");
    if p.is_empty() {
        "Phone Link is not running".into()
    } else {
        format!("Phone Link is running ({}); it may hold MAP, PBAP or HFP. Consider closing it.", p.join(", "))
    }
}

/// HKLM DWORD value.
pub fn reg_dword(path: &str, name: &str) -> R<u32> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    let p = wide(path);
    let n = wide(name);
    let mut v = 0u32;
    let mut sz = 4u32;
    let rc = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut sz))
    };
    if rc.0 != 0 {
        return Err(Fail::new(format!("WIN32 {}", rc.0), format!("RegGetValueW HKLM\\{path}\\{name}")));
    }
    Ok(v)
}

/// The Win32 Bluetooth record for an address (`BluetoothGetDeviceInfo`).
pub struct Win32Info {
    pub cod: u32,
    pub connected: bool,
    pub remembered: bool,
    pub authenticated: bool,
    pub last_seen: String,
    pub last_used: String,
    pub name: String,
}

fn systime(st: &windows::Win32::Foundation::SYSTEMTIME) -> String {
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC", st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond)
}

fn device_info_struct(addr: u64) -> windows::Win32::Devices::Bluetooth::BLUETOOTH_DEVICE_INFO {
    use windows::Win32::Devices::Bluetooth::{BLUETOOTH_ADDRESS, BLUETOOTH_ADDRESS_0, BLUETOOTH_DEVICE_INFO};
    BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        Address: BLUETOOTH_ADDRESS { Anonymous: BLUETOOTH_ADDRESS_0 { ullLong: addr } },
        ..Default::default()
    }
}

/// First radio handle (closed by the caller with CloseHandle).
fn first_radio() -> R<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Devices::Bluetooth::{BluetoothFindFirstRadio, BluetoothFindRadioClose, BLUETOOTH_FIND_RADIO_PARAMS};
    let p = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
    let mut h = windows::Win32::Foundation::HANDLE::default();
    unsafe {
        let f = BluetoothFindFirstRadio(&p, &mut h).map_err(|e| Fail::hr_ctx("BluetoothFindFirstRadio", &e))?;
        let _ = BluetoothFindRadioClose(f);
    }
    Ok(h)
}

pub fn win32_device(addr: u64) -> R<Win32Info> {
    use windows::Win32::Devices::Bluetooth::BluetoothGetDeviceInfo;
    let radio = first_radio()?;
    let mut info = device_info_struct(addr);
    let rc = unsafe { BluetoothGetDeviceInfo(Some(radio), &mut info) };
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(radio);
    }
    if rc != 0 {
        return Err(Fail::new(format!("WIN32 {rc}"), "BluetoothGetDeviceInfo (1168 not found, 1306 revision mismatch)"));
    }
    Ok(Win32Info {
        cod: info.ulClassofDevice,
        connected: info.fConnected.as_bool(),
        remembered: info.fRemembered.as_bool(),
        authenticated: info.fAuthenticated.as_bool(),
        last_seen: systime(&info.stLastSeen),
        last_used: systime(&info.stLastUsed),
        name: String::from_utf16_lossy(&info.szName).trim_end_matches('\0').to_string(),
    })
}

/// `BluetoothSetServiceState` for a remote service GUID (enable or disable). Returns the raw
/// Win32 code (0 success; 87 bad flags; 1060 service does not exist; 5 access denied;
/// E_INVALIDARG when already in that state).
pub fn set_service(addr: u64, service: u128, enable: bool) -> R<u32> {
    use windows::Win32::Devices::Bluetooth::{BluetoothSetServiceState, BLUETOOTH_SERVICE_DISABLE, BLUETOOTH_SERVICE_ENABLE};
    let radio = first_radio()?;
    let info = device_info_struct(addr);
    let g = GUID::from_u128(service);
    let rc = unsafe { BluetoothSetServiceState(Some(radio), &info, &g, if enable { BLUETOOTH_SERVICE_ENABLE } else { BLUETOOTH_SERVICE_DISABLE }) };
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(radio);
    }
    Ok(rc)
}

pub fn win32_code_name(c: u32) -> &'static str {
    match c {
        0 => "ERROR_SUCCESS",
        5 => "ERROR_ACCESS_DENIED",
        87 => "ERROR_INVALID_PARAMETER",
        1060 => "ERROR_SERVICE_DOES_NOT_EXIST",
        1168 => "ERROR_NOT_FOUND",
        0x80070057 => "E_INVALIDARG (already in that state)",
        _ => "",
    }
}

/// Local time `YYYYMMDD-HHMMSS` for the output folder.
pub fn local_stamp() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond)
}

/// Windows version from the registry (CurrentBuild, UBR, DisplayVersion).
pub fn windows_version() -> String {
    let build = reg_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuild").unwrap_or_default();
    let disp = reg_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "DisplayVersion").unwrap_or_default();
    let ubr = reg_dword(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "UBR").map(|v| v.to_string()).unwrap_or_default();
    format!("build {build}.{ubr} ({disp})")
}

pub fn reg_string(path: &str, name: &str) -> R<String> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let p = wide(path);
    let n = wide(name);
    let mut buf = vec![0u16; 512];
    let mut sz = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut sz))
    };
    if rc.0 != 0 {
        return Err(Fail::new(format!("WIN32 {}", rc.0), "RegGetValueW"));
    }
    buf.truncate(sz as usize / 2);
    Ok(String::from_utf16_lossy(&buf).trim_end_matches('\0').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_property_types() {
        assert_eq!(prop_text(7, &76u32.to_le_bytes()), "uint32 76 (0x4C)");
        let s: Vec<u8> = "iPhone\0".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(prop_text(18, &s), "string \"iPhone\"");
        let l: Vec<u8> = "a\0b\0\0".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(prop_text(0x2012, &l), "strings [\"a\", \"b\"]");
        assert_eq!(prop_text(17, &[0xFF]), "bool true");
    }

    #[test]
    fn filetimes() {
        // 2026-12-13 00:00:00 UTC
        let secs: u64 = 1_797_120_000 + 11_644_473_600;
        assert_eq!(filetime_text(secs * 10_000_000), "2026-12-13 00:00:00 UTC");
        assert_eq!(filetime_text(0), "never");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
}
