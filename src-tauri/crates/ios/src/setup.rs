//! Setup for the phone status feature (was `postinstall.ps1` / `postuninstall.ps1`): the log
//! folder `%LOCALAPPDATA%\StatusMirror`. What install changed is recorded in
//! `%LOCALAPPDATA%\Tetherly\postinstall\device-status.json` (same file and keys as the script)
//! and undone by [`uninstall`]. Lockdown goes through the usbmux service in use
//! (`usb::usbmux::port`, Apple's or csmuxd's), which setup neither checks, starts nor changes.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tetherly_windows::setup::sys;
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step};

/// Apple's service, named only in what [`uninstall`] says about a record from older builds.
const SERVICE: &str = "Apple Mobile Device Service";

pub const CREATE_LOG_FOLDER: Step = Step {
    id: "log-folder",
    title: "Create the log folder",
    admin: false,
};
pub const REMOVE_LOG_FOLDER: Step = Step {
    id: "remove-log-folder",
    title: "Remove the log folder",
    admin: false,
};

#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub created_log_dir: bool,
    /// Older builds started Apple's service; kept so their records still read.
    pub started_service: bool,
    pub set_service_automatic: bool,
}

fn state_path() -> Option<PathBuf> {
    sys::local_app_data().map(|d| d.join("Tetherly").join("postinstall").join("device-status.json"))
}

fn load_state() -> Option<State> {
    let p = state_path()?;
    let text = std::fs::read_to_string(p).ok()?;
    Some(serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default())
}

/// Keeps every flag an earlier run set.
fn save_state(add: &State) -> Result<(), String> {
    let p = state_path().ok_or("LOCALAPPDATA is not set")?;
    let old = load_state().unwrap_or_default();
    let s = State {
        created_log_dir: old.created_log_dir || add.created_log_dir,
        started_service: old.started_service || add.started_service,
        set_service_automatic: old.set_service_automatic || add.set_service_automatic,
    };
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(&s).unwrap_or_default())
        .map_err(|e| format!("{}: {e}", p.display()))
}

pub fn log_dir() -> Option<PathBuf> {
    sys::local_app_data().map(|d| d.join("StatusMirror"))
}

pub fn check_log_folder() -> (bool, String) {
    match log_dir() {
        None => (false, "LOCALAPPDATA is not set".into()),
        Some(d) if d.is_dir() => (true, d.display().to_string()),
        Some(d) => (false, format!("{} is missing", d.display())),
    }
}

/// Read-only: the install check the phone test also makes.
pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    let (ok, d) = check_log_folder();
    r.push("log-folder", "Log folder", ok, true, d);
    r
}

/// Nothing in install needs elevation (the log folder is the user's).
pub fn needs_admin() -> bool {
    false
}

pub fn create_log_folder(_o: &Opts, _log: &Log) -> Outcome {
    let Some(d) = log_dir() else {
        return Outcome::Failed("LOCALAPPDATA is not set: run from a normal user session".into());
    };
    if d.is_dir() {
        return Outcome::AlreadyDone(d.display().to_string());
    }
    if let Err(e) = std::fs::create_dir_all(&d) {
        return Outcome::Failed(format!("cannot create {}: {e}", d.display()));
    }
    let _ = save_state(&State {
        created_log_dir: true,
        ..State::default()
    });
    Outcome::Done(format!("created {}", d.display()))
}

/// The log folder.
pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    tetherly_windows::setup::run_steps(log, false, vec![(&CREATE_LOG_FOLDER, Box::new(|| create_log_folder(o, log)))])
}

/// Removes the log folder if install created it; Apple's service stays as it is.
pub fn remove_log_folder(_o: &Opts, _log: &Log) -> Outcome {
    let Some(st) = load_state() else {
        return Outcome::Skipped("nothing was recorded by setup".into());
    };
    let Some(d) = log_dir() else {
        return Outcome::Skipped("LOCALAPPDATA is not set".into());
    };
    if !st.created_log_dir {
        return Outcome::Skipped("setup did not create the log folder".into());
    }
    if !d.exists() {
        return Outcome::AlreadyDone(format!("{} is gone", d.display()));
    }
    match std::fs::remove_dir_all(&d) {
        Ok(()) => Outcome::Done(format!("removed {}", d.display())),
        Err(e) => Outcome::Failed(format!("cannot remove {}: {e}", d.display())),
    }
}

pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    let Some(st) = load_state() else {
        log.line("setup has not changed anything on this machine; nothing to undo");
        return Ok(());
    };
    if st.started_service {
        log.line(format!("note: an older setup started {SERVICE}; it is left as it is"));
    }
    let o2 = log.step(&REMOVE_LOG_FOLDER, || remove_log_folder(o, log));
    if o2.failed() {
        return Err(o2.message().to_string());
    }
    if let Some(p) = state_path() {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_keys_match_the_script() {
        let s: State = serde_json::from_str(r#"{"createdLogDir":true,"startedService":false}"#).unwrap();
        assert!(s.created_log_dir && !s.started_service && !s.set_service_automatic);
        let j = serde_json::to_string(&State { set_service_automatic: true, ..State::default() }).unwrap();
        assert!(j.contains("\"setServiceAutomatic\":true"));
    }

    #[test]
    fn check_is_read_only() {
        let r = check();
        assert_eq!(r.items.len(), 1);
        assert!(r.items.iter().all(|i| !i.id.contains("apple")), "Apple's service is never a problem");
        assert!(!needs_admin());
    }
}
