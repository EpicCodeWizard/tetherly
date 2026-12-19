//! The libusb0 driver switch (was `tools\driver\install-libusb0.ps1`, `uninstall-libusb0.ps1`,
//! `driver-common.ps1`). Binds libusb-win32 (libusb0.sys 1.4.0.2) as the function driver of ONE
//! iPhone, in the scripts' order; every change is recorded in `state.json` before or right after
//! it is made, and [`restore_apple_driver`] undoes exactly what is recorded:
//!   1. the Microsoft-signed libusb-win32 package in the driver store (trusted under HVCI);
//!   2. a local code-signing certificate that signs a one-device INF catalog; its private key is
//!      deleted right after signing;
//!   3. that INF forced onto the phone, with Apple Mobile Device Service stopped first.
//!
//! Hard rule: libusb0 is only ever the phone's function driver. As a filter on Apple's stack it
//! bugchecked Windows twice (WDF_VIOLATION 0x10D). Nothing here writes a filter value; the
//! generated INF is refused if it mentions one, and Apple's AppleLowerFilter is removed from the
//! phone before the switch.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tetherly_windows::elevate::is_elevated;
use tetherly_windows::setup::pnp;
use tetherly_windows::setup::sys::{self, ServiceState};
use tetherly_windows::setup::{Log, Opts, Outcome, Step};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::core::{BOOL, HSTRING};

use super::{apple, sign};

pub const APPLE_VID: &str = "05AC";
/// Used when no phone is plugged in and no product id is given (iPhone 15/16 family).
pub const DEFAULT_PID: &str = "12A8";
pub const INF_NAME: &str = "continuityscreen_libusb0.inf";
pub const CAT_NAME: &str = "continuityscreen_libusb0.cat";
pub const CER_NAME: &str = "continuityscreen-driver-signing.cer";
/// The CNG key container of the signing certificate (deleted after signing).
pub const KEY_CONTAINER: &str = "ContinuityScreen local driver signing";
const LIBUSB_DIR: &str = r"third_party\libusb-win32-1.4.0.2\bin";

pub const SWITCH: Step = Step {
    id: "driver",
    title: "Bind libusb-win32 as the phone's driver (Apple Mobile Device Service stops until the phone is back on Apple's driver)",
    admin: true,
};
pub const RESTORE: Step = Step {
    id: "apple-driver",
    title: "Unbind libusb-win32 and give the phone back to Apple's driver",
    admin: true,
};

/// The undo record. Same keys and order as the script's state.json.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub created: String,
    pub hwid: String,
    pub device: Option<String>,
    pub original_driver: Option<String>,
    pub libusb0_service_existed: bool,
    pub ms_package: Option<String>,
    pub our_package: Option<String>,
    pub cert_thumbprint: Option<String>,
    pub amds_stopped: bool,
    pub filters_removed: Vec<String>,
}

/// `%ProgramData%\Tetherly\setup\screen-mirror\driver`: state.json, pkg\, the .cer.
pub fn state_dir() -> PathBuf {
    sys::machine_state_dir("screen-mirror").join("driver")
}

/// Where the scripts kept their state.json (next to them), still honoured for undo.
fn legacy_state_dirs() -> Vec<PathBuf> {
    vec![
        sys::exe_dir().join(r"setup\screen-mirror\windows\tools\driver"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(r"tools\driver"),
    ]
}

/// The state.json in force: ours first, then a script's.
pub fn state_file() -> Option<PathBuf> {
    std::iter::once(state_dir())
        .chain(legacy_state_dirs())
        .map(|d| d.join("state.json"))
        .find(|p| p.exists())
}

fn save(st: &State) -> Result<(), String> {
    let d = state_dir();
    std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let p = d.join("state.json");
    std::fs::write(&p, serde_json::to_string_pretty(st).unwrap_or_default()).map_err(|e| format!("{}: {e}", p.display()))
}

pub fn load(p: &Path) -> Option<State> {
    let t = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(t.trim_start_matches('\u{feff}')).ok()
}

/// The bundled libusb-win32 1.4.0.2 `bin` folder: next to the exe, the installer's setup
/// folder, then the source tree.
pub fn libusb_dir() -> Option<PathBuf> {
    let exe = sys::exe_dir();
    [
        exe.join(LIBUSB_DIR),
        exe.join(r"setup\screen-mirror\windows").join(LIBUSB_DIR),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(LIBUSB_DIR),
    ]
    .into_iter()
    .find(|d| d.join("libusb0.inf").exists())
}

/// `USB\VID_05AC&PID_XXXX\<serial>`: the phone's composite parent (not an interface).
pub fn is_apple_parent(instance_id: &str) -> Option<String> {
    let up = instance_id.to_ascii_uppercase();
    let rest = up.strip_prefix(r"USB\VID_05AC&PID_")?;
    let pid = rest.get(..4)?;
    (pid.chars().all(|c| c.is_ascii_hexdigit()) && rest[4..].starts_with('\\')).then(|| pid.to_string())
}

/// The first present Apple USB device (the phone's parent), with its product id.
pub fn present_phone() -> Option<(pnp::Device, String)> {
    pnp::devices(Some("USB"), true)
        .ok()?
        .into_iter()
        .find_map(|d| is_apple_parent(&d.instance_id).map(|pid| (d, pid)))
}

/// libusb0 is the phone's function driver and no filter sits in its stack.
pub fn bound(d: &pnp::Device) -> bool {
    d.service.eq_ignore_ascii_case("libusb0") && d.filters().is_empty()
}

/// usbipd-win holds the phone for WSL: its VBoxUSB stub is the function driver (a forced
/// share), one of its usbip filters sits in the stack, or `usbipd bind` recorded the device
/// ([`usbipd_bound`]; before the attach the stack may still show libusb0). Its driver must not be
/// touched then: a switch resets the device under the WSL session. csmuxd lets go of it too, or
/// its open handle makes `usbipd attach` fail.
pub fn shared_with_wsl(d: &pnp::Device) -> bool {
    stack_shared(&d.service, &d.filters()) || usbipd_bound(&d.instance_id)
}

/// Pure: VBoxUSB (usbipd's stub) is the function driver or a usbip filter is in the stack.
pub fn stack_shared(service: &str, filters: &[String]) -> bool {
    let usbip = |s: &str| {
        let s = s.to_ascii_lowercase();
        s == "vboxusb" || s.contains("usbip")
    };
    usbip(service) || filters.iter().any(|f| usbip(f))
}

/// usbipd-win's bound devices (`usbipd bind`, forced or not): one subkey each, with the device's
/// `InstanceId`. Changes to it are watched under [`USBIPD_KEY`].
pub const USBIPD_KEY: &str = r"SOFTWARE\usbipd-win";
const USBIPD_DEVICES: &str = r"SOFTWARE\usbipd-win\Devices";

/// Instance ids usbipd-win has bound (empty when usbipd-win is not installed).
pub fn usbipd_bound_ids() -> Vec<String> {
    use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    sys::reg_subkeys(HKEY_LOCAL_MACHINE, USBIPD_DEVICES, sys::View::Default)
        .into_iter()
        .filter_map(|g| {
            sys::reg_string(HKEY_LOCAL_MACHINE, &format!(r"{USBIPD_DEVICES}\{g}"), "InstanceId", sys::View::Default)
        })
        .collect()
}

/// `usbipd bind` recorded this device.
pub fn usbipd_bound(instance_id: &str) -> bool {
    in_bound_list(&usbipd_bound_ids(), instance_id)
}

/// Pure: `instance_id` is in usbipd's bound list (instance ids compare case-insensitively).
pub fn in_bound_list(bound: &[String], instance_id: &str) -> bool {
    !instance_id.is_empty() && bound.iter().any(|b| b.trim().eq_ignore_ascii_case(instance_id))
}

/// Read-only: (ok, detail) for "libusb0 bound to phone".
pub fn check_bound() -> (bool, String) {
    match present_phone() {
        None => (false, "no Apple device on Windows".into()),
        Some((d, _)) => {
            let f = d.filters();
            if f.is_empty() {
                (bound(&d), format!("driver '{}'", d.service))
            } else {
                (false, format!("driver '{}', filters '{}' (must be none)", d.service, f.join(",")))
            }
        }
    }
}

fn kv_replace(text: &str, key: &str, old_value: &str, new_line: &str) -> String {
    // `key\s*=\s*old_value`, case-insensitive, like the script's -replace
    let lower = text.to_ascii_lowercase();
    let (k, v) = (key.to_ascii_lowercase(), old_value.to_ascii_lowercase());
    let mut out = String::new();
    let mut i = 0;
    while let Some(off) = lower[i..].find(&k) {
        let at = i + off;
        let mut j = at + k.len();
        let b = lower.as_bytes();
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
            j += 1;
        }
        if j < b.len() && b[j] == b'=' {
            j += 1;
            while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                j += 1;
            }
            if lower[j..].starts_with(&v) {
                out.push_str(&text[i..at]);
                out.push_str(new_line);
                i = j + v.len();
                continue;
            }
        }
        out.push_str(&text[i..at + k.len()]);
        i = at + k.len();
    }
    out.push_str(&text[i..]);
    out
}

/// The one-device INF from libusb0.inf, exactly as the script rewrote it: the phone's hardware
/// id, its name, our catalog, x64 sections only. Refuses anything that would add a filter.
pub fn make_inf(src: &str, pid: &str) -> Result<String, String> {
    let mut s = kv_replace(src, "DeviceID", "\"VID_0B05&PID_190E\"", &format!("DeviceID   = \"VID_05AC&PID_{pid}\""));
    s = kv_replace(&s, "DeviceName", "\"libusb-win32\"", "DeviceName = \"iPhone (ContinuityScreen)\"");
    s = kv_replace(&s, "CatalogFile", "libusb0.cat", &format!("CatalogFile = {CAT_NAME}"));
    s = s.replace(
        "NTX86, NTAMD64, NTARM64, NTX86.10.0...16299, NTAMD64.10.0...16299, NTARM64.10.0...16299",
        "NTAMD64, NTAMD64.10.0...16299",
    );
    for (what, needle) in [
        ("hardware id", format!("VID_05AC&PID_{pid}")),
        ("catalog", CAT_NAME.to_string()),
        ("x64 section list", "NTAMD64, NTAMD64.10.0...16299".to_string()),
    ] {
        if !s.contains(&needle) {
            return Err(format!("libusb0.inf has changed: the {what} could not be set"));
        }
    }
    let l = s.to_ascii_lowercase();
    if l.contains("upperfilters") || l.contains("lowerfilters") {
        return Err("refusing an INF that installs a filter driver".into());
    }
    Ok(s)
}

/// The published `oemN.inf` name after adding `inf` to the driver store (`pnputil /add-driver`).
fn add_to_store(inf: &Path) -> Result<String, String> {
    let mut buf = [0u16; 260];
    let mut comp = windows::core::PWSTR::null();
    // SAFETY: the buffer is MAX_PATH; `comp` points into it.
    unsafe {
        SetupCopyOEMInfW(
            &HSTRING::from(inf.as_os_str()),
            None,
            SPOST_PATH,
            SP_COPY_STYLE(0),
            Some(&mut buf),
            None,
            Some(&mut comp),
        )
        .map_err(|e| format!("adding {} to the driver store failed: {e}", inf.display()))?;
    }
    let full = sys::from_wide(&buf);
    Ok(Path::new(&full).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(full))
}

/// `pnputil /delete-driver <oem> /uninstall /force`.
fn delete_from_store(oem: &str, log: &Log) {
    let path = sys::system_root().join("INF").join(oem);
    let mut reboot = BOOL(0);
    // DiUninstallDriverW is Windows 10 1703+: looked up so the exe loads on older builds,
    // where the forced SetupUninstallOEMInfW path below does the job
    type DiUninstall = unsafe extern "system" fn(
        windows::Win32::Foundation::HWND,
        windows::core::PCWSTR,
        u32,
        *mut BOOL,
    ) -> BOOL;
    let di: Option<DiUninstall> = unsafe {
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
        LoadLibraryExW(windows::core::w!("newdev.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .ok()
            .and_then(|m| GetProcAddress(m, windows::core::s!("DiUninstallDriverW")))
            .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, DiUninstall>(f))
    };
    let inf = HSTRING::from(path.as_os_str());
    // SAFETY: plain driver-store calls with strings that outlive them.
    unsafe {
        let r = match di {
            Some(f) if f(Default::default(), windows::core::PCWSTR(inf.as_ptr()), 0, &mut reboot).as_bool() => Ok(()),
            Some(_) => Err(windows::core::Error::from_thread().to_string()),
            None => Err("DiUninstallDriverW needs Windows 10 1703".to_string()),
        };
        match r {
            Ok(()) => log.line(format!("removed {oem} from the driver store")),
            Err(e) => {
                let ok = SetupUninstallOEMInfW(&HSTRING::from(oem), SUOI_FORCEDELETE, None).as_bool();
                log.line(if ok {
                    format!("removed {oem} from the driver store (forced)")
                } else {
                    format!("could not remove {oem}: {e}")
                });
            }
        }
    }
}

fn local_timestamp(fmt_compact: bool) -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: plain call.
    let t = unsafe { GetLocalTime() };
    if fmt_compact {
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    } else {
        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }
}

fn log_device(log: &Log, id: &str) {
    if let Some(d) = pnp::device(id) {
        let st = pnp::status(id);
        log.line(format!(
            "{}: driver {} ({}), filters [{}], present {}, problem {}",
            d.instance_id,
            d.service,
            d.driver_inf,
            d.filters().join(", "),
            st.present,
            st.problem
        ));
    }
}

/// The product id to bind: the option, else the plugged-in phone's, else 12A8.
pub fn product_id(o: &Opts) -> String {
    o.product_id
        .clone()
        .or_else(|| present_phone().map(|(_, p)| p))
        .unwrap_or_else(|| DEFAULT_PID.into())
}

/// The switch, in the script's order. Admin. With a record already there and the phone back on
/// Apple's driver, the recorded package is forced on again (or the record undone and remade).
pub fn switch_to_libusb0(o: &Opts, log: &Log) -> Outcome {
    match switch(o, log) {
        Ok(m) => Outcome::Done(m),
        Err(e) => Outcome::Failed(e),
    }
}

fn switch(o: &Opts, log: &Log) -> Result<String, String> {
    if !is_elevated() {
        return Err("run elevated".into());
    }
    if let Some(p) = state_file() {
        // Windows put Apple's driver back (it ranks a WHQL package above ours on a re-install):
        // force ours again from the record, else undo the record and switch afresh
        let (ok, _) = check_bound();
        if ok {
            return Ok("already bound".into());
        }
        if let Some(m) = rebind(&p, log)? {
            return Ok(m);
        }
        log.line(format!("{} is stale: undoing it before switching again", p.display()));
        if let Outcome::Failed(e) = restore_apple_driver(o, log) {
            return Err(format!("undoing the stale switch failed: {e}"));
        }
    }
    let src = libusb_dir().ok_or("libusb-win32 1.4.0.2 not found next to the app")?;
    let pid = product_id(o);
    let hwid = format!(r"USB\VID_{APPLE_VID}&PID_{pid}");
    let prefix = format!("{}\\", hwid.to_ascii_uppercase());
    let dev = pnp::devices(Some("USB"), true)?
        .into_iter()
        .find(|d| d.instance_id.to_ascii_uppercase().starts_with(&prefix));
    let mut st = State {
        created: local_timestamp(false),
        hwid: hwid.clone(),
        device: dev.as_ref().map(|d| d.instance_id.clone()),
        original_driver: dev.as_ref().map(|d| d.driver_inf.clone()),
        libusb0_service_existed: sys::service_exists("libusb0"),
        ..State::default()
    };
    // written early so a partial switch can still be undone
    save(&st)?;

    // 1. the Microsoft-signed package into the driver store
    st.ms_package = Some(add_to_store(&src.join("libusb0.inf")).map_err(|e| format!("adding the signed libusb-win32 package failed: {e}"))?);
    log.line(format!("signed libusb-win32 package: {}", st.ms_package.as_deref().unwrap_or("")));
    save(&st)?;

    // 2. our INF and catalog, signed with a local certificate
    let pkg = state_dir().join("pkg");
    let _ = std::fs::remove_dir_all(&pkg);
    std::fs::create_dir_all(&pkg).map_err(|e| format!("{}: {e}", pkg.display()))?;
    for d in ["amd64", "x86", "arm64"] {
        if src.join(d).exists() {
            sys::copy_tree(&src.join(d), &pkg.join(d)).map_err(|e| format!("copying {d}: {e}"))?;
        }
    }
    let text = std::fs::read_to_string(src.join("libusb0.inf")).map_err(|e| format!("libusb0.inf: {e}"))?;
    let inf = make_inf(&text, &pid)?;
    let inf_path = pkg.join(INF_NAME);
    std::fs::write(&inf_path, format!("{inf}\r\n").into_bytes()).map_err(|e| format!("{}: {e}", inf_path.display()))?;
    let cat = sign::make_catalog(&pkg, CAT_NAME).map_err(|e| format!("the catalog was not produced: {e}"))?;

    let _ = sign::delete_key(sign::Scope::Machine, KEY_CONTAINER);
    let cert = sign::create_code_signing_cert(sign::Scope::Machine, KEY_CONTAINER)?;
    st.cert_thumbprint = Some(cert.thumbprint());
    save(&st)?;
    sign::add_to_store(sign::Scope::Machine, "My", &cert)?;
    let der = cert.encoded();
    let _ = std::fs::write(state_dir().join(CER_NAME), &der);
    sign::add_public_to_store(sign::Scope::Machine, "Root", &der)?;
    sign::add_public_to_store(sign::Scope::Machine, "TrustedPublisher", &der)?;
    let signed = sign::sign_file(&cat, &cert);
    drop(cert);
    // delete the private key: the catalog is signed, nothing else may ever be
    let thumb = st.cert_thumbprint.clone().unwrap_or_default();
    let _ = sign::remove_from_store(sign::Scope::Machine, "My", &thumb);
    let key_gone = sign::delete_key(sign::Scope::Machine, KEY_CONTAINER);
    signed.map_err(|e| format!("signing the catalog failed: {e}"))?;
    key_gone?;
    log.line(format!("signing key deleted; public certificate {thumb} remains in Root + TrustedPublisher"));

    // 3. install on the phone
    st.amds_stopped = apple::stop(log);
    save(&st)?;
    if let Some(d) = &dev {
        if !pnp::wait_ok(&d.instance_id, 15_000, 250) {
            return Err("the phone did not come back after stopping Apple Mobile Device Service".into());
        }
        // Apple's INF adds AppleLowerFilter (KMDF), which a forced driver change keeps; libusb0
        // must never run on top of it
        let now = pnp::device(&d.instance_id).unwrap_or_else(|| d.clone());
        st.filters_removed = now.filters();
        save(&st)?;
        if !st.filters_removed.is_empty() {
            pnp::clear_filters(&d.instance_id, !now.upper_filters.is_empty(), !now.lower_filters.is_empty())?;
            let left = pnp::device(&d.instance_id).map(|x| x.filters()).unwrap_or_default();
            if !left.is_empty() {
                return Err(format!("filters still set on the phone: {}", left.join(", ")));
            }
            log.line(format!("filters removed from the phone: {}", st.filters_removed.join(", ")));
        }
    }
    match add_to_store(&inf_path) {
        Ok(oem) => st.our_package = Some(oem),
        Err(e) => log.line(e),
    }
    save(&st)?;
    let Some(ours) = st.our_package.clone() else {
        return Err("installing the phone INF failed".into());
    };
    log.line(format!("phone package: {ours}"));
    if dev.is_none() {
        let mut reboot = BOOL(0);
        // SAFETY: plain call; installs on matching devices where it ranks best (pnputil /install).
        // With the phone plugged in it never ranks above Apple's WHQL package (it failed with
        // 0x80070103 every time and was followed by a fixed 3 s wait), so the forced install
        // below goes first.
        if let Err(e) = unsafe { DiInstallDriverW(None, &HSTRING::from(inf_path.as_os_str()), DIINSTALLDRIVER_FLAGS(0), Some(&mut reboot)) } {
            log.line(format!("install on matching devices: {e}"));
        }
    }
    if let Some(d) = &dev {
        let svc = pnp::device(&d.instance_id).map(|x| x.service).unwrap_or_default();
        if !svc.eq_ignore_ascii_case("libusb0") {
            // INSTALLFLAG_FORCE: this INF even though the store ranks Apple's higher
            let mut reboot = BOOL(0);
            // SAFETY: plain call with strings that outlive it
            let r = unsafe {
                UpdateDriverForPlugAndPlayDevicesW(None, &HSTRING::from(hwid.as_str()), &HSTRING::from(inf_path.as_os_str()), INSTALLFLAG_FORCE, Some(&mut reboot))
            };
            log.line(format!(
                "forcing the phone onto libusb0: {}",
                match r {
                    Ok(()) if reboot.as_bool() => "ok (reboot required)".to_string(),
                    Ok(()) => "ok".into(),
                    Err(e) => format!("failed, {e}"),
                }
            ));
        }
        // the call above returns once the install ran; the phone's re-attach is read back as
        // soon as it is there instead of after a fixed 3 s
        wait_driver(&d.instance_id, true, 10_000);
        let now = pnp::device(&d.instance_id);
        let filters = now.as_ref().map(|x| x.filters()).unwrap_or_default();
        if !filters.is_empty() {
            log.warn(format!("filter drivers left in the phone's stack: {}. Use Apple's driver.", filters.join(", ")));
        }
        log_device(log, &d.instance_id);
        let svc = now.map(|x| x.service).unwrap_or_default();
        let prob = pnp::status(&d.instance_id).problem;
        log.line(format!("phone service now: {svc}, problem code: {prob}"));
        if !svc.eq_ignore_ascii_case("libusb0") || prob != 0 {
            log.warn("libusb0 is not running on the phone (code 52 = signature rejected, 39 = load failed). Use Apple's driver.");
        }
    }
    Ok("DONE".into())
}

/// The record's package forced onto the plugged-in phone again. None: the record does not fit
/// (another phone model, or its package is gone), so it has to be undone and made again.
fn rebind(file: &Path, log: &Log) -> Result<Option<String>, String> {
    let Some(mut st) = load(file) else { return Ok(None) };
    let inf = file.parent().map(|d| d.join("pkg").join(INF_NAME));
    let Some(inf) = inf.filter(|p| p.exists()) else { return Ok(None) };
    let Some((dev, pid)) = present_phone() else {
        return Err("the phone is not on USB".into());
    };
    let hwid = format!(r"USB\VID_{APPLE_VID}&PID_{pid}");
    if st.our_package.is_none() || !st.hwid.eq_ignore_ascii_case(&hwid) {
        return Ok(None);
    }
    log.line(format!("the phone is back on '{}': forcing libusb0 again", dev.service));
    st.amds_stopped |= apple::stop(log);
    st.device = Some(dev.instance_id.clone());
    save(&st)?;
    if !pnp::wait_ok(&dev.instance_id, 15_000, 250) {
        return Err("the phone did not come back after stopping Apple Mobile Device Service".into());
    }
    // Apple's re-install brought AppleLowerFilter back; libusb0 must never run on top of it
    let now = pnp::device(&dev.instance_id).unwrap_or(dev.clone());
    let filters = now.filters();
    if !filters.is_empty() {
        pnp::clear_filters(&dev.instance_id, !now.upper_filters.is_empty(), !now.lower_filters.is_empty())?;
        for f in filters {
            if !st.filters_removed.contains(&f) {
                st.filters_removed.push(f);
            }
        }
        save(&st)?;
    }
    let mut reboot = BOOL(0);
    // SAFETY: plain call with strings that outlive it
    let r = unsafe { UpdateDriverForPlugAndPlayDevicesW(None, &HSTRING::from(hwid.as_str()), &HSTRING::from(inf.as_os_str()), INSTALLFLAG_FORCE, Some(&mut reboot)) };
    if let Err(e) = r {
        return Err(format!("forcing the phone onto libusb0 failed: {e}"));
    }
    wait_driver(&dev.instance_id, true, 10_000);
    log_device(log, &dev.instance_id);
    let (ok, d) = check_bound();
    if !ok {
        return Err(format!("libusb0 is not running on the phone: {d}"));
    }
    Ok(Some("bound again".into()))
}

/// Waits (bounded) until the device runs with no problem on libusb0 (`libusb0`) or on any other
/// driver (`!libusb0`). True when it does.
fn wait_driver(id: &str, libusb0: bool, ms: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    loop {
        let on = pnp::device(id).is_some_and(|d| d.service.eq_ignore_ascii_case("libusb0"));
        if pnp::status(id).ok() && on == libusb0 {
            return true;
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Pure: the record's original driver is a driver-store INF that can be forced back on.
fn apple_inf_name(st: &State) -> Option<&str> {
    st.original_driver
        .as_deref()
        .map(str::trim)
        .filter(|n| n.to_ascii_lowercase().starts_with("oem") && n.to_ascii_lowercase().ends_with(".inf"))
}

/// The end of a wired mirror session: the phone goes back to Apple's driver, and the libusb0
/// package, its signed catalog and the record stay in the driver store, so the next session's
/// switch is a single forced install ([`rebind`]) instead of staging, catalog, certificate and
/// signing again (and this end is one install instead of deleting both packages, a rescan and a
/// fixed 3 s). Safe to keep: Apple's WHQL package ranks above ours at every plug-in, the
/// certificate is public only (its key was deleted right after signing), and Uninstall
/// ([`restore_apple_driver`]) still removes everything. Falls back to that full undo whenever
/// the quick way cannot put Apple's driver back. Admin.
pub fn release_to_apple(o: &Opts, log: &Log) -> Outcome {
    if !is_elevated() {
        return Outcome::Failed("run elevated".into());
    }
    let Some(file) = state_file() else {
        return Outcome::AlreadyDone("nothing to undo (no state.json)".into());
    };
    let Some(st) = load(&file) else {
        return restore_apple_driver(o, log);
    };
    // an old standalone csmuxd holds the phone open; the in-process one is stopped by the host
    let _ = sys::kill_processes("csmuxd");
    let Some((dev, pid)) = present_phone() else {
        // unplugged: at the next plug-in Apple's package wins the ranking
        if st.amds_stopped {
            apple::start(log);
        }
        return Outcome::Done("the phone is not on USB; the libusb0 package stays staged".into());
    };
    if !dev.service.eq_ignore_ascii_case("libusb0") {
        if st.amds_stopped {
            apple::start(log);
        }
        return Outcome::AlreadyDone(format!("the phone is on '{}'", dev.service));
    }
    let Some(inf_name) = apple_inf_name(&st) else {
        log.line("no Apple driver INF in the record: full undo");
        return restore_apple_driver(o, log);
    };
    let inf = sys::system_root().join("INF").join(inf_name);
    if !inf.exists() {
        log.line(format!("{} is gone (Apple's driver was updated): full undo", inf.display()));
        return restore_apple_driver(o, log);
    }
    let hwid = format!(r"USB\VID_{APPLE_VID}&PID_{pid}");
    let mut reboot = BOOL(0);
    // SAFETY: plain call with strings that outlive it
    let r = unsafe { UpdateDriverForPlugAndPlayDevicesW(None, &HSTRING::from(hwid.as_str()), &HSTRING::from(inf.as_os_str()), INSTALLFLAG_FORCE, Some(&mut reboot)) };
    log.line(format!(
        "putting Apple's driver ({inf_name}) back on the phone: {}",
        match &r {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("failed, {e}"),
        }
    ));
    if r.is_err() || !wait_driver(&dev.instance_id, false, 10_000) {
        log.line("the phone is not on Apple's driver yet: full undo");
        return restore_apple_driver(o, log);
    }
    log_device(log, &dev.instance_id);
    if st.amds_stopped {
        apple::start(log);
    }
    if !apple_ok_after_restore() {
        log.line("Apple's usbmux is not running yet: Tetherly starts the Apple Devices app's process as the user next (else the next sign-in does)");
    }
    Outcome::Done("UNDONE (libusb0 package kept for the next session)".into())
}

/// Undoes the switch from the record, best effort like the script (every step runs). Admin.
pub fn restore_apple_driver(_o: &Opts, log: &Log) -> Outcome {
    if !is_elevated() {
        return Outcome::Failed("run elevated".into());
    }
    let Some(file) = state_file() else {
        return Outcome::AlreadyDone("nothing to undo (no state.json)".into());
    };
    let Some(st) = load(&file) else {
        return Outcome::Failed(format!("{} cannot be read", file.display()));
    };
    let dir = file.parent().map(Path::to_path_buf).unwrap_or_else(state_dir);
    // an old standalone csmuxd holds the phone open; the in-process one is stopped by the host
    let _ = sys::kill_processes("csmuxd");
    if let Some(p) = &st.our_package {
        delete_from_store(p, log);
    }
    if let Some(p) = &st.ms_package {
        delete_from_store(p, log);
    }
    if let Some(t) = &st.cert_thumbprint {
        for store in ["My", "Root", "TrustedPublisher"] {
            match sign::remove_from_store(sign::Scope::Machine, store, t) {
                Ok(n) if n > 0 => log.line(format!("removed the signing certificate from {store}")),
                Ok(_) => {}
                Err(e) => log.line(e),
            }
        }
        let _ = sign::delete_key(sign::Scope::Machine, KEY_CONTAINER);
    }
    if !st.libusb0_service_existed && sys::service_exists("libusb0") {
        match sys::delete_service("libusb0") {
            Ok(()) => log.line("libusb0 service deleted"),
            Err(e) => log.line(e),
        }
    }
    if let Err(e) = pnp::rescan() {
        log.line(e);
    }
    // the rescan re-installs the phone on Apple's driver: read it back once it runs (bounded)
    match &st.device {
        Some(id) if pnp::status(id).present => {
            wait_driver(id, false, 5_000);
        }
        _ => std::thread::sleep(std::time::Duration::from_secs(3)),
    }
    if let Some(id) = &st.device {
        log_device(log, id);
        if st.amds_stopped {
            apple::start(log);
        }
        let svc = pnp::device(id).map(|d| d.service).unwrap_or_default();
        log.line(format!("phone service now: {svc} (was: {})", st.original_driver.clone().unwrap_or_default()));
    }
    let _ = std::fs::remove_dir_all(dir.join("pkg"));
    for c in [CER_NAME, "valeria-driver-signing.cer"] {
        let _ = std::fs::remove_file(dir.join(c));
    }
    let undone = dir.join(format!("state.undone-{}.json", local_timestamp(true)));
    if let Err(e) = std::fs::rename(&file, &undone) {
        return Outcome::Failed(format!("cannot retire {}: {e}", file.display()));
    }
    if !apple_ok_after_restore() {
        log.line("Apple's usbmux is not running yet: Tetherly starts the Apple Devices app's process as the user next (else the next sign-in does)");
    }
    Outcome::Done("UNDONE".into())
}

fn apple_ok_after_restore() -> bool {
    !sys::processes_named(apple::PROCESS).is_empty() || sys::service_state(apple::SERVICE) == ServiceState::Running
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usbipd_share_is_seen_in_the_stack_or_the_bound_list() {
        assert!(!stack_shared("libusb0", &[]));
        assert!(stack_shared("VBoxUSB", &[]));
        assert!(stack_shared("libusb0", &["usbip_stub".into()]));
        let id = r"USB\VID_05AC&PID_12A8\000081100000000000000002";
        let bound = vec![r"usb\vid_05ac&pid_12a8\000081100000000000000002".to_string()];
        assert!(in_bound_list(&bound, id));
        assert!(!in_bound_list(&[], id));
        assert!(!in_bound_list(&bound, r"USB\VID_05AC&PID_12A8\OTHER"));
        assert!(!in_bound_list(&[String::new()], ""));
    }

    const SRC: &str = "[Strings]\r\nDeviceName = \"libusb-win32\"\r\nDeviceID   = \"VID_0B05&PID_190E\"\r\n[Version]\r\nCatalogFile = libusb0.cat\r\n[Manufacturer]\r\n%VendorName% = Devices, NTX86, NTAMD64, NTARM64, NTX86.10.0...16299, NTAMD64.10.0...16299, NTARM64.10.0...16299\r\n";

    #[test]
    fn inf_rewrite_matches_the_script() {
        let s = make_inf(SRC, "12A8").unwrap();
        assert!(s.contains("DeviceName = \"iPhone (ContinuityScreen)\"\r\n"));
        assert!(s.contains("DeviceID   = \"VID_05AC&PID_12A8\"\r\n"));
        assert!(s.contains("CatalogFile = continuityscreen_libusb0.cat\r\n"));
        assert!(s.contains("%VendorName% = Devices, NTAMD64, NTAMD64.10.0...16299\r\n"));
        assert!(!s.contains("0B05"));
    }

    #[test]
    fn inf_rewrite_is_case_insensitive_and_refuses_filters() {
        let s = make_inf(&SRC.replace("DeviceID   =", "deviceid="), "12AB").unwrap();
        assert!(s.contains("VID_05AC&PID_12AB"));
        let bad = format!("{SRC}HKR,,UpperFilters,0x00010000,libusb0\r\n");
        assert!(make_inf(&bad, "12A8").unwrap_err().contains("filter"));
        assert!(make_inf("[Version]\r\n", "12A8").is_err());
    }

    #[test]
    fn only_a_driver_store_inf_is_forced_back() {
        let st = |d: Option<&str>| State { original_driver: d.map(str::to_string), ..State::default() };
        assert_eq!(apple_inf_name(&st(Some("oem648.inf"))), Some("oem648.inf"));
        assert_eq!(apple_inf_name(&st(Some(" OEM12.INF "))), Some("OEM12.INF"));
        // in-box INFs, an empty record or none: the full undo decides
        assert_eq!(apple_inf_name(&st(Some("usb.inf"))), None);
        assert_eq!(apple_inf_name(&st(Some(""))), None);
        assert_eq!(apple_inf_name(&st(None)), None);
    }

    #[test]
    fn real_inf_and_catalog_into_a_temp_folder() {
        let Some(src) = libusb_dir() else { return };
        let text = std::fs::read_to_string(src.join("libusb0.inf")).unwrap();
        let inf = make_inf(&text, "12A8").unwrap();
        let pkg = std::env::temp_dir().join(format!("tetherly-libusb-pkg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&pkg);
        std::fs::create_dir_all(&pkg).unwrap();
        for d in ["amd64", "x86", "arm64"] {
            sys::copy_tree(&src.join(d), &pkg.join(d)).unwrap();
        }
        std::fs::write(pkg.join(INF_NAME), format!("{inf}\r\n")).unwrap();
        let cat = sign::make_catalog(&pkg, CAT_NAME).unwrap();
        assert!(cat.exists());
        // the INF and the six driver binaries (sys and dll per architecture)
        assert_eq!(sign::catalog_members(&pkg).iter().filter(|p| p.extension().unwrap() != "cat").count(), 7);
        let _ = std::fs::remove_dir_all(&pkg);
    }

    #[test]
    fn apple_parent_ids() {
        assert_eq!(is_apple_parent(r"USB\VID_05AC&PID_12A8\00008110000A"), Some("12A8".into()));
        assert_eq!(is_apple_parent(r"usb\vid_05ac&pid_12a8\x"), Some("12A8".into()));
        assert_eq!(is_apple_parent(r"USB\VID_05AC&PID_12A8&MI_00\x"), None);
        assert_eq!(is_apple_parent(r"USB\VID_0B05&PID_190E\x"), None);
    }

    #[test]
    fn state_keys_match_the_script() {
        let j = r#"{"created":"2026-11-01T10:00:00","hwid":"USB\\VID_05AC&PID_12A8","device":null,"originalDriver":null,"libusb0ServiceExisted":false,"msPackage":"oem12.inf","ourPackage":null,"certThumbprint":null,"amdsStopped":true,"filtersRemoved":["AppleLowerFilter"]}"#;
        let s: State = serde_json::from_str(j).unwrap();
        assert_eq!(s.ms_package.as_deref(), Some("oem12.inf"));
        assert!(s.amds_stopped && s.device.is_none());
        let back = serde_json::to_string(&s).unwrap();
        assert!(back.starts_with(r#"{"created":"#) && back.contains(r#""filtersRemoved":["AppleLowerFilter"]"#));
    }

    #[test]
    fn checks_are_read_only() {
        let _ = check_bound();
        let _ = state_file();
    }
}
