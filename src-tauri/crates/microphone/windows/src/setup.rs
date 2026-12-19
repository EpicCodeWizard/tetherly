//! Microphone setup (was `postinstall.ps1` / `postuninstall.ps1`): installs, through the same
//! code `--tool microphone install` always ran (`install::run_elevated`), usbip-win2 when it is
//! missing (the bundled installer, else the pinned download, hash and signature checked), a copy
//! of tetherly.exe in Program Files\continuitymicrophone for the SYSTEM scheduled tasks, the
//! DirectShow filter (x64 and x86) and the scheduled tasks. Both microphones are on by default.
//! Uninstall restores Apple's relay priority, removes the tasks, the filter and the files.
//! Apple Mobile Device Support is never removed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tetherly_windows::setup::sys;
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step};
use tetherly_windows::{Ctx, Host, Stream};

use crate::install::{ATTACH_NAME, EXE_NAME, SETUP_NAME, TASK_FOLDER, USBIP_MIN_BUILD, USBIP_SHA256, USBIP_VERSION, task_exists, version_ge};
use crate::options::{Command as Cmd, InstallArgs, UninstallArgs};
use crate::{ids, relay, usbip};

pub const CHECK_USBIP: Step = Step {
    id: "usbip",
    title: "usbip-win2, the USB microphone's driver (installed with the rest when missing)",
    admin: false,
};
pub const INSTALL: Step = Step {
    id: "install",
    title: "Install a copy of tetherly.exe for the scheduled tasks, the DirectShow filter and the scheduled tasks",
    admin: true,
};
pub const UNINSTALL: Step = Step {
    id: "uninstall",
    title: "Remove the scheduled tasks, detach the USB microphone, unregister the DirectShow filter, delete the installed files",
    admin: true,
};

fn dest64() -> PathBuf {
    sys::program_files().join("continuitymicrophone")
}
fn dest86() -> PathBuf {
    sys::program_files_x86().join("continuitymicrophone")
}
/// The copy the SYSTEM tasks run.
pub fn installed_exe() -> PathBuf {
    dest64().join(EXE_NAME)
}

fn usbip_url() -> String {
    format!("https://github.com/vadimgrn/usbip-win2/releases/download/v.{USBIP_VERSION}/USBip-{USBIP_VERSION}-x64.exe")
}

/// The filter DLL folders to install from (x64, x86): next to the exe, the installer's setup
/// folder, then this checkout's native build.
pub fn filter_sources() -> (Option<PathBuf>, Option<PathBuf>) {
    let exe = sys::exe_dir();
    let native = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(r"native\ds_filter\build");
    let setup = exe.join(r"setup\microphone\native\ds_filter\build");
    let find = |dirs: [PathBuf; 3]| dirs.into_iter().find(|d| d.join(ids::DS_DLL_NAME).exists());
    (
        find([exe.clone(), setup.join(r"x64\Release"), native.join(r"x64\Release")]),
        find([exe.join("x86"), setup.join(r"x86\Release"), native.join(r"x86\Release")]),
    )
}

fn usbip_version() -> String {
    let exe = usbip::usbip_exe();
    if !Path::new(&exe).exists() {
        return String::new();
    }
    usbip::capture(&exe, &["--version"]).lines().next().unwrap_or("").trim().to_string()
}

/// usbip-win2 at or above the pinned version with `usbip2_ude` running.
pub fn check_usbip() -> (bool, String) {
    let ver = usbip_version();
    let running = sys::service_state("usbip2_ude") == sys::ServiceState::Running;
    let digits: String = ver.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
    let ok = !ver.is_empty() && running && version_ge(&digits, USBIP_VERSION);
    (ok, if ver.is_empty() { i18n::t("mic.backend.check.usbipMissing").into() } else { format!("usbip-win2 {ver}") })
}

/// usbip-win2's installer refuses older builds; below it only the DirectShow filter and a
/// virtual cable are set up.
pub fn usbip_supported() -> bool {
    crate::env_check::windows_build() >= USBIP_MIN_BUILD
}

/// Read-only: what the script's -Check printed, same names.
pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    let f64 = dest64().join(ids::DS_DLL_NAME);
    let f86 = dest86().join(ids::DS_DLL_NAME);
    r.push("ds_filter_x64", i18n::t("mic.backend.check.dsX64"), f64.exists(), true, f64.display().to_string());
    r.push("ds_filter_x86", i18n::t("mic.backend.check.dsX86"), f86.exists(), false, f86.display().to_string());
    if !usbip_supported() {
        return r;
    }
    let (ok, d) = check_usbip();
    r.push("usbip_win2", i18n::t("mic.backend.check.usbip"), ok, true, d);
    let task = |n: &str| format!(r"\{TASK_FOLDER}\{n}");
    let attach = task(ATTACH_NAME);
    r.push("attach_task", i18n::t("mic.backend.check.attachTask"), task_exists(&attach), true, attach.clone());
    let setup = task(SETUP_NAME);
    r.push("setup_task", i18n::t("mic.backend.check.setupTask"), task_exists(&setup), false, setup.clone());
    r.push("relay_task", i18n::t("mic.backend.check.relayTask"), task_exists(relay::RELAY_TASK), false, relay::RELAY_TASK.to_string());
    let exe = installed_exe();
    r.push("installed_exe", i18n::t("mic.backend.check.installedExe"), exe.exists(), true, exe.display().to_string());
    r
}

/// The installed copy is this exe, byte for byte.
pub fn installed_copy_current() -> bool {
    std::env::current_exe().is_ok_and(|me| sys::same_file(&me, &installed_exe()))
}

pub fn needs_admin() -> bool {
    !(check().items.iter().all(|i| i.ok) && (!usbip_supported() || installed_copy_current()))
}

/// Where to get usbip-win2 by hand, for when the install step could not.
pub fn usbip_manual() -> String {
    format!(
        "Get usbip-win2 {USBIP_VERSION} from {} (SHA-256 {USBIP_SHA256}), install the main and client components (Microsoft-signed drivers usbip2_ude, usbip2_filter), then run Set up again",
        usbip_url()
    )
}

/// Fails with where to get usbip-win2 when it is missing.
pub fn require_usbip(_o: &Opts, _log: &Log) -> Outcome {
    let (ok, d) = check_usbip();
    if ok {
        Outcome::AlreadyDone(d)
    } else {
        Outcome::Failed(format!("usbip-win2 {USBIP_VERSION} is missing ({d}). {}", usbip_manual()))
    }
}

/// Read-only: whether the install step must add usbip-win2 (the bundled installer, else the
/// pinned download; both checked by hash and signature).
pub fn note_usbip(_o: &Opts, _log: &Log) -> Outcome {
    let (ok, d) = check_usbip();
    if ok {
        Outcome::AlreadyDone(d)
    } else if crate::install::bundled_usbip().is_some() {
        Outcome::Skipped(format!("{d}: installing the bundled usbip-win2 {USBIP_VERSION}"))
    } else {
        Outcome::Skipped(format!("{d}: downloading usbip-win2 {USBIP_VERSION} and installing it"))
    }
}

/// A host that keeps the install code's lines for the setup log.
struct Lines(Mutex<Vec<String>>);
impl Host for Lines {
    fn log(&self, _s: Stream, line: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(line.to_string());
    }
    fn ready(&self, _d: &str) {}
}

fn run_install_code(cmd: &Cmd, log: &Log) -> Result<(), String> {
    let host = Arc::new(Lines(Mutex::new(Vec::new())));
    let (ctx, _ctl) = Ctx::new(host.clone());
    let r = {
        let _sink = crate::console::set_sink(Some(ctx));
        crate::install::run_elevated(cmd)
    };
    for l in host.0.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        log.line(l);
    }
    r
}

/// The exe copy, the filter x64 and x86, the scheduled tasks. Admin.
pub fn install_files_and_tasks(o: &Opts, log: &Log) -> Outcome {
    install_files(o, log, false)
}

/// `ds_only`: just the DirectShow filter (below the usbip-win2 floor).
fn install_files(o: &Opts, log: &Log, ds_only: bool) -> Outcome {
    let (s64, s86) = filter_sources();
    let Some(s64) = s64 else {
        return Outcome::Failed("the DirectShow filter is not built: run native\\ds_filter\\build.cmd first".into());
    };
    if check().items.iter().all(|i| i.ok) && (ds_only || installed_copy_current()) {
        return Outcome::AlreadyDone("installed and up to date".into());
    }
    let a = InstallArgs {
        source: Some(s64.display().to_string()),
        source86: s86.map(|p| p.display().to_string()),
        skip_apple_devices: true,
        keep_windows_effects: o.keep_windows_effects,
        ds_only,
        // the hardware microphone is on by default, so a missing driver is installed, not refused
        require_usbip: false,
    };
    match run_install_code(&Cmd::Install(a), log) {
        Ok(()) => Outcome::Done("installed".into()),
        Err(e) => Outcome::Failed(e),
    }
}

/// usbip-win2 (installed when missing), the exe copy, the filter and the tasks. When usbip-win2
/// cannot be installed, the DirectShow microphone is still set up and the step reports why the
/// hardware one is not.
pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    if !usbip_supported() {
        log.line("usbip-win2 needs Windows 10 version 1903 or later: setting up the DirectShow microphone only. For other apps, install a virtual audio cable such as VB-CABLE.");
        let r = log.step(&INSTALL, || install_files(o, log, true));
        return if r.failed() { Err(r.message().into()) } else { Ok(()) };
    }
    log.step(&CHECK_USBIP, || note_usbip(o, log));
    let r = log.step(&INSTALL, || install_files_and_tasks(o, log));
    if r.failed() {
        let why = r.message().to_string();
        log.line("setting up the DirectShow microphone on its own so the software microphone works");
        let ds = install_files(o, log, true);
        let manual = if check_usbip().0 { String::new() } else { format!(". {}", usbip_manual()) };
        return Err(match ds {
            Outcome::Failed(e) => format!("{why}{manual}. The DirectShow microphone failed too: {e}"),
            _ => format!("the hardware microphone is not set up: {why}{manual}"),
        });
    }
    if !crate::install::amds_present() {
        log.line("Apple's usbmux is not answering on 127.0.0.1:27015: install the Apple Devices app from the Microsoft Store (msstore id 9NP83LWLPZ9K), or connect the iPhone so it starts");
    }
    Ok(())
}

/// Relay priority back, tasks, USB microphone, filter, files; usbip-win2 too with
/// `remove_shared` (restart needed). Admin.
pub fn remove_files_and_tasks(o: &Opts, log: &Log) -> Outcome {
    if std::env::current_exe().is_ok_and(|me| me == installed_exe()) {
        return Outcome::Failed("run uninstall from the app, not from the scheduled tasks' copy".into());
    }
    let a = UninstallArgs {
        remove_usbip: o.remove_shared,
        ds_only: false,
    };
    match run_install_code(&Cmd::Uninstall(a), log) {
        Ok(()) => Outcome::Done("removed".into()),
        Err(e) => Outcome::Failed(e),
    }
}

pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    let r = log.step(&UNINSTALL, || remove_files_and_tasks(o, log));
    if r.failed() { Err(r.message().into()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn check_is_read_only() {
        let r = super::check();
        assert_eq!(r.items.len(), 7);
        let _ = super::filter_sources();
    }
}
