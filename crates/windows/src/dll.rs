//! Safe DLL loading for the whole process.
//!
//! [`harden_process`] runs first thing in `main`: DLLs then resolve only from System32 and the
//! exe's folder (never PATH or the current directory). DLLs Tetherly ships next to the exe load
//! through [`load_app_dll`], which refuses one a portable copy in Downloads could have been
//! handed: it must carry its publisher's signature, or sit in a folder only an installer
//! writes (Program Files, or the per-user install folder).

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    LOAD_LIBRARY_SEARCH_USER_DIRS, LoadLibraryExW, SetDefaultDllDirectories, SetDllDirectoryW,
};

/// No DLL from PATH or the current directory, for this process and the libraries it loads.
/// Call before anything else loads a DLL.
pub fn harden_process() -> Result<(), String> {
    // SAFETY: process-wide loader settings with constant arguments.
    unsafe {
        // "" takes the current directory out of the legacy LoadLibrary search
        SetDllDirectoryW(windows::core::w!("")).map_err(|e| format!("SetDllDirectoryW: {e}"))?;
        SetDefaultDllDirectories(
            LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_USER_DIRS,
        )
        .map_err(|e| format!("SetDefaultDllDirectories: {e}"))
    }
}

/// libusb-win32's Authenticode signer (libusb0.dll).
pub const LIBUSB_SIGNER: &str = "DonTech ApS";

/// Who may have built a DLL Tetherly loads from its own folders.
#[derive(Clone, Copy, Debug)]
pub enum Publisher {
    /// Built with Tetherly: same signer as tetherly.exe, or an installer-written folder.
    Tetherly,
    /// A third party's signed DLL (signer `O=`/`CN=`); anything else is refused.
    Signed(&'static str),
}

fn norm(p: &Path) -> String {
    let s = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = s.to_string_lossy().to_ascii_lowercase();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    s.trim_end_matches('\\').to_string()
}

fn under(path: &Path, dir: &Path) -> bool {
    let (p, d) = (norm(path), norm(dir));
    !d.is_empty() && p.len() > d.len() && p.starts_with(&d) && p.as_bytes()[d.len()] == b'\\'
}

/// Folders only an installer (or an administrator) writes, plus build trees in development.
fn trusted_dirs() -> Vec<PathBuf> {
    use crate::setup::sys;
    let mut v = vec![sys::program_files(), sys::program_files_x86()];
    if let Some(user_programs) = user_known_folder(&windows::Win32::UI::Shell::FOLDERID_UserProgramFiles) {
        v.push(user_programs);
    }
    // the NSIS per-user install folder ($LOCALAPPDATA\Tetherly)
    if let Some(local) = user_known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData) {
        v.push(local.join("Tetherly"));
    }
    // build trees fixed at compile time, never read from the environment at run time
    if let Some(t) = option_env!("CARGO_TARGET_DIR") {
        v.push(PathBuf::from(t));
    }
    // the repo root: target\ and the native build outputs under crates\
    v.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(".."));
    v
}

fn user_known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the buffer is freed once copied.
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

fn subject_org(subject: &str) -> Option<&str> {
    subject.split(", ").find_map(|p| p.strip_prefix("O="))
}

/// Ok when `path` may be loaded as `who`'s DLL; Err says why not.
pub fn check_app_dll(path: &Path, who: Publisher) -> Result<(), String> {
    use crate::setup::sys::{signature, signed_by};
    match who {
        Publisher::Signed(org) => signed_by(path, org),
        Publisher::Tetherly => {
            if trusted_dirs().iter().any(|d| under(path, d)) {
                return Ok(());
            }
            // a signed release: the DLL carries the exe's own signer
            let exe = std::env::current_exe().map(|e| signature(&e)).ok();
            let dll = signature(path);
            let org = |s: &crate::setup::sys::Signature| {
                if s.valid { s.signer.as_deref().and_then(subject_org).map(str::to_string) } else { None }
            };
            if let (Some(a), Some(b)) = (exe.as_ref().and_then(org), org(&dll)) {
                if a == b {
                    return Ok(());
                }
            }
            Err(format!(
                "{} is not in an install folder and not signed like tetherly.exe; install Tetherly instead of running a copy",
                path.display()
            ))
        }
    }
}

/// [`check_app_dll`], then loads it; its own dependencies resolve from its folder and System32.
pub fn load_app_dll(path: &Path, who: Publisher) -> Result<HMODULE, String> {
    check_app_dll(path, who)?;
    let p = windows::core::HSTRING::from(path.as_os_str());
    // SAFETY: loads a checked absolute path.
    unsafe { LoadLibraryExW(&p, None, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("cannot load {}: {e}", path.display()))
}

/// A vendor DLL from System32 only (never PATH or the app folder), loaded only after its
/// embedded Authenticode signature checks out and names `org` as the signer. The file is held
/// open, unshareable for writing, from the check until it is mapped.
pub fn load_signed_system_dll(name: &str, org: &str) -> Result<HMODULE, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    const FILE_SHARE_READ: u32 = 1;
    let path = crate::setup::sys::system32().join(name);
    let pin = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)
        .map_err(|e| format!("{name} not found in System32 ({e})"))?;
    let h = windows::Win32::Foundation::HANDLE(pin.as_raw_handle());
    crate::setup::sys::signed_by_handle(&path, Some(h), org).map_err(|e| format!("refusing {name}: {e}"))?;
    let p = windows::core::HSTRING::from(path.as_os_str());
    // SAFETY: an absolute System32 path whose signature was just checked; `pin` keeps it.
    let m = unsafe { LoadLibraryExW(&p, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("cannot load {name}: {e}"));
    drop(pin);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dll_in_downloads_is_refused_unless_signed() {
        let downloads = user_known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads).unwrap();
        // a planted copy next to a portable tetherly.exe
        let planted = downloads.join("TetherlyPortableTest").join("tetherfs_volume.dll");
        assert!(check_app_dll(&planted, Publisher::Tetherly).is_err());
        assert!(check_app_dll(&planted, Publisher::Signed("DonTech ApS")).is_err());
    }

    #[test]
    fn install_folders_are_trusted_and_prefixes_are_whole_names() {
        let pf = crate::setup::sys::program_files();
        assert!(under(&pf.join("Tetherly").join("x.dll"), &pf));
        assert!(!under(Path::new(&format!("{}Evil\\x.dll", pf.display())), &pf));
        assert!(check_app_dll(&pf.join("Tetherly").join("x.dll"), Publisher::Tetherly).is_ok());
    }

    #[test]
    fn an_unsigned_or_wrongly_signed_system_dll_is_refused() {
        // kernel32 carries Microsoft's embedded signature: the right signer loads, any other is refused
        assert!(load_signed_system_dll("kernel32.dll", "Microsoft Corporation").is_ok());
        assert!(load_signed_system_dll("kernel32.dll", "NVIDIA Corporation").is_err());
        assert!(load_signed_system_dll("no-such-tetherly.dll", "X").is_err());
    }

    #[test]
    fn system_dlls_pass_a_signer_check_for_their_publisher_only() {
        let k = crate::setup::sys::system32().join("kernel32.dll");
        assert!(check_app_dll(&k, Publisher::Signed("Nobody In Particular")).is_err());
    }
}
