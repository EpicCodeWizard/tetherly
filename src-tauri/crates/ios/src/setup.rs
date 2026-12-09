//! Setup for the phone status feature (was `postinstall.ps1` / `postuninstall.ps1`): Apple Mobile
//! Device Support answering on 127.0.0.1:27015, and the log folder `%LOCALAPPDATA%\StatusMirror`.
//! What install changed is recorded in `%LOCALAPPDATA%\Tetherly\postinstall\device-status.json`
//! (same file and keys as the script) and undone by [`uninstall`]. Apple's service is shared and
//! never stopped, changed back or removed.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tetherly_windows::setup::sys::{self, ServiceState};
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step};

pub const SERVICE: &str = "Apple Mobile Device Service";
const AMDS_TITLE: &str = "Apple Mobile Device Support";

pub const START_SERVICE: Step = Step {
    id: "apple-service",
    title: "Start Apple Mobile Device Service and set it to Automatic",
    admin: true,
};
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

/// What the Apple service check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Amds {
    /// Answers on 27015; the text says through what.
    Ok(String),
    NotFound,
    /// Running but 27015 does not answer.
    NotAnswering,
    /// The service is installed but in this state (stopped, paused, ...).
    Installed(ServiceState),
}

/// The pure decision of the script's check, from what it observed.
pub fn classify_amds(listening: bool, svc: ServiceState, process: bool) -> Amds {
    let missing = svc == ServiceState::Missing;
    if listening && svc == ServiceState::Running {
        Amds::Ok(format!("{SERVICE} is running"))
    } else if listening && process {
        Amds::Ok("Apple Devices (AppleMobileDeviceProcess) is running".into())
    } else if listening {
        Amds::Ok("usbmux answers on 127.0.0.1:27015".into())
    } else if !process && missing {
        Amds::NotFound
    } else if svc == ServiceState::Running || (process && missing) {
        Amds::NotAnswering
    } else {
        Amds::Installed(svc)
    }
}

/// Read-only: only a TCP connect is made, nothing is sent.
pub fn check_amds() -> Amds {
    classify_amds(
        sys::tcp_listening(27015, 1000),
        sys::service_state(SERVICE),
        !sys::processes_named("AppleMobileDeviceProcess").is_empty(),
    )
}

pub fn check_log_folder() -> (bool, String) {
    match log_dir() {
        None => (false, "LOCALAPPDATA is not set".into()),
        Some(d) if d.is_dir() => (true, d.display().to_string()),
        Some(d) => (false, format!("{} is missing", d.display())),
    }
}

/// Read-only: the two install checks the phone test also makes.
pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    match check_amds() {
        Amds::Ok(d) => r.push("apple-service", AMDS_TITLE, true, true, d),
        Amds::NotFound => r.push(
            "apple-service",
            AMDS_TITLE,
            false,
            true,
            "not found: install Apple Devices from the Microsoft Store (or iTunes); if it is installed, open it once",
        ),
        Amds::NotAnswering => r.push(
            "apple-service",
            AMDS_TITLE,
            false,
            true,
            "running but not answering on 127.0.0.1:27015: quit and reopen Apple Devices, or restart Windows",
        ),
        Amds::Installed(s) => r.push(
            "apple-service",
            AMDS_TITLE,
            false,
            true,
            format!("{SERVICE} installed but {}: run Set up to start it", s.word()),
        ),
    }
    let (ok, d) = check_log_folder();
    r.push("log-folder", "Log folder", ok, true, d);
    r
}

/// Install needs elevation only to start Apple's service.
pub fn needs_admin() -> bool {
    matches!(check_amds(), Amds::Installed(_))
}

/// Starts the installed-but-stopped Apple service and sets it to Automatic. Admin.
pub fn start_apple_service(_o: &Opts, log: &Log) -> Outcome {
    match check_amds() {
        Amds::Ok(d) => return Outcome::AlreadyDone(d),
        Amds::NotFound => {
            return Outcome::Failed(
                "Apple Mobile Device Support was not found. Install Apple Devices from the Microsoft Store (app id 9NP83LWLPZ9K) or iTunes, or open Apple Devices once, then run Set up again".into(),
            );
        }
        Amds::NotAnswering => {
            return Outcome::Failed(
                "Apple Mobile Device Support is running but not answering on 127.0.0.1:27015. Quit and reopen Apple Devices, or restart Windows".into(),
            );
        }
        Amds::Installed(_) => {}
    }
    let was_automatic = sys::service_start_type(SERVICE) == Some(2);
    log.line(format!("starting {SERVICE} and setting it to Automatic"));
    if let Err(e) = sys::set_service_automatic(SERVICE) {
        return Outcome::Failed(e);
    }
    let _ = sys::start_service(SERVICE);
    if sys::service_state(SERVICE) != ServiceState::Running {
        return Outcome::Failed(format!("{SERVICE} did not start. Check it in services.msc"));
    }
    let rec = State {
        started_service: true,
        set_service_automatic: !was_automatic,
        ..State::default()
    };
    if let Err(e) = save_state(&rec) {
        log.warn(format!("could not record the change: {e}"));
    }
    Outcome::Done(format!("{SERVICE} is running"))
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

/// The script's order: stop when Apple's support is missing or not answering (nothing changed),
/// then the service, then the log folder.
pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    match check_amds() {
        Amds::NotFound | Amds::NotAnswering => {
            let o = start_apple_service(o, log);
            return Err(o.message().to_string());
        }
        _ => {}
    }
    tetherly_windows::setup::run_steps(
        log,
        false,
        vec![
            (&START_SERVICE, Box::new(|| start_apple_service(o, log))),
            (&CREATE_LOG_FOLDER, Box::new(|| create_log_folder(o, log))),
        ],
    )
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
    if o.remove_shared {
        log.line(format!("{SERVICE} is left alone: other features and Apple apps use it"));
    }
    if st.started_service {
        log.line(format!("note: setup started {SERVICE}; it stays running because it is shared"));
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
    fn amds_decision_matches_the_script() {
        use ServiceState::*;
        assert!(matches!(classify_amds(true, Running, false), Amds::Ok(d) if d.contains("Service is running")));
        assert!(matches!(classify_amds(true, Missing, true), Amds::Ok(d) if d.contains("AppleMobileDeviceProcess")));
        assert!(matches!(classify_amds(true, Stopped, false), Amds::Ok(d) if d.contains("27015")));
        assert_eq!(classify_amds(false, Missing, false), Amds::NotFound);
        assert_eq!(classify_amds(false, Running, false), Amds::NotAnswering);
        assert_eq!(classify_amds(false, Missing, true), Amds::NotAnswering);
        assert_eq!(classify_amds(false, Stopped, false), Amds::Installed(Stopped));
        assert_eq!(classify_amds(false, Stopped, true), Amds::Installed(Stopped));
    }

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
        assert_eq!(r.items.len(), 2);
        let _ = needs_admin();
    }
}
