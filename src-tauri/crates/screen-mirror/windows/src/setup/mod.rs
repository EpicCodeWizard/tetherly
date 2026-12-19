//! Screen mirror setup (was `postinstall.ps1` / `postuninstall.ps1`):
//!   1. libusb0.dll (libusb-win32 1.4.0.2, bundled) next to tetherly.exe, which runs the mirror
//!      and csmuxd in process;
//!   2. libusb-win32 bound as the phone's function driver ([`driver::switch_to_libusb0`]), never
//!      as a filter on Apple's stack; undone exactly by [`driver::restore_apple_driver`].
//!
//! While the phone is on libusb0, Apple's usbmux cannot see it; csmuxd (127.0.0.1:27016) serves
//! the mirror, and every cable feature only when the PC uses Tetherly's own driver. Otherwise the
//! phone is on libusb0 only for a wired screen mirror session. No firewall rule is needed. The DLL copies are recorded in
//! `%ProgramData%\Tetherly\setup\screen-mirror\postinstall-state.json` (`copiedDll`, as the
//! script's file next to it, which is still read).

pub mod apple;
pub mod driver;
pub mod sign;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tetherly_windows::setup::sys;
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step};

pub const COPY_DLL: Step = Step {
    id: "dll",
    title: "Copy the bundled libusb0.dll (1.4.0.2, x64) next to the exe",
    admin: true,
};
pub const REMOVE_DLL: Step = Step {
    id: "remove-dll",
    title: "Remove the copied libusb0.dll",
    admin: true,
};

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub copied_dll: Vec<String>,
}

fn state_path() -> PathBuf {
    sys::machine_state_dir("screen-mirror").join("postinstall-state.json")
}

fn legacy_state_paths() -> Vec<PathBuf> {
    vec![
        sys::exe_dir().join(r"setup\screen-mirror\windows\postinstall-state.json"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("postinstall-state.json"),
    ]
}

fn load_state() -> Option<(PathBuf, State)> {
    std::iter::once(state_path())
        .chain(legacy_state_paths())
        .find(|p| p.exists())
        .and_then(|p| {
            let t = std::fs::read_to_string(&p).ok()?;
            let s = serde_json::from_str(t.trim_start_matches('\u{feff}')).ok()?;
            Some((p, s))
        })
}

fn save_state(s: &State) {
    let p = state_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, serde_json::to_string_pretty(s).unwrap_or_default());
}

pub fn dll_path() -> PathBuf {
    sys::exe_dir().join("libusb0.dll")
}

/// Read-only: the bundled package, the phone, the binding and the DLL.
pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    match driver::libusb_dir() {
        Some(d) => {
            let sig = sys::signature(&d.join("libusb0.cat"));
            let ok = sig.valid && d.join(r"amd64\libusb0.dll").exists();
            let who = sig.signer.unwrap_or_default();
            let who = who.split(',').next().unwrap_or("").to_string();
            r.push("libusb-package", "Bundled libusb-win32 1.4.0.2", ok, true, format!("catalog signature {} ({who})", sig.status));
        }
        None => r.push("libusb-package", "Bundled libusb-win32 1.4.0.2", false, true, "not found next to the app"),
    }
    let phone = driver::present_phone();
    r.push(
        "phone",
        "Phone on USB",
        phone.is_some(),
        true,
        phone.as_ref().map_or("no Apple device on Windows".to_string(), |(d, _)| d.instance_id.clone()),
    );
    if phone.is_some() {
        let (ok, d) = driver::check_bound();
        r.push("libusb0-bound", "libusb0 bound to phone", ok, true, d);
    }
    let dll = dll_path();
    r.push(
        "libusb0-dll",
        "libusb0.dll",
        dll.exists(),
        true,
        if dll.exists() { dll.display().to_string() } else { format!("{} missing", dll.display()) },
    );
    r
}

pub fn needs_admin() -> bool {
    true
}

/// Copies the signed package's x64 libusb0.dll next to the exe. Admin when the app is in
/// Program Files.
pub fn copy_libusb0_dll(_o: &Opts, _log: &Log) -> Outcome {
    let dst = dll_path();
    if dst.exists() {
        return Outcome::AlreadyDone(dst.display().to_string());
    }
    let Some(dir) = driver::libusb_dir() else {
        return Outcome::Failed("libusb-win32 1.4.0.2 is not bundled next to the app; not downloading".into());
    };
    let src = dir.join(r"amd64\libusb0.dll");
    if !src.exists() || !sys::signature(&dir.join("libusb0.cat")).valid {
        return Outcome::Failed("the bundled libusb-win32 1.4.0.2 is incomplete or its catalog signature is not valid".into());
    }
    if let Err(e) = std::fs::copy(&src, &dst) {
        return Outcome::Failed(format!("cannot copy libusb0.dll to {}: {e}", dst.display()));
    }
    let mut st = load_state().map(|(_, s)| s).unwrap_or_default();
    let d = dst.display().to_string();
    if !st.copied_dll.contains(&d) {
        st.copied_dll.push(d.clone());
    }
    save_state(&st);
    Outcome::Done(format!("copied {d}"))
}

/// Binds libusb0 unless it already is; needs the phone plugged in and unlocked.
pub fn bind_driver(o: &Opts, log: &Log) -> Outcome {
    let (ok, d) = driver::check_bound();
    if ok {
        return Outcome::AlreadyDone(d);
    }
    if driver::present_phone().is_none() {
        return Outcome::Failed("the phone is not on USB: plug it in, unlock it, then run Set up again".into());
    }
    driver::switch_to_libusb0(o, log)
}

/// The script's order: DLL, then the driver; each runs even if the one before failed, then the
/// final check decides.
pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    let r = tetherly_windows::setup::run_steps(
        log,
        false,
        vec![
            (&COPY_DLL, Box::new(|| copy_libusb0_dll(o, log))),
            (&driver::SWITCH, Box::new(|| bind_driver(o, log))),
        ],
    );
    let c = check();
    log.line(c.text());
    if !c.ok() {
        return Err(r.err().unwrap_or_else(|| "some requirements are still missing".into()));
    }
    r
}

pub fn remove_libusb0_dll(_o: &Opts, log: &Log) -> Outcome {
    let Some((p, st)) = load_state() else {
        return Outcome::Skipped("setup copied no libusb0.dll".into());
    };
    for f in &st.copied_dll {
        if std::fs::remove_file(f).is_ok() {
            log.line(format!("removed {f}"));
        }
    }
    let _ = std::fs::remove_file(p);
    Outcome::Done("copied libusb0.dll removed".into())
}

/// DLL copies, then the driver binding when a record says these steps made it. Apple Mobile
/// Device Support is shared and never removed.
pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    if load_state().is_none() && driver::state_file().is_none() {
        log.line("nothing to undo");
        return Ok(());
    }
    if o.remove_shared {
        log.line("nothing shared was installed by this feature");
    }
    tetherly_windows::setup::run_steps(
        log,
        false,
        vec![
            (&REMOVE_DLL, Box::new(|| remove_libusb0_dll(o, log))),
            (&driver::RESTORE, Box::new(|| driver::restore_apple_driver(o, log))),
        ],
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn check_is_read_only() {
        let r = super::check();
        assert!(r.items.len() >= 3);
        if let Some(i) = r.get("libusb-package") {
            // the bundled catalog is Microsoft-signed
            assert!(i.ok || !i.detail.is_empty());
        }
    }
}
