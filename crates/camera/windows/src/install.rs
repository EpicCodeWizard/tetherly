//! `camera install` / `camera uninstall` (elevated): copy the DLLs to Program Files, register them.

use crate::log::hr_text;
use crate::options::InstallArgs;
use crate::vcam::{DS_FILTER_CLSID, VIDEO_INPUT_CATEGORY, exe_dir, native_build_dir};
use camera_ipc::names::wide;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::{HRESULT, PCWSTR};

fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::*;
    use windows::Win32::System::Threading::*;
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            Some(&mut e as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(tok);
        ok && e.TokenIsElevated != 0
    }
}

use tetherly_windows::setup::sys;

// known folders and GetSystemDirectoryW, never environment variables
fn camerafy_dir(x86: bool) -> PathBuf {
    if x86 { sys::program_files_x86() } else { sys::program_files() }.join("camerafy")
}

struct Plan {
    dry: bool,
}

/// Same length and bytes; an in-place DLL is not copied again (it is usually loaded).
pub fn same_file(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = match fa.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n == 0 {
            return true;
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

impl Plan {
    fn step(&self, what: &str) {
        info!("{}{what}", if self.dry { "would: " } else { "" });
    }

    fn net_stop(&self, svc: &str) {
        self.step(&format!("net stop {svc}"));
        if !self.dry {
            let _ = Command::new(sys::system32().join("net.exe"))
                .args(["stop", svc])
                .output();
        }
    }

    /// The Frame Server or a camera app may hold the old DLL: stop the services once and retry.
    fn install_file(&self, src: &Path, dst_dir: &Path) -> bool {
        let dst = dst_dir.join(src.file_name().unwrap());
        if same_file(src, &dst) {
            self.step(&format!("{} is already in place", dst.display()));
            return true;
        }
        self.step(&format!("copy {} -> {}", src.display(), dst.display()));
        if self.dry {
            return true;
        }
        if std::fs::copy(src, &dst).is_ok() {
            return true;
        }
        info!(
            "{} is in use; stopping the Windows Camera Frame Server and retrying...",
            src.file_name().unwrap().to_string_lossy()
        );
        self.net_stop("FrameServerMonitor");
        self.net_stop("FrameServer");
        if std::fs::copy(src, &dst).is_ok() || same_file(src, &dst) {
            return true;
        }
        // still loaded somewhere: a loaded DLL can be renamed, so move it aside, copy the new
        // one in and delete the old one at the next restart
        let aside = dst.with_extension(format!("old-{}", std::process::id()));
        if std::fs::rename(&dst, &aside).is_ok() {
            if std::fs::copy(src, &dst).is_ok() {
                use windows::Win32::Storage::FileSystem::{
                    MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW,
                };
                let w = wide(&aside.to_string_lossy());
                // SAFETY: `w` is a NUL-terminated path that outlives the call.
                let _ = unsafe {
                    MoveFileExW(
                        PCWSTR(w.as_ptr()),
                        PCWSTR::null(),
                        MOVEFILE_DELAY_UNTIL_REBOOT,
                    )
                };
                info!(
                    "{} was in use: the old copy was moved aside and is removed at the next restart. Apps that had it open keep the old one until they close.",
                    dst.display()
                );
                return true;
            }
            let _ = std::fs::rename(&aside, &dst);
        }
        error!(
            "cannot replace {} (close every app using a camera and retry)",
            dst.display()
        );
        false
    }

    fn call_server(&self, dll: &Path, export: &'static str) -> Result<(), String> {
        self.step(&format!("{export} in {}", dll.display()));
        if self.dry {
            return Ok(());
        }
        let dll = dll.to_path_buf();
        std::thread::spawn(move || unsafe {
            use windows::Win32::System::Com::*;
            use windows::Win32::System::LibraryLoader::*;
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            // elevated: only a DLL from an install folder (or signed like the exe)
            let r = match tetherly_windows::dll::load_app_dll(&dll, tetherly_windows::dll::Publisher::Tetherly) {
                Err(e) => Err(e),
                Ok(m) => {
                    let name = format!("{export}\0");
                    let r = match GetProcAddress(m, windows::core::PCSTR(name.as_ptr())) {
                        None => Err(format!("{} lacks {export}", dll.display())),
                        Some(f) => {
                            let f: unsafe extern "system" fn() -> HRESULT = std::mem::transmute(f);
                            let hr = f();
                            if hr.is_ok() {
                                Ok(())
                            } else {
                                Err(format!("{export}: {}", hr_text(hr.0)))
                            }
                        }
                    };
                    let _ = windows::Win32::Foundation::FreeLibrary(m);
                    r
                }
            };
            if init {
                CoUninitialize();
            }
            r
        })
        .join()
        .unwrap_or_else(|_| Err("registration thread failed".into()))
    }

    fn regsvr32_wow64(&self, dll: &Path, unregister: bool) -> Result<(), String> {
        let exe = sys::syswow64().join("regsvr32.exe");
        let mut args = vec!["/s".to_string()];
        if unregister {
            args.push("/u".into());
        }
        args.push(dll.to_string_lossy().into_owned());
        self.step(&format!("{} {}", exe.display(), args.join(" ")));
        if self.dry {
            return Ok(());
        }
        let st = Command::new(&exe)
            .args(&args)
            .status()
            .map_err(|e| e.to_string())?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("regsvr32 exited with {}", st.code().unwrap_or(-1)))
        }
    }
}

fn find(dir: &Option<String>, defaults: &[PathBuf], file: &str) -> Option<PathBuf> {
    match dir {
        Some(d) => Some(Path::new(d).join(file)).filter(|p| p.exists()),
        None => defaults.iter().map(|d| d.join(file)).find(|p| p.exists()),
    }
}

pub fn install(a: &InstallArgs) -> i32 {
    if !a.dry_run && !is_elevated() {
        error!("run this from an elevated prompt (Run as administrator).");
        return 1;
    }
    let plan = Plan { dry: a.dry_run };
    let d64 = [exe_dir(), native_build_dir("x64")];
    let d86 = [exe_dir().join("x86"), native_build_dir("x86")];
    let Some(mf) = find(&a.x64_dir, &d64[..1], "camerafy_mf.dll") else {
        error!(
            "camerafy_mf.dll not found next to camera.exe (or in --x64-dir). Build first: cargo build --release"
        );
        return 1;
    };
    let Some(ds64) = find(&a.x64_dir, &d64, "camerafy_ds.dll") else {
        error!("camerafy_ds.dll (x64) not found. Build first: native\\ds_filter\\build.cmd");
        return 1;
    };
    let ds86 = find(&a.x86_dir, &d86, "camerafy_ds.dll");
    let dst64 = camerafy_dir(false);
    let dst86 = camerafy_dir(true);
    for d in [&dst64, &dst86] {
        plan.step(&format!("mkdir {}", d.display()));
        if !a.dry_run {
            let _ = std::fs::create_dir_all(d);
        }
    }
    if !plan.install_file(&mf, &dst64) || !plan.install_file(&ds64, &dst64) {
        return 1;
    }
    match &ds86 {
        Some(p) => {
            if !plan.install_file(p, &dst86) {
                return 1;
            }
        }
        None => warn!(
            "no x86 build of camerafy_ds.dll; 32-bit DirectShow apps will not see the camera."
        ),
    }
    if let Err(e) = plan.call_server(&dst64.join("camerafy_mf.dll"), "DllRegisterServer") {
        error!("registering camerafy_mf.dll failed: {e}");
        return 1;
    }
    if let Err(e) = plan.call_server(&dst64.join("camerafy_ds.dll"), "DllRegisterServer") {
        error!("registering x64 camerafy_ds.dll failed: {e}");
        return 1;
    }
    let x86 = dst86.join("camerafy_ds.dll");
    if (ds86.is_some() || x86.exists())
        && let Err(e) = plan.regsvr32_wow64(&x86, false)
    {
        error!("registering x86 camerafy_ds.dll failed: {e}");
        return 1;
    }
    info!("registered:");
    info!(
        "  {}   (Media Foundation virtual camera source)",
        dst64.join("camerafy_mf.dll").display()
    );
    info!(
        "  {}   (DirectShow filter, 64-bit)",
        dst64.join("camerafy_ds.dll").display()
    );
    if ds86.is_some() {
        info!("  {}   (DirectShow filter, 32-bit)", x86.display());
    }
    info!("Now run camera.exe (no admin needed).");
    0
}

pub fn uninstall(a: &InstallArgs) -> i32 {
    if !a.dry_run && !is_elevated() {
        error!("run this from an elevated prompt (Run as administrator).");
        return 1;
    }
    let plan = Plan { dry: a.dry_run };
    let dst64 = camerafy_dir(false);
    let dst86 = camerafy_dir(true);
    let (mf, ds64, ds86) = (
        dst64.join("camerafy_mf.dll"),
        dst64.join("camerafy_ds.dll"),
        dst86.join("camerafy_ds.dll"),
    );
    if mf.exists() || a.dry_run {
        let _ = plan.call_server(&mf, "DllUnregisterServer");
    }
    if ds64.exists() || a.dry_run {
        let _ = plan.call_server(&ds64, "DllUnregisterServer");
    }
    if ds86.exists() || a.dry_run {
        let _ = plan.regsvr32_wow64(&ds86, true);
    }
    for view in [
        r"Software\Classes\CLSID",
        r"Software\Classes\WOW6432Node\CLSID",
    ] {
        let key = format!(r"{view}\{VIDEO_INPUT_CATEGORY}\Instance\{DS_FILTER_CLSID}");
        plan.step(&format!(r"reg delete HKCU\{key}"));
        if !a.dry_run {
            let k = wide(&key);
            unsafe {
                use windows::Win32::System::Registry::*;
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
            }
        }
    }
    plan.net_stop("FrameServerMonitor");
    plan.net_stop("FrameServer");
    for f in [&mf, &ds64, &ds86] {
        plan.step(&format!("delete {}", f.display()));
        if !a.dry_run {
            let _ = std::fs::remove_file(f);
        }
    }
    for d in [&dst64, &dst86] {
        plan.step(&format!("rmdir {}", d.display()));
        if !a.dry_run {
            let _ = std::fs::remove_dir(d);
        }
    }
    info!("unregistered.");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_file_compares_bytes() {
        let dir = std::env::temp_dir().join(format!("camera-same-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = (dir.join("a.dll"), dir.join("b.dll"), dir.join("c.dll"));
        let big: Vec<u8> = (0..200_000u32).map(|i| (i * 7) as u8).collect();
        std::fs::write(&a, &big).unwrap();
        std::fs::write(&b, &big).unwrap();
        let mut other = big.clone();
        other[150_000] ^= 1;
        std::fs::write(&c, &other).unwrap();
        assert!(same_file(&a, &b));
        assert!(!same_file(&a, &c));
        assert!(!same_file(&a, &dir.join("missing.dll")));
        // an in-place DLL is not copied again, so a dry run plans no copy for it
        let plan = Plan { dry: true };
        assert!(plan.install_file(&a, &dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
