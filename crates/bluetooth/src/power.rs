//! The PC radio's "Allow the computer to turn off this device to save power" (Device Manager,
//! Power Management tab), turned off so Windows does not power the radio down under a live link.
//!
//! The checkbox is WMI `root\wmi` `MSPower_DeviceEnable.Enable` for the device (persisted by
//! Windows). Without WMI, the USB stack's idle power-down values under the device's
//! `Device Parameters` stand in, and only those already there are written. Read first; written
//! only when on; never the BTHPORT keys, never a radio toggle or adapter restart (the change
//! applies at the next power transition). Writing needs admin.

/// The checkbox as found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    On,
    Off,
    /// Not exposed for this device.
    Missing,
}

/// What to do about one radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Write,
    Nothing,
    Skip,
}

pub fn decide(s: Setting) -> Plan {
    match s {
        Setting::On => Plan::Write,
        Setting::Off => Plan::Nothing,
        Setting::Missing => Plan::Skip,
    }
}

/// The USB stack's idle power-down values the fallback reads and writes.
pub const REG_VALUES: [&str; 3] = ["SelectiveSuspendEnabled", "EnhancedPowerManagementEnabled", "AllowIdleIrpInD3"];

/// Pure: the fallback's reading of [`REG_VALUES`] (`None`: absent). Any present one on: on.
pub fn reg_setting(values: &[Option<u32>]) -> Setting {
    let present: Vec<u32> = values.iter().flatten().copied().collect();
    if present.is_empty() {
        Setting::Missing
    } else if present.iter().any(|v| *v != 0) {
        Setting::On
    } else {
        Setting::Off
    }
}

/// Pure: the radio itself among the Bluetooth class's devnodes: on a hardware bus (USB, PCI,
/// ACPI, SDIO, UART...), not one of the stack's own children (BTH*, profile and LE devices,
/// software devices).
pub fn is_radio(instance_id: &str) -> bool {
    let bus = instance_id.split('\\').next().unwrap_or("").to_ascii_uppercase();
    !(bus.is_empty() || bus.starts_with("BTH") || bus.starts_with('{') || matches!(bus.as_str(), "SWD" | "ROOT" | "SW"))
        && instance_id.contains('\\')
}

/// Pure: WMI's `InstanceName` for a device is its instance id plus `_<n>`.
pub fn wmi_matches(instance_name: &str, instance_id: &str) -> bool {
    let (n, id) = (instance_name.to_ascii_uppercase(), instance_id.to_ascii_uppercase());
    n.strip_prefix(&id)
        .and_then(|rest| rest.strip_prefix('_'))
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Where a radio's setting was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Wmi,
    Registry,
}

#[derive(Debug, Clone)]
pub struct Radio {
    pub instance_id: String,
    pub source: Source,
    pub setting: Setting,
}

#[cfg(windows)]
mod sys {
    use super::*;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_PRESENT, GUID_DEVCLASS_BLUETOOTH, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
    };
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, EOAC_NONE,
        RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SAM_FLAGS, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW,
    };
    use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
    use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VariantClear};
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::System::Wmi::{
        IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
        WBEM_FLAG_UPDATE_ONLY, WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE, WbemLocator,
    };
    use windows::core::{BSTR, HSTRING, PCWSTR};

    /// Instance ids of the present Bluetooth radios.
    pub fn radio_ids() -> Vec<String> {
        let mut out = Vec::new();
        unsafe {
            let Ok(set) = SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_BLUETOOTH), PCWSTR::null(), None, DIGCF_PRESENT) else {
                return out;
            };
            let mut d = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            let mut i = 0;
            while SetupDiEnumDeviceInfo(set, i, &mut d).is_ok() {
                i += 1;
                let mut buf = [0u16; 512];
                if SetupDiGetDeviceInstanceIdW(set, &d, Some(&mut buf), None).is_err() {
                    continue;
                }
                let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
                let id = String::from_utf16_lossy(&buf[..n]);
                if is_radio(&id) {
                    out.push(id);
                }
            }
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
        out
    }

    /// COM for this thread only (MTA), undone on drop.
    struct Com(bool);
    impl Com {
        fn new() -> Com {
            Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
        }
    }
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn services() -> windows::core::Result<IWbemServices> {
        unsafe {
            let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
            let svc = loc.ConnectServer(&BSTR::from("ROOT\\WMI"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None)?;
            CoSetProxyBlanket(&svc, RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE, PCWSTR::null(), RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE)?;
            Ok(svc)
        }
    }

    /// Every `MSPower_DeviceEnable` instance: name, Enable, the object (for a write).
    fn wmi_rows(svc: &IWbemServices) -> windows::core::Result<Vec<(String, Option<bool>, IWbemClassObject)>> {
        let mut out = Vec::new();
        unsafe {
            let it: IEnumWbemClassObject = svc.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT * FROM MSPower_DeviceEnable"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )?;
            loop {
                let mut row = [None];
                let mut got = 0u32;
                let hr = it.Next(WBEM_INFINITE, &mut row, &mut got);
                if hr.is_err() {
                    return Err(hr.into());
                }
                let Some(obj) = row[0].take().filter(|_| got == 1) else { break };
                let mut name = VARIANT::default();
                let mut en = VARIANT::default();
                let _ = obj.Get(&HSTRING::from("InstanceName"), 0, &mut name, None, None);
                let _ = obj.Get(&HSTRING::from("Enable"), 0, &mut en, None, None);
                out.push((variant_str(&name), variant_bool(&en), obj));
                let _ = VariantClear(&mut name);
                let _ = VariantClear(&mut en);
            }
        }
        Ok(out)
    }

    // read by hand: the crate's VARIANT conversions import propsys.dll, which the start-build
    // import check does not allow
    fn variant_str(v: &VARIANT) -> String {
        unsafe {
            let inner = &v.Anonymous.Anonymous;
            if inner.vt == VT_BSTR { inner.Anonymous.bstrVal.to_string() } else { String::new() }
        }
    }

    fn variant_bool(v: &VARIANT) -> Option<bool> {
        unsafe {
            let inner = &v.Anonymous.Anonymous;
            (inner.vt == VT_BOOL).then(|| inner.Anonymous.boolVal.0 != 0)
        }
    }

    fn variant_false() -> VARIANT {
        let mut v = VARIANT::default();
        unsafe {
            let inner = &mut *v.Anonymous.Anonymous;
            inner.vt = VT_BOOL;
            inner.Anonymous.boolVal = VARIANT_BOOL(0);
        }
        v
    }

    fn params_path(id: &str) -> HSTRING {
        HSTRING::from(format!("SYSTEM\\CurrentControlSet\\Enum\\{id}\\Device Parameters"))
    }

    fn open(id: &str, sam: REG_SAM_FLAGS) -> Option<HKEY> {
        let mut k = HKEY::default();
        (unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &params_path(id), None, sam, &mut k) } == ERROR_SUCCESS).then_some(k)
    }

    fn reg_values(id: &str) -> Vec<Option<u32>> {
        let Some(k) = open(id, KEY_QUERY_VALUE) else { return vec![None; REG_VALUES.len()] };
        let v = REG_VALUES
            .iter()
            .map(|name| {
                let mut data = 0u32;
                let mut len = 4u32;
                let mut ty = Default::default();
                let r = unsafe {
                    RegQueryValueExW(k, &HSTRING::from(*name), None, Some(&mut ty), Some(&mut data as *mut u32 as *mut u8), Some(&mut len))
                };
                (r == ERROR_SUCCESS && ty == REG_DWORD && len == 4).then_some(data)
            })
            .collect();
        unsafe {
            let _ = RegCloseKey(k);
        }
        v
    }

    /// Reads every radio's setting: WMI, or the registry values when WMI does not answer.
    pub fn read() -> Vec<Radio> {
        let ids = radio_ids();
        if ids.is_empty() {
            return Vec::new();
        }
        let _com = Com::new();
        let rows = services().and_then(|s| wmi_rows(&s));
        ids.into_iter()
            .map(|id| match &rows {
                Ok(rows) => {
                    let setting = match rows.iter().find(|(n, _, _)| wmi_matches(n, &id)).map(|(_, e, _)| *e) {
                        Some(Some(true)) => Setting::On,
                        Some(Some(false)) => Setting::Off,
                        _ => Setting::Missing,
                    };
                    Radio { instance_id: id, source: Source::Wmi, setting }
                }
                Err(_) => Radio { setting: reg_setting(&reg_values(&id)), instance_id: id, source: Source::Registry },
            })
            .collect()
    }

    /// Writes off where [`read`] found it on; each line goes to `log`. Elevated only.
    pub fn apply(log: &dyn Fn(&str)) {
        let ids = radio_ids();
        if ids.is_empty() {
            log("no Bluetooth radio found: nothing to change");
            return;
        }
        let _com = Com::new();
        let svc = services();
        let rows = svc.as_ref().map_err(|e| e.clone()).and_then(wmi_rows);
        for id in ids {
            match (&svc, &rows) {
                (Ok(svc), Ok(rows)) => {
                    let row = rows.iter().find(|(n, _, _)| wmi_matches(n, &id));
                    let before = match row.map(|(_, e, _)| *e) {
                        Some(Some(true)) => Setting::On,
                        Some(Some(false)) => Setting::Off,
                        _ => Setting::Missing,
                    };
                    log(&format!("{id}: power saving {before:?} (WMI)"));
                    if decide(before) != Plan::Write {
                        continue;
                    }
                    let Some((_, _, obj)) = row else { continue };
                    let r = unsafe {
                        obj.Put(&HSTRING::from("Enable"), 0, &variant_false(), 0)
                            .and_then(|_| svc.PutInstance(obj, WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_UPDATE_ONLY.0), None, None))
                    };
                    match r {
                        Ok(()) => {
                            let after = wmi_rows(svc)
                                .ok()
                                .and_then(|rs| rs.into_iter().find(|(n, _, _)| wmi_matches(n, &id)).and_then(|(_, e, _)| e));
                            log(&format!("{id}: power saving turned off (now Enable={after:?})"));
                        }
                        Err(e) => log(&format!("{id}: left as is, WMI refused the change: {e}")),
                    }
                }
                _ => {
                    let values = reg_values(&id);
                    let before = reg_setting(&values);
                    log(&format!("{id}: power saving {before:?} (Device Parameters {values:?}; WMI not available)"));
                    if decide(before) != Plan::Write {
                        continue;
                    }
                    let Some(k) = open(&id, KEY_QUERY_VALUE | KEY_SET_VALUE) else {
                        log(&format!("{id}: left as is, Device Parameters not writable"));
                        continue;
                    };
                    for (name, v) in REG_VALUES.iter().zip(&values) {
                        // only the values the device already has, and only those on
                        if v.is_some_and(|v| v != 0) {
                            let r = unsafe { RegSetValueExW(k, &HSTRING::from(*name), None, REG_DWORD, Some(&0u32.to_le_bytes())) };
                            log(&format!("{id}: {name} 0 ({})", if r == ERROR_SUCCESS { "written" } else { "refused" }));
                        }
                    }
                    unsafe {
                        let _ = RegCloseKey(k);
                    }
                    log(&format!("{id}: now {:?}", reg_values(&id)));
                }
            }
        }
    }
}

#[cfg(windows)]
pub use sys::{apply, radio_ids, read};

/// Some radio has the checkbox on (unelevated read). A radio whose setting cannot be read counts
/// as not needing it.
#[cfg(windows)]
pub fn needs_change() -> bool {
    read().iter().any(|r| decide(r.setting) == Plan::Write)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_writes_off_does_nothing_missing_skips() {
        assert_eq!(decide(Setting::On), Plan::Write);
        assert_eq!(decide(Setting::Off), Plan::Nothing);
        assert_eq!(decide(Setting::Missing), Plan::Skip);
    }

    #[test]
    fn the_registry_fallback_reads_only_present_values() {
        assert_eq!(reg_setting(&[None, None, None]), Setting::Missing);
        assert_eq!(reg_setting(&[Some(0), None, Some(0)]), Setting::Off);
        assert_eq!(reg_setting(&[None, Some(1), Some(0)]), Setting::On);
    }

    #[test]
    fn only_the_radio_itself() {
        assert!(is_radio(r"USB\VID_8087&PID_0033\5&2D8E3B1C&0&10"));
        assert!(is_radio(r"PCI\VEN_8086&DEV_A0F0&SUBSYS_00748086&REV_20\3&11583659&0&A3"));
        for id in [
            r"BTH\MS_BTHBRB\7&2A0D4D3&0&1",
            r"BTHENUM\{0000110E-0000-1000-8000-00805F9B34FB}_LOCALMFG&0002\8&1C8B2B0&0&ABCDEF012345_C00000000",
            r"BTHLE\DEV_ABCDEF012345\8&1A2B3C&0&ABCDEF012345",
            r"BTHLEDEVICE\{00001800-0000-1000-8000-00805F9B34FB}_DEV_VID&01004C_PID&0000\9&1&0001",
            r"SWD\RADIO\{3DB5895D-CC28-44B3-AD3D-6F01A782B8D2}_ABCDEF012345",
            r"ROOT\BTHENUM\0000",
            "USB",
            "",
        ] {
            assert!(!is_radio(id), "{id}");
        }
    }

    #[test]
    fn wmi_names_are_the_instance_id_and_an_index() {
        let id = r"USB\VID_8087&PID_0033\5&2d8e3b1c&0&10";
        assert!(wmi_matches(r"USB\VID_8087&PID_0033\5&2D8E3B1C&0&10_0", id));
        assert!(wmi_matches(r"usb\vid_8087&pid_0033\5&2d8e3b1c&0&10_12", id));
        assert!(!wmi_matches(r"USB\VID_8087&PID_0033\5&2D8E3B1C&0&100_0", id));
        assert!(!wmi_matches(r"USB\VID_8087&PID_0033\5&2D8E3B1C&0&10", id));
        assert!(!wmi_matches(r"USB\VID_8087&PID_0033\5&2D8E3B1C&0&10_x", id));
    }

    /// Unelevated read on this PC (prints, changes nothing): `cargo test -p bluetooth -- --ignored --nocapture power`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn reads_this_pc_unelevated() {
        for r in read() {
            println!("{} {:?} {:?} -> {:?}", r.instance_id, r.source, r.setting, decide(r.setting));
        }
        println!("needs_change: {}", needs_change());
    }
}
