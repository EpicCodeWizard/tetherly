//! "<phone> Microphone (Tether fast)": registers the C++ DirectShow filter (native/ds_filter) per
//! user and adds or removes its device entry through the DLL's exports.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, KEY_READ, KEY_WOW64_32KEY,
    KEY_WOW64_64KEY, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{BOOL, HRESULT, PCWSTR};

use crate::console::{from_wide, hr_string, wide};
use crate::ids;

type RegisterFn = unsafe extern "system" fn(*const u16, BOOL) -> HRESULT;
type UnregisterFn = unsafe extern "system" fn(BOOL) -> HRESULT;

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

/// Next to the exe (`x86\` for 32-bit), then this checkout's native build.
pub fn dll_candidates(x86: bool) -> Vec<PathBuf> {
    let dir = exe_dir();
    let native = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("native")
        .join("ds_filter")
        .join("build");
    if x86 {
        vec![
            dir.join("x86").join(ids::DS_DLL_NAME),
            native.join("x86").join("Release").join(ids::DS_DLL_NAME),
        ]
    } else {
        vec![
            dir.join(ids::DS_DLL_NAME),
            native.join("x64").join("Release").join(ids::DS_DLL_NAME),
        ]
    }
}

pub fn find_dll(x86: bool) -> Option<PathBuf> {
    dll_candidates(x86).into_iter().find(|p| p.exists())
}

fn class_key() -> String {
    format!("Software\\Classes\\CLSID\\{}", ids::DS_FILTER_CLSID_STR)
}

fn write_user_com_server(dll: &Path, view: REG_SAM_FLAGS) -> bool {
    // HKCU COM registration is shared: a side-by-side test copy (TETHERLY_INSTANCE) never writes it
    if tetherly_windows::instance::active() {
        return false;
    }
    let key = wide(&format!("{}\\InprocServer32", class_key()));
    let mut k = HKEY::default();
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE | view,
            None,
            &mut k,
            None,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let path = wide(&dll.to_string_lossy());
        let tm = wide("Both");
        let as_bytes =
            |w: &[u16]| std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2).to_vec();
        let ok = RegSetValueExW(k, PCWSTR::null(), None, REG_SZ, Some(&as_bytes(&path)))
            == ERROR_SUCCESS
            && RegSetValueExW(
                k,
                windows::core::w!("ThreadingModel"),
                None,
                REG_SZ,
                Some(&as_bytes(&tm)),
            ) == ERROR_SUCCESS;
        let _ = RegCloseKey(k);
        ok
    }
}

#[derive(Default, Debug, Clone)]
pub struct ComRegistration {
    pub present: bool,
    pub path: String,
    pub file_exists: bool,
}

pub fn query_com_server(clsid: &str, view: REG_SAM_FLAGS) -> ComRegistration {
    let mut r = ComRegistration::default();
    let key = wide(&format!(
        "Software\\Classes\\CLSID\\{clsid}\\InprocServer32"
    ));
    let mut k = HKEY::default();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            None,
            KEY_READ | view,
            &mut k,
        ) != ERROR_SUCCESS
        {
            return r;
        }
        let mut buf = [0u16; 260];
        let mut sz = (buf.len() * 2) as u32;
        if RegQueryValueExW(
            k,
            PCWSTR::null(),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut sz),
        ) == ERROR_SUCCESS
        {
            r.present = true;
            r.path = from_wide(&buf);
            r.file_exists = Path::new(&r.path).exists();
        }
        let _ = RegCloseKey(k);
    }
    r
}

#[derive(Default)]
pub struct DsMicrophone {
    dll: Option<libloading::Library>,
    registered: bool,
    per_user: bool,
    user_com64: bool,
    user_com32: bool,
    dll_path: PathBuf,
}

impl DsMicrophone {
    /// Per-user registration is enough for an in-process filter (no admin); HKLM wins if present.
    fn ensure_com_server(&mut self) -> Result<String, String> {
        let mut info = String::new();
        let m64 = query_com_server(ids::DS_FILTER_CLSID_STR, KEY_WOW64_64KEY);
        let m32 = query_com_server(ids::DS_FILTER_CLSID_STR, KEY_WOW64_32KEY);
        if m64.present && m64.file_exists {
            self.dll_path = PathBuf::from(&m64.path);
        } else {
            let Some(p64) = find_dll(false).filter(|p| write_user_com_server(p, KEY_WOW64_64KEY))
            else {
                return Err("continuitymicrophone_ds.dll not found next to microphone.exe and not registered".into());
            };
            self.user_com64 = true;
            self.dll_path = p64;
            info = "registered the DirectShow filter for this user (no admin)".into();
        }
        if !(m32.present && m32.file_exists) {
            for c in dll_candidates(true) {
                if c.exists() {
                    let full = std::path::absolute(&c).unwrap_or(c);
                    if write_user_com_server(&full, KEY_WOW64_32KEY) {
                        self.user_com32 = true;
                        if !info.is_empty() {
                            info += "; ";
                        }
                        info += "32-bit filter registered for this user";
                        break;
                    }
                }
            }
            if !self.user_com32 {
                crate::log_warn!(
                    "no 32-bit continuitymicrophone_ds.dll found: 32-bit DirectShow apps will not see the microphone"
                );
            }
        }
        Ok(info)
    }

    pub fn create(&mut self, friendly_name: &str, per_user: bool) -> Result<(), String> {
        // audio devices are shared by the session: a side-by-side test copy never registers one
        if tetherly_windows::instance::active() {
            return Err("no microphone device: TETHERLY_INSTANCE is set (test copy)".into());
        }
        self.per_user = per_user;
        let info = self.ensure_com_server()?;
        if !info.is_empty() {
            crate::log_info!("DirectShow: {info}");
        }
        // the same DLL consumers load
        tetherly_windows::dll::check_app_dll(&self.dll_path, tetherly_windows::dll::Publisher::Tetherly)?;
        let lib = unsafe { libloading::Library::new(&self.dll_path) }
            .map_err(|e| format!("cannot load {}: {e}", self.dll_path.display()))?;
        let reg: libloading::Symbol<RegisterFn> = unsafe { lib.get(b"CmRegisterDevice\0") }
            .map_err(|_| {
                "continuitymicrophone_ds.dll lacks CmRegisterDevice (stale build?)".to_string()
            })?;
        let name = wide(friendly_name);
        let hr = unsafe { reg(name.as_ptr(), BOOL(per_user as i32)) };
        let _ = reg;
        self.dll = Some(lib);
        if hr.is_err() {
            return Err(format!(
                "CmRegisterDevice: {}{}",
                hr_string(hr.0),
                if per_user {
                    ""
                } else {
                    " (machine-wide registration needs admin)"
                }
            ));
        }
        self.registered = true;
        Ok(())
    }

    pub fn remove(&mut self) {
        if self.registered
            && let Some(lib) = &self.dll
            && let Ok(unreg) = unsafe { lib.get::<UnregisterFn>(b"CmUnregisterDevice\0") }
        {
            let hr = unsafe { unreg(BOOL(self.per_user as i32)) };
            if hr.is_err() {
                crate::log_warn!("CmUnregisterDevice: {}", hr_string(hr.0));
            }
        }
        self.registered = false;
        self.dll = None;
        unsafe {
            if self.user_com64 {
                let k = wide(&class_key());
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
            }
            if self.user_com32 {
                let mut k = HKEY::default();
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    windows::core::w!("Software\\Classes\\CLSID"),
                    None,
                    KEY_ALL_ACCESS | KEY_WOW64_32KEY,
                    &mut k,
                ) == ERROR_SUCCESS
                {
                    let c = wide(ids::DS_FILTER_CLSID_STR);
                    let _ = RegDeleteTreeW(k, PCWSTR(c.as_ptr()));
                    let _ = RegCloseKey(k);
                }
            }
        }
        self.user_com64 = false;
        self.user_com32 = false;
    }

    pub fn active(&self) -> bool {
        self.registered
    }
    pub fn dll_path(&self) -> &Path {
        &self.dll_path
    }
}

impl Drop for DsMicrophone {
    fn drop(&mut self) {
        self.remove();
    }
}
