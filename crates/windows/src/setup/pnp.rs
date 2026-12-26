//! Plug and Play through SetupAPI and the configuration manager: list devices with their
//! service, name, filters and driver INF; read a device's status; disable or enable a device the
//! way Device Manager does; clear its filter values; rescan. What `Get-PnpDevice`,
//! `Disable-PnpDevice`, `Enable-PnpDevice` and `pnputil /scan-devices` did, without PowerShell.

use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::{DEVPKEY_Device_DriverInfPath, DEVPROPTYPE};
use windows::core::PCWSTR;

use super::sys::{from_wide, wide};

/// One device as `Get-PnpDevice` shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub instance_id: String,
    /// The function driver's service (`DEVPKEY_Device_Service`).
    pub service: String,
    /// Friendly name, else the device description.
    pub name: String,
    pub upper_filters: Vec<String>,
    pub lower_filters: Vec<String>,
    /// `oemN.inf` or an in-box INF name.
    pub driver_inf: String,
    /// CONFIGFLAG_DISABLED is set (disabled in Device Manager).
    pub disabled: bool,
}

impl Device {
    pub fn filters(&self) -> Vec<String> {
        self.upper_filters.iter().chain(&self.lower_filters).cloned().collect()
    }
}

/// Where a device stands now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub present: bool,
    pub started: bool,
    /// 0 when none.
    pub problem: u32,
}

impl Status {
    /// `Get-PnpDevice` would say Status OK.
    pub fn ok(&self) -> bool {
        self.present && self.started && self.problem == 0
    }
}

struct Set(HDEVINFO);
impl Drop for Set {
    fn drop(&mut self) {
        // SAFETY: a list we created, destroyed once.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn open(enumerator: Option<&str>, present_only: bool) -> Result<Set, String> {
    let mut flags = DIGCF_ALLCLASSES;
    if present_only {
        flags |= DIGCF_PRESENT;
    }
    let e = enumerator.map(wide);
    let ep = e.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
    // SAFETY: the enumerator string outlives the call.
    unsafe { SetupDiGetClassDevsW(None, ep, None, flags) }
        .map(Set)
        .map_err(|e| format!("cannot list devices: {e}"))
}

fn reg_prop(set: &Set, d: &SP_DEVINFO_DATA, p: SETUP_DI_REGISTRY_PROPERTY) -> Option<Vec<u16>> {
    let mut need = 0u32;
    // SAFETY: size query, then a buffer of that size.
    unsafe {
        let _ = SetupDiGetDeviceRegistryPropertyW(set.0, d, p, None, None, Some(&mut need));
        if need == 0 {
            return None;
        }
        let mut buf = vec![0u8; need as usize + 2];
        SetupDiGetDeviceRegistryPropertyW(set.0, d, p, None, Some(&mut buf), Some(&mut need)).ok()?;
        Some(buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
    }
}

fn reg_string(set: &Set, d: &SP_DEVINFO_DATA, p: SETUP_DI_REGISTRY_PROPERTY) -> String {
    reg_prop(set, d, p).map(|w| from_wide(&w)).unwrap_or_default()
}

fn reg_multi(set: &Set, d: &SP_DEVINFO_DATA, p: SETUP_DI_REGISTRY_PROPERTY) -> Vec<String> {
    reg_prop(set, d, p)
        .map(|w| {
            w.split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(String::from_utf16_lossy)
                .collect()
        })
        .unwrap_or_default()
}

fn driver_inf(set: &Set, d: &SP_DEVINFO_DATA) -> String {
    let mut ty = DEVPROPTYPE::default();
    let mut buf = [0u8; 520];
    let mut need = 0u32;
    // SAFETY: a fixed buffer large enough for an INF file name.
    let ok = unsafe {
        SetupDiGetDevicePropertyW(set.0, d, &DEVPKEY_Device_DriverInfPath, &mut ty, Some(&mut buf), Some(&mut need), 0)
    }
    .is_ok();
    if !ok {
        return String::new();
    }
    let w: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    from_wide(&w)
}

fn instance_id(set: &Set, d: &SP_DEVINFO_DATA) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: a fixed buffer of MAX_DEVICE_ID_LEN.
    if unsafe { SetupDiGetDeviceInstanceIdW(set.0, d, Some(&mut buf), None) }.is_ok() {
        from_wide(&buf)
    } else {
        String::new()
    }
}

fn walk<T>(set: &Set, mut f: impl FnMut(&mut SP_DEVINFO_DATA) -> Option<T>) -> Option<T> {
    let mut i = 0;
    loop {
        let mut d = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: `d` is sized.
        if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut d) }.is_err() {
            return None;
        }
        if let Some(t) = f(&mut d) {
            return Some(t);
        }
        i += 1;
    }
}

fn describe(set: &Set, d: &SP_DEVINFO_DATA) -> Device {
    let name = reg_string(set, d, SPDRP_FRIENDLYNAME);
    let flags = reg_prop(set, d, SPDRP_CONFIGFLAGS).and_then(|w| w.first().copied()).unwrap_or(0);
    Device {
        instance_id: instance_id(set, d),
        service: reg_string(set, d, SPDRP_SERVICE),
        name: if name.is_empty() { reg_string(set, d, SPDRP_DEVICEDESC) } else { name },
        upper_filters: reg_multi(set, d, SPDRP_UPPERFILTERS),
        lower_filters: reg_multi(set, d, SPDRP_LOWERFILTERS),
        driver_inf: driver_inf(set, d),
        disabled: flags & 1 != 0,
    }
}

/// Every device (only present ones with `present_only`), optionally under one enumerator
/// (`USB`, `BTHENUM`, ...).
pub fn devices(enumerator: Option<&str>, present_only: bool) -> Result<Vec<Device>, String> {
    let set = open(enumerator, present_only)?;
    let mut out = Vec::new();
    walk::<()>(&set, |d| {
        out.push(describe(&set, d));
        None
    });
    Ok(out)
}

/// One device by instance id (any case), present or not.
pub fn device(instance_id: &str) -> Option<Device> {
    let enumerator = instance_id.split('\\').next();
    let set = open(enumerator, false).ok()?;
    walk(&set, |d| {
        instance_id
            .eq_ignore_ascii_case(&self::instance_id(&set, d))
            .then(|| describe(&set, d))
    })
}

/// Present, started, problem code.
pub fn status(instance_id: &str) -> Status {
    let w = wide(instance_id);
    let mut dn = 0u32;
    // SAFETY: out pointers are valid; the id string outlives the call.
    unsafe {
        if CM_Locate_DevNodeW(&mut dn, PCWSTR(w.as_ptr()), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return Status::default();
        }
        let mut st = CM_DEVNODE_STATUS_FLAGS(0);
        let mut prob = CM_PROB(0);
        if CM_Get_DevNode_Status(&mut st, &mut prob, dn, 0) != CR_SUCCESS {
            return Status { present: true, ..Status::default() };
        }
        Status {
            present: true,
            started: st.0 & DN_STARTED.0 != 0,
            problem: if st.0 & DN_HAS_PROBLEM.0 != 0 { prob.0 } else { 0 },
        }
    }
}

/// Waits up to `ms` for the device to be present with no problem (Status OK).
pub fn wait_ok(instance_id: &str, ms: u64, step_ms: u64) -> bool {
    let tries = (ms / step_ms.max(1)).max(1);
    for _ in 0..tries {
        if status(instance_id).ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
    }
    status(instance_id).ok()
}

fn change_state(instance_id: &str, state: SETUP_DI_STATE_CHANGE) -> Result<(), String> {
    let enumerator = instance_id.split('\\').next();
    let set = open(enumerator, false)?;
    let r = walk(&set, |d| {
        if !instance_id.eq_ignore_ascii_case(&self::instance_id(&set, d)) {
            return None;
        }
        let p = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: state,
            Scope: DICS_FLAG_GLOBAL,
            HwProfile: 0,
        };
        // SAFETY: `p` starts with its class-install header, as SetupAPI expects.
        Some(unsafe {
            SetupDiSetClassInstallParamsW(
                set.0,
                Some(d),
                Some(&p.ClassInstallHeader),
                std::mem::size_of::<SP_PROPCHANGE_PARAMS>() as u32,
            )
            .and_then(|()| SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(d)))
            .map_err(|e| format!("{instance_id}: {e}"))
        })
    });
    r.unwrap_or_else(|| Err(format!("device not found: {instance_id}")))
}

/// Disables the device (kept across restarts), like Device Manager. Admin.
pub fn disable(instance_id: &str) -> Result<(), String> {
    change_state(instance_id, DICS_DISABLE)
}

/// Enables it again. Admin.
pub fn enable(instance_id: &str) -> Result<(), String> {
    change_state(instance_id, DICS_ENABLE)
}

/// Deletes the device's UpperFilters and/or LowerFilters value. Registry only: it takes effect the
/// next time the device starts. Looks at every USB device, not only present ones, because the
/// phone can be re-enumerating. Admin.
pub fn clear_filters(instance_id: &str, upper: bool, lower: bool) -> Result<(), String> {
    let enumerator = instance_id.split('\\').next();
    let set = open(enumerator, false)?;
    let r = walk(&set, |d| {
        if !instance_id.eq_ignore_ascii_case(&self::instance_id(&set, d)) {
            return None;
        }
        // SAFETY: a None buffer deletes the value.
        Some(unsafe {
            if upper {
                if let Err(e) = SetupDiSetDeviceRegistryPropertyW(set.0, d, SPDRP_UPPERFILTERS, None) {
                    return Some(Err(format!("clearing UpperFilters failed: {e}")));
                }
            }
            if lower {
                if let Err(e) = SetupDiSetDeviceRegistryPropertyW(set.0, d, SPDRP_LOWERFILTERS, None) {
                    return Some(Err(format!("clearing LowerFilters failed: {e}")));
                }
            }
            Ok(())
        })
    });
    r.unwrap_or_else(|| Err(format!("device not found: {instance_id}")))
}

/// Rescans for hardware changes from the root (`pnputil /scan-devices`).
pub fn rescan() -> Result<(), String> {
    let mut dn = 0u32;
    // SAFETY: a null id locates the root devnode.
    unsafe {
        if CM_Locate_DevNodeW(&mut dn, PCWSTR::null(), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return Err("cannot find the device tree root".into());
        }
        match CM_Reenumerate_DevNode(dn, CM_REENUMERATE_SYNCHRONOUS) {
            CR_SUCCESS => Ok(()),
            c => Err(format!("rescan failed ({})", c.0)),
        }
    }
}

/// A device instance as the configuration manager reports it to [`watch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Enumerated (plugged in) but not yet started.
    Arrived,
    /// Started with a driver: after a plug-in and after a driver switch.
    Started,
    Removed,
}

type WatchFn = Box<dyn Fn(Change, &str) + Send + Sync>;

/// Device instance events while alive; dropping it unregisters (and waits for a callback in
/// flight). Never drop it from inside its own callback.
pub struct Watch {
    handle: HCMNOTIFICATION,
    ctx: *mut WatchFn,
}

// SAFETY: the handle is a plain registration token and the callback is Send + Sync.
unsafe impl Send for Watch {}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: registered by `watch`; unregistering waits for running callbacks, so `ctx` is
        // freed only after the last one returned
        unsafe {
            let _ = CM_Unregister_Notification(self.handle);
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe extern "system" fn on_device(
    _h: HCMNOTIFICATION,
    ctx: *const core::ffi::c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    size: u32,
) -> u32 {
    let change = match action {
        CM_NOTIFY_ACTION_DEVICEINSTANCEENUMERATED => Change::Arrived,
        CM_NOTIFY_ACTION_DEVICEINSTANCESTARTED => Change::Started,
        CM_NOTIFY_ACTION_DEVICEINSTANCEREMOVED => Change::Removed,
        _ => return 0,
    };
    if ctx.is_null() || data.is_null() {
        return 0;
    }
    // SAFETY: the instance id is a NUL-terminated string inside the `size` bytes the system passed
    let id = unsafe {
        let head = std::mem::offset_of!(CM_NOTIFY_EVENT_DATA, u);
        let n = (size as usize).saturating_sub(head) / 2;
        let p = std::ptr::addr_of!((*data).u.DeviceInstance.InstanceId) as *const u16;
        from_wide(std::slice::from_raw_parts(p, n))
    };
    // SAFETY: `ctx` is the Box `watch` leaked, alive until the Watch is dropped
    let f = unsafe { &*(ctx as *const WatchFn) };
    // a panic must not unwind into the configuration manager
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(change, &id)));
    0
}

/// Calls `f` with every device instance that is enumerated, started or removed (all devices;
/// the caller filters by instance id). `f` runs on a system thread: keep it short.
pub fn watch(f: impl Fn(Change, &str) + Send + Sync + 'static) -> Result<Watch, String> {
    let ctx: *mut WatchFn = Box::into_raw(Box::new(Box::new(f)));
    let filter = CM_NOTIFY_FILTER {
        cbSize: std::mem::size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINSTANCE,
        ..Default::default()
    };
    let mut handle = HCMNOTIFICATION::default();
    // SAFETY: the filter outlives the call; `ctx` stays valid until the Watch frees it
    let r = unsafe { CM_Register_Notification(&filter, Some(ctx as *const _), Some(on_device), &mut handle) };
    if r != CR_SUCCESS {
        // SAFETY: not registered, so nothing else holds it
        drop(unsafe { Box::from_raw(ctx) });
        return Err(format!("device notifications failed ({})", r.0));
    }
    Ok(Watch { handle, ctx })
}

#[cfg(test)]
mod tests {
    #[test]
    fn lists_without_changing_anything() {
        let all = super::devices(None, true).unwrap();
        assert!(!all.is_empty());
        let first = &all[0];
        assert!(!first.instance_id.is_empty());
        let again = super::device(&first.instance_id).unwrap();
        assert_eq!(again.instance_id.to_ascii_uppercase(), first.instance_id.to_ascii_uppercase());
        // the root system device is always present and started
        let st = super::status(r"HTREE\ROOT\0");
        assert!(st.present, "{st:?}");
        assert!(super::device(r"USB\VID_FFFF&PID_FFFF\NOPE").is_none());
        assert!(!super::status(r"USB\VID_FFFF&PID_FFFF\NOPE").present);
    }
}
