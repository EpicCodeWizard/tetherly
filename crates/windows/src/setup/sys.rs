//! Windows helpers for setup steps: folders, services (SCM), processes, signatures (WinTrust),
//! hashes, registry and the usbmux port probe. No PowerShell, no console tools.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HWND};
use windows::Win32::System::Registry::{
    HKEY, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_ROUTINE_FLAGS, REG_SAM_FLAGS,
    RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
    RRF_SUBKEY_WOW6464KEY, RegCloseKey, RegDeleteKeyValueW, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::System::Services::*;
use windows::core::{PCWSTR, PWSTR};

pub use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

fn env_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(fallback))
}

/// A known folder from the shell, never from an environment variable (a parent process sets
/// those). Falls back to `fallback` only if the shell cannot answer.
fn known_folder(id: &windows::core::GUID, fallback: &str) -> PathBuf {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the returned buffer is freed with CoTaskMemFree once copied.
    unsafe {
        match SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                if s.is_empty() { PathBuf::from(fallback) } else { PathBuf::from(s) }
            }
            Err(_) => PathBuf::from(fallback),
        }
    }
}

pub fn local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}
pub fn app_data() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(PathBuf::from)
}
pub fn program_data() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramData, r"C:\ProgramData")
}
pub fn program_files() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramFiles, r"C:\Program Files")
}
pub fn program_files_x86() -> PathBuf {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramFilesX86, r"C:\Program Files (x86)")
}
/// `%SystemRoot%` as the kernel reports it (GetSystemWindowsDirectoryW), not the variable.
pub fn system_root() -> PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut b = [0u16; 260];
    // SAFETY: writes at most b.len() chars.
    let n = unsafe { GetSystemWindowsDirectoryW(Some(&mut b)) } as usize;
    if n == 0 || n >= b.len() {
        return env_dir("SystemRoot", r"C:\Windows");
    }
    PathBuf::from(String::from_utf16_lossy(&b[..n]))
}
/// The 64-bit System32 (GetSystemDirectoryW). External tools start from here by full path.
pub fn system32() -> PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut b = [0u16; 260];
    // SAFETY: writes at most b.len() chars.
    let n = unsafe { GetSystemDirectoryW(Some(&mut b)) } as usize;
    if n == 0 || n >= b.len() {
        return system_root().join("System32");
    }
    PathBuf::from(String::from_utf16_lossy(&b[..n]))
}
/// SysWOW64 (GetSystemWow64DirectoryW); the 32-bit tools.
pub fn syswow64() -> PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemWow64DirectoryW;
    let mut b = [0u16; 260];
    // SAFETY: writes at most b.len() chars.
    let n = unsafe { GetSystemWow64DirectoryW(Some(&mut b)) } as usize;
    if n == 0 || n >= b.len() {
        return system_root().join("SysWOW64");
    }
    PathBuf::from(String::from_utf16_lossy(&b[..n]))
}

/// The folder of the running exe.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

/// Per-feature undo records that must survive elevation and user changes:
/// `%ProgramData%\Tetherly\setup\<feature>`.
pub fn machine_state_dir(feature: &str) -> PathBuf {
    program_data().join("Tetherly").join("setup").join(feature)
}

/// First existing `<dir>\<rel>` among `dirs`.
pub fn find_in(dirs: &[PathBuf], rel: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(rel)).find(|p| p.exists())
}

/// Something answers a TCP connect on 127.0.0.1:`port` within `timeout_ms`. Nothing is sent.
pub fn tcp_listening(port: u16, timeout_ms: u64) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
}

// services

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    Missing,
    Running,
    Stopped,
    StartPending,
    StopPending,
    Paused,
    Other,
}

impl ServiceState {
    /// As `sc query` spells it.
    pub fn word(self) -> &'static str {
        match self {
            ServiceState::Missing => "missing",
            ServiceState::Running => "running",
            ServiceState::Stopped => "stopped",
            ServiceState::StartPending => "start_pending",
            ServiceState::StopPending => "stop_pending",
            ServiceState::Paused => "paused",
            ServiceState::Other => "unknown",
        }
    }
}

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: a handle we opened, closed once.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn open_service(name: &str, access: u32) -> Result<(Sc, Sc), String> {
    // SAFETY: plain SCM calls; handles are wrapped and closed on drop.
    unsafe {
        let m = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .map_err(|e| format!("cannot open the service manager: {e}"))?;
        let m = Sc(m);
        let w = wide(name);
        let s = OpenServiceW(m.0, PCWSTR(w.as_ptr()), access)
            .map_err(|e| format!("cannot open service {name}: {e}"))?;
        Ok((m, Sc(s)))
    }
}

fn status(s: &Sc) -> Option<SERVICE_STATUS> {
    let mut st = SERVICE_STATUS::default();
    // SAFETY: `st` is a valid out pointer.
    unsafe { QueryServiceStatus(s.0, &mut st) }.ok().map(|()| st)
}

pub fn service_state(name: &str) -> ServiceState {
    let Ok((_m, s)) = open_service(name, SERVICE_QUERY_STATUS) else {
        return ServiceState::Missing;
    };
    match status(&s).map(|st| st.dwCurrentState) {
        Some(SERVICE_RUNNING) => ServiceState::Running,
        Some(SERVICE_STOPPED) => ServiceState::Stopped,
        Some(SERVICE_START_PENDING) => ServiceState::StartPending,
        Some(SERVICE_STOP_PENDING) => ServiceState::StopPending,
        Some(SERVICE_PAUSED) => ServiceState::Paused,
        _ => ServiceState::Other,
    }
}

pub fn service_exists(name: &str) -> bool {
    service_state(name) != ServiceState::Missing
}

/// 2 automatic, 3 manual, 4 disabled.
pub fn service_start_type(name: &str) -> Option<u32> {
    let (_m, s) = open_service(name, SERVICE_QUERY_CONFIG).ok()?;
    let mut need = 0u32;
    // SAFETY: size query, then a buffer of that size (u64-aligned).
    unsafe {
        let _ = QueryServiceConfigW(s.0, None, 0, &mut need);
        let mut buf = vec![0u64; (need as usize).div_ceil(8).max(1)];
        let p = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
        QueryServiceConfigW(s.0, Some(p), (buf.len() * 8) as u32, &mut need).ok()?;
        Some((*p).dwStartType.0)
    }
}

pub fn set_service_automatic(name: &str) -> Result<(), String> {
    let (_m, s) = open_service(name, SERVICE_CHANGE_CONFIG)?;
    // SAFETY: SERVICE_NO_CHANGE for everything but the start type.
    unsafe {
        ChangeServiceConfigW(
            s.0,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            SERVICE_AUTO_START,
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            PCWSTR::null(),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    }
    .map_err(|e| format!("cannot set {name} to automatic: {e}"))
}

fn wait_state(s: &Sc, want: SERVICE_STATUS_CURRENT_STATE, secs: u64) -> bool {
    for _ in 0..secs * 4 {
        if status(s).is_some_and(|st| st.dwCurrentState == want) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// Starts the service and waits (up to 30 s) until it runs. Ok when it already ran.
pub fn start_service(name: &str) -> Result<(), String> {
    let (_m, s) = open_service(name, SERVICE_START | SERVICE_QUERY_STATUS)?;
    if status(&s).is_some_and(|st| st.dwCurrentState == SERVICE_RUNNING) {
        return Ok(());
    }
    // SAFETY: no arguments.
    if let Err(e) = unsafe { StartServiceW(s.0, None) } {
        // ERROR_SERVICE_ALREADY_RUNNING
        if e.code() != windows::Win32::Foundation::ERROR_SERVICE_ALREADY_RUNNING.to_hresult() {
            return Err(format!("cannot start {name}: {e}"));
        }
    }
    if wait_state(&s, SERVICE_RUNNING, 30) {
        Ok(())
    } else {
        Err(format!("{name} did not start"))
    }
}

/// Stops the service and, first, the services that depend on it (like `Stop-Service -Force`).
/// Returns whether it was running.
pub fn stop_service(name: &str) -> Result<bool, String> {
    let (_m, s) = open_service(
        name,
        SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS,
    )?;
    if !status(&s).is_some_and(|st| st.dwCurrentState != SERVICE_STOPPED) {
        return Ok(false);
    }
    for dep in dependents(&s) {
        let _ = stop_service(&dep);
    }
    let mut st = SERVICE_STATUS::default();
    // SAFETY: `st` is a valid out pointer.
    let _ = unsafe { ControlService(s.0, SERVICE_CONTROL_STOP, &mut st) };
    if wait_state(&s, SERVICE_STOPPED, 30) {
        Ok(true)
    } else {
        Err(format!("{name} did not stop"))
    }
}

fn dependents(s: &Sc) -> Vec<String> {
    let mut need = 0u32;
    let mut n = 0u32;
    // SAFETY: size query, then a buffer of that size; names are read before the buffer drops.
    unsafe {
        let _ = EnumDependentServicesW(s.0, SERVICE_ACTIVE, None, 0, &mut need, &mut n);
        if need == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u64; (need as usize).div_ceil(8)];
        let p = buf.as_mut_ptr() as *mut ENUM_SERVICE_STATUSW;
        if EnumDependentServicesW(s.0, SERVICE_ACTIVE, Some(p), (buf.len() * 8) as u32, &mut need, &mut n).is_err() {
            return Vec::new();
        }
        (0..n as usize)
            .map(|i| (*p.add(i)).lpServiceName.to_string().unwrap_or_default())
            .collect()
    }
}

/// Deletes a service (`sc delete`). Ok when it does not exist.
pub fn delete_service(name: &str) -> Result<(), String> {
    let Ok((_m, s)) = open_service(name, 0x10000 /* DELETE */) else {
        return if service_exists(name) {
            Err(format!("cannot open {name} for deletion"))
        } else {
            Ok(())
        };
    };
    // SAFETY: an open service handle.
    unsafe { DeleteService(s.0) }.map_err(|e| format!("cannot delete service {name}: {e}"))
}

// processes

/// Process ids whose image is `name` (with or without `.exe`, any case).
pub fn processes_named(name: &str) -> Vec<u32> {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    let want = name.trim_end_matches(".exe").to_ascii_lowercase() + ".exe";
    let mut out = Vec::new();
    // SAFETY: snapshot walk with a sized entry; the handle is closed.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            if from_wide(&e.szExeFile).to_ascii_lowercase() == want {
                out.push(e.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Ends every process named `name`; how many were ended.
pub fn kill_processes(name: &str) -> usize {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let mut n = 0;
    for pid in processes_named(name) {
        // SAFETY: a handle opened for termination only, closed after.
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                if TerminateProcess(h, 1).is_ok() {
                    n += 1;
                }
                let _ = CloseHandle(h);
            }
        }
    }
    n
}

// signatures and hashes

/// What `Get-AuthenticodeSignature` reported: its status word and the signer's subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub valid: bool,
    /// `Valid`, `NotSigned`, `HashMismatch`, `NotTrusted` or `UnknownError (0x...)`.
    pub status: String,
    /// X.500 subject, `CN=..., O=...`.
    pub signer: Option<String>,
}

/// Checks the Authenticode signature of a file (an exe, an MSI or a catalog).
pub fn signature(path: &Path) -> Signature {
    signature_of(path, None)
}

/// [`signature`] of the file behind `handle` (opened by the caller, who keeps it from being
/// replaced until it has used the file); `path` names it.
pub fn signature_of(path: &Path, handle: Option<HANDLE>) -> Signature {
    use windows::Win32::Security::Cryptography::{
        CERT_X500_NAME_STR, CertNameToStrW, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };
    use windows::Win32::Security::WinTrust::*;
    let p = wide(&path.to_string_lossy());
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(p.as_ptr()),
        hFile: handle.unwrap_or_default(),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        // no network: revocation is not checked, URLs come from the cache only
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `file` outlive both calls; the state is closed by the second call.
    unsafe {
        let r = WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut _);
        let mut signer = None;
        if !data.hWVTStateData.is_invalid() {
            let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
            if !prov.is_null() {
                let sg = WTHelperGetProvSignerFromChain(prov, 0, false, 0);
                if !sg.is_null() && !(*sg).pasCertChain.is_null() && (*sg).csCertChain > 0 {
                    let cert = (*(*sg).pasCertChain).pCert;
                    if !cert.is_null() && !(*cert).pCertInfo.is_null() {
                        let name = &(*(*cert).pCertInfo).Subject;
                        let enc = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;
                        let n = CertNameToStrW(enc, name, CERT_X500_NAME_STR, None);
                        let mut buf = vec![0u16; n as usize];
                        CertNameToStrW(enc, name, CERT_X500_NAME_STR, Some(&mut buf));
                        signer = Some(from_wide(&buf));
                    }
                }
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut _);
        let status = match r as u32 {
            0 => "Valid".to_string(),
            0x800B0100 => "NotSigned".into(),
            0x80096010 | 0x80091007 => "HashMismatch".into(),
            0x800B0109 | 0x800B0111 | 0x800B0004 => "NotTrusted".into(),
            c => format!("UnknownError (0x{c:08X})"),
        };
        Signature {
            valid: r == 0,
            status,
            signer,
        }
    }
}

/// Ok when `path` has a valid embedded Authenticode signature whose signer subject names
/// `org` (`O=<org>` or `CN=<org>`). Used before running a program outside System32.
pub fn signed_by(path: &Path, org: &str) -> Result<(), String> {
    signed_by_handle(path, None, org)
}

/// [`signed_by`] for a file the caller holds open (see [`signature_of`]).
pub fn signed_by_handle(path: &Path, handle: Option<HANDLE>, org: &str) -> Result<(), String> {
    let s = signature_of(path, handle);
    if !s.valid {
        return Err(format!("{}: signature {}", path.display(), s.status));
    }
    let subject = s.signer.unwrap_or_default();
    let ok = subject
        .split(", ")
        .any(|part| part == format!("O={org}") || part == format!("CN={org}") || part == format!("O=\"{org}\""));
    if ok {
        Ok(())
    } else {
        Err(format!("{}: signed by {subject}, not {org}", path.display()))
    }
}

/// SHA-256 of a file as upper-case hex (like `Get-FileHash`).
pub fn sha256_hex(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02X}")).collect())
}

/// Same length and bytes.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) if x.len() == y.len() => sha256_hex(a).ok() == sha256_hex(b).ok(),
        _ => false,
    }
}

/// Copies a file or a folder tree; returns the files written.
pub fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(d) = dst.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::copy(src, dst).map(|_| ())
    }
}

// registry

/// Which registry view to read under HKLM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Default,
    Wow64_32,
    Wow64_64,
}

fn rrf_view(v: View) -> REG_ROUTINE_FLAGS {
    match v {
        View::Default => REG_ROUTINE_FLAGS(0),
        View::Wow64_32 => RRF_SUBKEY_WOW6432KEY,
        View::Wow64_64 => RRF_SUBKEY_WOW6464KEY,
    }
}

fn sam_view(v: View) -> REG_SAM_FLAGS {
    match v {
        View::Default => REG_SAM_FLAGS(0),
        View::Wow64_32 => KEY_WOW64_32KEY,
        View::Wow64_64 => KEY_WOW64_64KEY,
    }
}

/// A REG_SZ / REG_EXPAND_SZ value, or None.
pub fn reg_string(root: HKEY, subkey: &str, value: &str, view: View) -> Option<String> {
    let k = wide(subkey);
    let v = wide(value);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | rrf_view(view);
    let mut len = 0u32;
    // SAFETY: size query, then a buffer of that size.
    unsafe {
        if RegGetValueW(root, PCWSTR(k.as_ptr()), PCWSTR(v.as_ptr()), flags, None, None, Some(&mut len)) != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
        let mut len = (buf.len() * 2) as u32;
        if RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut len),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        Some(from_wide(&buf))
    }
}

pub fn reg_dword(root: HKEY, subkey: &str, value: &str, view: View) -> Option<u32> {
    let k = wide(subkey);
    let v = wide(value);
    let mut d = 0u32;
    let mut len = 4u32;
    // SAFETY: a DWORD-sized out buffer.
    let r = unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_DWORD | rrf_view(view),
            None,
            Some(&mut d as *mut u32 as *mut _),
            Some(&mut len),
        )
    };
    (r == ERROR_SUCCESS).then_some(d)
}

/// The value exists (any type).
pub fn reg_value_exists(root: HKEY, subkey: &str, value: &str) -> bool {
    let k = wide(subkey);
    let v = wide(value);
    // SAFETY: existence query only.
    unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            windows::Win32::System::Registry::RRF_RT_ANY,
            None,
            None,
            None,
        ) == ERROR_SUCCESS
    }
}

/// Deletes one value; Ok when it was not there.
pub fn reg_delete_value(root: HKEY, subkey: &str, value: &str) -> Result<(), String> {
    // the registry is shared by every copy: a side-by-side test copy (TETHERLY_INSTANCE) only reads
    if crate::instance::active() {
        return Ok(());
    }
    let k = wide(subkey);
    let v = wide(value);
    // SAFETY: plain registry call.
    let r = unsafe { RegDeleteKeyValueW(root, PCWSTR(k.as_ptr()), PCWSTR(v.as_ptr())) };
    if r == ERROR_SUCCESS || r.0 == 2 {
        Ok(())
    } else {
        Err(format!("cannot delete {subkey}\\{value}: error {}", r.0))
    }
}

/// Names of the subkeys of `subkey`.
pub fn reg_subkeys(root: HKEY, subkey: &str, view: View) -> Vec<String> {
    let k = wide(subkey);
    let mut h = HKEY::default();
    let mut out = Vec::new();
    // SAFETY: the key is closed below; names are copied out of a stack buffer.
    unsafe {
        if RegOpenKeyExW(root, PCWSTR(k.as_ptr()), None, KEY_READ | sam_view(view), &mut h) != ERROR_SUCCESS {
            return out;
        }
        let mut i = 0;
        loop {
            let mut buf = [0u16; 256];
            let mut n = buf.len() as u32;
            if RegEnumKeyExW(h, i, Some(PWSTR(buf.as_mut_ptr())), &mut n, None, None, None, None) != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..n as usize]));
            i += 1;
        }
        let _ = RegCloseKey(h);
    }
    out
}

/// A System Restore point (`SRSetRestorePointW`, begin and end), like `Checkpoint-Computer`.
/// Windows skips it when one was made in the last 24 hours, and fails it when System Restore is
/// off on the system drive (this does not turn it on).
pub fn create_restore_point(description: &str) -> Result<(), String> {
    use windows::Win32::System::Restore::*;
    let mut desc = [0u16; 256];
    for (d, c) in desc.iter_mut().zip(description.encode_utf16().take(255)) {
        *d = c;
    }
    let mut info = RESTOREPOINTINFOW {
        dwEventType: BEGIN_SYSTEM_CHANGE,
        dwRestorePtType: MODIFY_SETTINGS,
        llSequenceNumber: 0,
        szDescription: desc,
    };
    let mut st = STATEMGRSTATUS::default();
    // SAFETY: both structs are valid for the calls.
    unsafe {
        if !SRSetRestorePointW(&info, &mut st).as_bool() {
            let code = st.nStatus.0;
            return Err(if code == 1058 {
                "System Restore is off on the system drive".into()
            } else {
                format!("restore point failed (error {code})")
            });
        }
        info.dwEventType = END_SYSTEM_CHANGE;
        info.llSequenceNumber = st.llSequenceNumber;
        let _ = SRSetRestorePointW(&info, &mut st);
    }
    Ok(())
}

/// Closes a raw handle when dropped.
pub struct OwnedHandle(pub HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: a handle we own.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_probes() {
        // the Windows Update service always exists; a made-up one never does
        assert_ne!(service_state("wuauserv"), ServiceState::Missing);
        assert_eq!(service_state("tetherly-no-such-service"), ServiceState::Missing);
        assert!(service_start_type("wuauserv").is_some());
        assert!(!processes_named("System").is_empty() || !processes_named("explorer").is_empty());
        let notepad = system_root().join("System32").join("notepad.exe");
        if notepad.exists() {
            let s = signature(&notepad);
            // in-box files are catalog-signed, not embedded: either answer is a real status
            assert!(!s.status.is_empty());
        }
        assert!(reg_string(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "ProductName",
            View::Default
        )
        .is_some());
        assert!(!reg_subkeys(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft", View::Default).is_empty());
    }

    #[test]
    fn hashes_files() {
        let d = std::env::temp_dir().join(format!("tw-sys-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a"), b"abc").unwrap();
        std::fs::write(d.join("b"), b"abc").unwrap();
        assert_eq!(
            sha256_hex(&d.join("a")).unwrap(),
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );
        assert!(same_file(&d.join("a"), &d.join("b")));
        copy_tree(&d.join("a"), &d.join("x").join("c")).unwrap();
        assert!(d.join("x").join("c").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
