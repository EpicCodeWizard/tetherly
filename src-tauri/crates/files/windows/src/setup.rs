//! File drive setup (was `postinstall.ps1` / `postuninstall.ps1`): the volume DLL, folder icons
//! and WinFsp installer next to the exe, and WinFsp itself from the bundled, hash- and
//! signature-checked MSI (Windows Installer API, no msiexec). The wireless speed test's firewall
//! rules are gone (netbench is a test tool now); rules an older setup added are still removed on
//! uninstall. Undo record: `%LOCALAPPDATA%\Tetherly\postinstall\files-windows.json` (same file and
//! keys as the script). Apple Mobile Device Service is checked, never touched.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tetherly_windows::setup::sys::{self, View};
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step, firewall, run_steps};
use windows::core::HSTRING;

use crate::volume::{DLL_NAME, VolumeDll};

pub const MSI_NAME: &str = "winfsp-2.1.25156.msi";
pub const MSI_SHA256: &str = "073A70E00F77423E34BED98B86E600DEF93393BA5822204FAC57A29324DB9F7A";
pub const MSI_SIGNER: &str = "NAVIMATICS LLC";
/// Rules an older setup added for the wireless speed test (`<name> TCP`, `<name> UDP`).
pub const OLD_FIREWALL_NAME: &str = "Tether netbench (files-windows)";

pub const COPY_FILES: Step = Step {
    id: "copy",
    title: "Copy the volume DLL, folder icons and WinFsp installer next to the exe",
    admin: false,
};
pub const INSTALL_WINFSP: Step = Step {
    id: "winfsp",
    title: "Install WinFsp from the bundled installer (runtime only)",
    admin: true,
};
pub const REMOVE_FILES: Step = Step {
    id: "remove-copied",
    title: "Remove the copied files",
    admin: false,
};
pub const REMOVE_FIREWALL: Step = Step {
    id: "remove-firewall",
    title: "Remove the wireless speed test firewall rules",
    admin: true,
};
pub const UNINSTALL_WINFSP: Step = Step {
    id: "uninstall-winfsp",
    title: "Uninstall WinFsp (shared)",
    admin: true,
};

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub copied: Vec<String>,
    pub winfsp_installed: bool,
    pub firewall: bool,
}

fn state_path() -> Option<PathBuf> {
    sys::local_app_data().map(|d| d.join("Tetherly").join("postinstall").join("files-windows.json"))
}

pub fn load_state() -> Option<State> {
    let t = std::fs::read_to_string(state_path()?).ok()?;
    Some(serde_json::from_str(t.trim_start_matches('\u{feff}')).unwrap_or_default())
}

fn save_state(s: &State) {
    if let Some(p) = state_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, serde_json::to_string_pretty(s).unwrap_or_default());
    }
}

fn source_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// What must be next to the exe, relative to it.
pub fn support_files() -> [String; 3] {
    [
        DLL_NAME.to_string(),
        r"resources\icons".to_string(),
        format!(r"third_party\winfsp\{MSI_NAME}"),
    ]
}

/// Where a support file comes from in a developer build.
fn source_of(rel: &str) -> Option<PathBuf> {
    let p = if rel == DLL_NAME {
        source_dir().join(r"native\build").join(DLL_NAME)
    } else {
        source_dir().join(rel)
    };
    p.exists().then_some(p)
}

/// The bundled installer: next to the exe, the installer's setup folder, then the source tree.
pub fn msi_path() -> Option<PathBuf> {
    let exe = sys::exe_dir();
    sys::find_in(
        &[
            exe.join(r"third_party\winfsp"),
            exe.join(r"setup\files-windows\third_party\winfsp"),
            source_dir().join(r"third_party\winfsp"),
        ],
        MSI_NAME,
    )
}

/// "" when the installer is the one we ship (hash and NAVIMATICS signature), else why not.
pub fn verify_msi(path: &Path) -> String {
    if !path.exists() {
        return format!("not found at {}", path.display());
    }
    match sys::sha256_hex(path) {
        Ok(h) if h == MSI_SHA256 => {}
        Ok(h) => return format!("hash {h} does not match the bundled one"),
        Err(e) => return e,
    }
    let s = sys::signature(path);
    if !s.valid {
        return format!("signature is {}", s.status);
    }
    let signer = s.signer.unwrap_or_default();
    if !signer.to_ascii_uppercase().contains(MSI_SIGNER) {
        return format!("signed by {signer}");
    }
    String::new()
}

/// WinFsp's runtime is installed (its x64 DLL under the registered install folder).
pub fn winfsp_installed() -> bool {
    sys::reg_string(sys::HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\WinFsp", "InstallDir", View::Default)
        .is_some_and(|d| Path::new(&d).join(r"bin\winfsp-x64.dll").exists())
}

/// Read-only: the install checks of the phone test plus the installer and Apple's service.
pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    let dir = sys::exe_dir();
    let dll_path = dir.join(DLL_NAME);
    let dll = VolumeDll::load_from(&dll_path);
    r.push(
        "volume-dll",
        "Volume DLL",
        dll.is_ok(),
        true,
        match &dll {
            Ok(_) => format!("{} loads", dll_path.display()),
            Err(e) => format!("{e}; run Set up"),
        },
    );
    let wf = dll.as_ref().map(|d| d.winfsp_load()).unwrap_or(false) || winfsp_installed();
    r.push(
        "winfsp",
        "WinFsp runtime",
        wf,
        true,
        if wf { "WinFsp is installed" } else { "WinFsp is missing; run Set up" },
    );
    let icons = std::fs::read_dir(dir.join(r"resources\icons"))
        .map(|rd| rd.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "ico")).count())
        .unwrap_or(0);
    r.push(
        "icons",
        "Folder icons",
        icons > 0,
        true,
        if icons > 0 {
            format!("{icons} icons in resources\\icons")
        } else {
            "resources\\icons missing next to the exe; run Set up".into()
        },
    );
    if !winfsp_installed() {
        let why = msi_path().map_or_else(|| format!("{MSI_NAME} not found"), |p| verify_msi(&p));
        r.push(
            "winfsp-msi",
            "Bundled WinFsp installer",
            why.is_empty(),
            true,
            if why.is_empty() { "signed by NAVIMATICS LLC, hash matches".into() } else { why },
        );
    }
    let amds = sys::service_exists("Apple Mobile Device Service") || sys::tcp_listening(27015, 1000);
    r.push(
        "apple-service",
        "Apple Mobile Device Service",
        amds,
        true,
        if amds {
            "shared, usbmux answers on 127.0.0.1:27015"
        } else {
            "install Apple Devices from the Microsoft Store (or iTunes)"
        },
    );
    r
}

pub fn needs_admin() -> bool {
    !winfsp_installed()
}

pub fn copy_support_files(_o: &Opts, log: &Log) -> Outcome {
    let dir = sys::exe_dir();
    let need: Vec<String> = support_files().into_iter().filter(|r| !dir.join(r).exists()).collect();
    if need.is_empty() {
        return Outcome::AlreadyDone("every file is next to the exe".into());
    }
    let mut st = load_state().unwrap_or_default();
    let mut missing = Vec::new();
    for rel in &need {
        let Some(src) = source_of(rel) else {
            log.line(format!("cannot copy {rel}: build it first (cargo build --release)"));
            missing.push(rel.clone());
            continue;
        };
        let dst = dir.join(rel);
        if let Err(e) = sys::copy_tree(&src, &dst) {
            return Outcome::Failed(format!("cannot copy {rel}: {e}"));
        }
        st.copied.push(dst.display().to_string());
        save_state(&st);
        log.line(format!("copied {rel}"));
    }
    if missing.is_empty() {
        Outcome::Done(format!("copied {}", need.join(", ")))
    } else {
        Outcome::Failed(format!("not found to copy: {}", missing.join(", ")))
    }
}

/// msiexec `/i <msi> /qn /norestart ADDLOCAL=F.Core`, through `MsiInstallProductW`. Admin.
pub fn install_winfsp(_o: &Opts, log: &Log) -> Outcome {
    use windows::Win32::System::ApplicationInstallationAndServicing::{
        INSTALLUILEVEL_NONE, MsiInstallProductW, MsiSetInternalUI,
    };
    if winfsp_installed() {
        return Outcome::AlreadyDone("WinFsp is installed".into());
    }
    let Some(msi) = msi_path() else {
        return Outcome::Failed(format!("the WinFsp installer {MSI_NAME} is not next to the exe"));
    };
    let why = verify_msi(&msi);
    if !why.is_empty() {
        return Outcome::Failed(format!("not installing WinFsp: the installer {why}"));
    }
    log.line(format!("installing {}", msi.display()));
    // SAFETY: plain Windows Installer calls with NUL-terminated strings that outlive them.
    let rc = unsafe {
        MsiSetInternalUI(INSTALLUILEVEL_NONE, None);
        MsiInstallProductW(
            &HSTRING::from(msi.as_os_str()),
            &HSTRING::from("ADDLOCAL=F.Core REBOOT=ReallySuppress"),
        )
    };
    match rc {
        0 | 3010 => {
            let mut st = load_state().unwrap_or_default();
            st.winfsp_installed = true;
            save_state(&st);
            Outcome::Done(if rc == 3010 {
                "WinFsp installed; a restart is recommended".into()
            } else {
                "WinFsp installed".into()
            })
        }
        1602 | 1223 => Outcome::Failed("the WinFsp install was cancelled".into()),
        c => Outcome::Failed(format!("the WinFsp installer failed (exit {c})")),
    }
}

/// The script's order: copy, then WinFsp. Each step runs even when the one before failed.
pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    run_steps(
        log,
        false,
        vec![
            (&COPY_FILES, Box::new(|| copy_support_files(o, log))),
            (&INSTALL_WINFSP, Box::new(|| install_winfsp(o, log))),
        ],
    )
}

pub fn remove_copied_files(_o: &Opts, log: &Log) -> Outcome {
    let mut st = load_state().unwrap_or_default();
    if st.copied.is_empty() {
        return Outcome::Skipped("setup copied nothing".into());
    }
    for f in &st.copied {
        let p = Path::new(f);
        let r = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
        if r.is_ok() {
            log.line(format!("removed {f}"));
        }
    }
    st.copied.clear();
    save_state(&st);
    Outcome::Done("copied files removed".into())
}

pub fn remove_old_firewall_rules(_o: &Opts, _log: &Log) -> Outcome {
    let mut st = load_state().unwrap_or_default();
    if !st.firewall {
        return Outcome::Skipped("setup added no firewall rules".into());
    }
    let mut n = 0;
    for suffix in ["TCP", "UDP"] {
        match firewall::remove_rules(&format!("{OLD_FIREWALL_NAME} {suffix}")) {
            Ok(k) => n += k,
            Err(e) => return Outcome::Failed(e),
        }
    }
    st.firewall = false;
    save_state(&st);
    Outcome::Done(format!("{n} firewall rules removed"))
}

/// The WinFsp product code from the uninstall entries (64- and 32-bit views).
pub fn winfsp_product_code() -> Option<String> {
    let base = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    for view in [View::Wow64_32, View::Wow64_64] {
        for k in sys::reg_subkeys(sys::HKEY_LOCAL_MACHINE, base, view) {
            let name = sys::reg_string(sys::HKEY_LOCAL_MACHINE, &format!(r"{base}\{k}"), "DisplayName", view);
            if name.is_some_and(|n| n.starts_with("WinFsp")) {
                return Some(k);
            }
        }
    }
    None
}

/// Only with `remove_shared` and only when setup installed it. Admin.
pub fn uninstall_winfsp(o: &Opts, log: &Log) -> Outcome {
    use windows::Win32::System::ApplicationInstallationAndServicing::{
        INSTALLLEVEL_DEFAULT, INSTALLSTATE_ABSENT, INSTALLUILEVEL_NONE, MsiConfigureProductExW, MsiSetInternalUI,
    };
    let mut st = load_state().unwrap_or_default();
    if !st.winfsp_installed {
        return Outcome::Skipped("setup did not install WinFsp".into());
    }
    if !o.remove_shared {
        return Outcome::Skipped("WinFsp stays (shared); remove shared components to uninstall it".into());
    }
    let Some(code) = winfsp_product_code() else {
        st.winfsp_installed = false;
        save_state(&st);
        return Outcome::AlreadyDone("WinFsp is not installed".into());
    };
    log.line(format!("uninstalling WinFsp {code}"));
    // SAFETY: plain Windows Installer calls with NUL-terminated strings that outlive them.
    let rc = unsafe {
        MsiSetInternalUI(INSTALLUILEVEL_NONE, None);
        MsiConfigureProductExW(
            &HSTRING::from(code.as_str()),
            INSTALLLEVEL_DEFAULT,
            INSTALLSTATE_ABSENT,
            &HSTRING::from("REBOOT=ReallySuppress"),
        )
    };
    if rc == 0 || rc == 3010 {
        st.winfsp_installed = false;
        save_state(&st);
        Outcome::Done("WinFsp removed".into())
    } else {
        Outcome::Failed(format!("WinFsp uninstall failed (exit {rc})"))
    }
}

/// Copied files, the old firewall rules, then WinFsp (when asked). The record goes once
/// nothing is left in it.
pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    if load_state().is_none() {
        log.line("nothing to undo (setup left no record)");
        return Ok(());
    }
    let r = run_steps(
        log,
        false,
        vec![
            (&REMOVE_FILES, Box::new(|| remove_copied_files(o, log))),
            (&REMOVE_FIREWALL, Box::new(|| remove_old_firewall_rules(o, log))),
            (&UNINSTALL_WINFSP, Box::new(|| uninstall_winfsp(o, log))),
        ],
    );
    let st = load_state().unwrap_or_default();
    if st.copied.is_empty() && !st.firewall && !st.winfsp_installed
        && let Some(p) = state_path()
    {
        let _ = std::fs::remove_file(p);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_reads_the_scripts_json() {
        let s: State = serde_json::from_str(r#"{"copied":["C:\\a"],"winfspInstalled":true,"firewall":false}"#).unwrap();
        assert_eq!(s.copied.len(), 1);
        assert!(s.winfsp_installed && !s.firewall);
        let s: State = serde_json::from_str("{}").unwrap();
        assert_eq!(s, State::default());
    }

    #[test]
    fn bundled_msi_verifies() {
        let p = source_dir().join(r"third_party\winfsp").join(MSI_NAME);
        if p.exists() {
            assert_eq!(verify_msi(&p), "", "{}", p.display());
        }
        assert!(verify_msi(Path::new(r"C:\nope.msi")).starts_with("not found"));
    }

    #[test]
    fn check_is_read_only() {
        let r = check();
        assert!(r.items.len() >= 4);
        let _ = winfsp_product_code();
    }
}
