//! Clipboard setup (was `postinstall.ps1` / `postuninstall.ps1`): the imaging bundle next to the
//! exe, the ClipBridge data folders and, only when asked, the firewall rule for wireless mode.
//! Nothing starts at sign-in from here (owner's rule: only when the user turns it on). What
//! install did is recorded in `%LOCALAPPDATA%\ClipBridge\postinstall-state.json` (same file and
//! keys as the script) and undone by [`uninstall`]. Apple device support is checked, never
//! installed or touched.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tetherly_windows::setup::firewall::{self, Profiles, Protocol, Rule};
use tetherly_windows::setup::sys;
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step, run_steps};

pub const FIREWALL_RULE: &str = "ClipBridge";
/// Made by the old `tools\firewall-clipbridge.ps1`; counts as present, never removed here.
pub const FIREWALL_RULE_OLD: &str = "ClipBridge wireless";
pub const DEFAULT_PORT: u16 = 47433;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "ClipBridge";
const VIPS_MODULES: &str = "vips-modules-8.18";

pub const COPY_IMAGING: Step = Step {
    id: "imaging",
    title: "Copy the image converter bundle next to the exe",
    admin: false,
};
pub const DATA_FOLDERS: Step = Step {
    id: "data-folders",
    title: "Create the Tetherly clipboard settings and data folders",
    admin: false,
};
pub const FIREWALL: Step = Step {
    id: "firewall",
    title: "Firewall rule ClipBridge for wireless mode (private networks)",
    admin: true,
};
pub const REMOVE_FIREWALL: Step = Step {
    id: "remove-firewall",
    title: "Remove the firewall rule ClipBridge",
    admin: true,
};
pub const REMOVE_AUTOSTART: Step = Step {
    id: "remove-autostart",
    title: "Stop starting ClipBridge at sign-in",
    admin: false,
};
pub const REMOVE_IMAGING: Step = Step {
    id: "remove-imaging",
    title: "Remove the image converter bundle",
    admin: false,
};
pub const REMOVE_DATA: Step = Step {
    id: "remove-data",
    title: "Delete Tetherly clipboard settings, pairing, logs and received files",
    admin: false,
};

#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct State {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imaging: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirs: Option<Vec<String>>,
    /// Only older script runs set it; uninstall still removes their sign-in value.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub autostart: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub firewall: bool,
}

fn state_path() -> Option<PathBuf> {
    sys::local_app_data().map(|d| d.join("ClipBridge").join("postinstall-state.json"))
}

pub fn load_state() -> Option<State> {
    let text = std::fs::read_to_string(state_path()?).ok()?;
    Some(serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default())
}

fn update_state(f: impl FnOnce(&mut State)) {
    let Some(p) = state_path() else { return };
    let mut s = load_state().unwrap_or_default();
    f(&mut s);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&p, serde_json::to_string_pretty(&s).unwrap_or_default());
}

fn roaming() -> PathBuf {
    crate::api::data_paths(None).0
}
fn local() -> PathBuf {
    crate::api::data_paths(None).1
}

/// The folders the script created: roaming, then logs, spill, files, traces under local.
pub fn data_folders() -> Vec<PathBuf> {
    let l = local();
    vec![roaming(), l.join("logs"), l.join("spill"), l.join("files"), l.join("traces")]
}

/// The wireless port from `settings.json`, 47433 when unset or out of range.
pub fn wireless_port() -> u16 {
    std::fs::read_to_string(roaming().join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.get("Port").and_then(|p| p.as_u64()))
        .filter(|p| (1024..=65535).contains(p))
        .map_or(DEFAULT_PORT, |p| p as u16)
}

/// The rule wireless mode needs: inbound TCP on the wireless port, private networks only.
pub fn wireless_firewall_rule() -> Rule {
    Rule {
        name: FIREWALL_RULE.into(),
        protocol: Protocol::Tcp,
        local_ports: wireless_port().to_string(),
        profiles: Profiles::Private,
        program: None,
    }
}

pub fn imaging_dir() -> PathBuf {
    sys::exe_dir().join("imaging")
}

/// The bundle in the source tree (developer builds; the installer ships `imaging\` already).
fn imaging_source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(r"..\..\image-utils\native\imaging")
}

fn bundle_complete(dir: &Path) -> bool {
    dir.join("cbpng.dll").exists() && dir.join("libvips-42.dll").exists() && dir.join(VIPS_MODULES).is_dir()
}

pub fn check_imaging() -> (bool, String) {
    let d = imaging_dir();
    if bundle_complete(&d) {
        (true, format!("image converter bundle in {}", d.display()))
    } else {
        (false, "image converter bundle missing next to the exe: run Set up".into())
    }
}

pub fn check_data_folders() -> (bool, String) {
    if roaming().is_dir() && local().join("logs").is_dir() {
        (true, "settings and data folders exist".into())
    } else {
        (false, "the Tetherly clipboard settings and data folders are missing: run Set up".into())
    }
}

pub fn apple_support_present() -> bool {
    let pkg = [
        sys::local_app_data().map(|p| p.join("Packages")),
        Some(sys::program_files().join("WindowsApps")),
    ];
    sys::tcp_listening(27015, 700)
        || sys::service_exists("Apple Mobile Device Service")
        || !sys::processes_named("AppleMobileDeviceProcess").is_empty()
        || pkg.into_iter().flatten().any(|r| {
            std::fs::read_dir(r)
                .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("AppleInc.AppleDevices_")))
                .unwrap_or(false)
        })
}

pub fn check_firewall() -> bool {
    firewall::rule_exists(FIREWALL_RULE) || firewall::rule_exists(FIREWALL_RULE_OLD)
}

pub fn autostart_on() -> bool {
    sys::reg_value_exists(sys::HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE)
}

/// Read-only: the three install checks, plus the optional sign-in value and firewall rule.
pub fn check() -> SetupReport {
    let mut r = SetupReport::default();
    let (ok, d) = check_imaging();
    r.push("cbpng-bundle", "Image converter", ok, true, d);
    let (ok, d) = check_data_folders();
    r.push("data-dirs", "Data folders", ok, true, d);
    let ok = apple_support_present();
    r.push(
        "apple-device-support",
        "Apple device support",
        ok,
        true,
        if ok {
            "Apple device support is installed"
        } else {
            "Apple device support is not installed: install Apple Devices from the Microsoft Store"
        },
    );
    let on = autostart_on();
    r.push(
        "autostart",
        "Start at sign-in",
        on,
        false,
        if on { "on" } else { "off (turn it on in the clipboard settings)" },
    );
    let fw = check_firewall();
    r.push(
        "firewall",
        "Firewall rule",
        fw,
        false,
        if fw { "a ClipBridge rule is present" } else { "no rule ClipBridge (only for wireless mode)" },
    );
    r
}

/// Elevation is needed for the firewall rule, and for the bundle when the exe's folder is not
/// writable (Program Files).
pub fn needs_admin(o: &Opts) -> bool {
    (o.firewall && !check_firewall()) || (!check_imaging().0 && !dir_writable(&sys::exe_dir()))
}

fn dir_writable(d: &Path) -> bool {
    let probe = d.join(format!(".tetherly-write-test-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

pub fn copy_imaging_bundle(_o: &Opts, _log: &Log) -> Outcome {
    let dst = imaging_dir();
    if dst.join("cbpng.dll").exists() && dst.join(VIPS_MODULES).exists() {
        return Outcome::AlreadyDone(dst.display().to_string());
    }
    let src = imaging_source();
    if !src.join("cbpng.dll").exists() {
        return Outcome::Failed(format!("bundle source {} is missing", src.display()));
    }
    if let Err(e) = sys::copy_tree(&src, &dst) {
        return Outcome::Failed(format!("cannot copy the image converter to {}: {e}", dst.display()));
    }
    update_state(|s| s.imaging = Some(dst.display().to_string()));
    Outcome::Done(format!("copied to {}", dst.display()))
}

/// Creates what is missing; settings and pairing that exist are kept.
pub fn create_data_folders(_o: &Opts, _log: &Log) -> Outcome {
    if check_data_folders().0 {
        return Outcome::AlreadyDone("settings and data folders exist".into());
    }
    let mut created = Vec::new();
    for d in data_folders() {
        if d.exists() {
            continue;
        }
        if let Err(e) = std::fs::create_dir_all(&d) {
            return Outcome::Failed(format!("cannot create {}: {e}", d.display()));
        }
        created.push(d.display().to_string());
    }
    update_state(|s| s.dirs = Some(created.clone()));
    Outcome::Done(format!("created {} folders", created.len()))
}

/// Only with `opts.firewall` (default off, as the script's default No). Admin.
pub fn add_wireless_firewall_rule(o: &Opts, _log: &Log) -> Outcome {
    if check_firewall() {
        return Outcome::AlreadyDone("a ClipBridge rule is present".into());
    }
    if !o.firewall {
        return Outcome::Skipped("only needed for wireless mode; not asked for".into());
    }
    let rule = wireless_firewall_rule();
    if let Err(e) = firewall::add_rule(&rule) {
        return Outcome::Failed(e);
    }
    if !check_firewall() {
        return Outcome::Failed("the firewall rule was not created".into());
    }
    update_state(|s| s.firewall = true);
    Outcome::Done(format!("inbound TCP {} on private networks", rule.local_ports))
}

/// The script's order; a failed step does not stop the next. Fails at the end when Apple device
/// support is missing (wired mode needs it).
pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    let r = run_steps(
        log,
        false,
        vec![
            (&COPY_IMAGING, Box::new(|| copy_imaging_bundle(o, log))),
            (&DATA_FOLDERS, Box::new(|| create_data_folders(o, log))),
            (&FIREWALL, Box::new(|| add_wireless_firewall_rule(o, log))),
        ],
    );
    if !apple_support_present() {
        return Err("Apple device support is missing. Install Apple Devices from the Microsoft Store (or iTunes), then run Set up again".into());
    }
    r
}

pub fn remove_firewall_rule(_o: &Opts, _log: &Log) -> Outcome {
    if !load_state().unwrap_or_default().firewall {
        return Outcome::Skipped("setup did not add a firewall rule".into());
    }
    match firewall::remove_rules(FIREWALL_RULE) {
        Ok(0) => Outcome::AlreadyDone("no rule ClipBridge".into()),
        Ok(n) => {
            update_state(|s| s.firewall = false);
            Outcome::Done(format!("removed {n} rule(s)"))
        }
        Err(e) => Outcome::Failed(e),
    }
}

/// Removes the sign-in value an older setup script set (recorded as `autostart`).
pub fn remove_autostart(_o: &Opts, _log: &Log) -> Outcome {
    if !load_state().unwrap_or_default().autostart {
        return Outcome::Skipped("setup did not turn on start at sign-in".into());
    }
    match sys::reg_delete_value(sys::HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) {
        Ok(()) => {
            update_state(|s| s.autostart = false);
            Outcome::Done("start at sign-in removed".into())
        }
        Err(e) => Outcome::Failed(e),
    }
}

pub fn remove_imaging_bundle(_o: &Opts, _log: &Log) -> Outcome {
    let Some(dir) = load_state().and_then(|s| s.imaging) else {
        return Outcome::Skipped("setup did not copy the image converter".into());
    };
    let p = PathBuf::from(&dir);
    if !p.exists() {
        return Outcome::AlreadyDone(format!("{dir} is gone"));
    }
    match std::fs::remove_dir_all(&p) {
        Ok(()) => Outcome::Done(format!("removed {dir}")),
        Err(e) => Outcome::Failed(format!("cannot remove {dir}: {e}")),
    }
}

/// Removes the folders setup created, if they are still empty.
pub fn remove_empty_folders(_o: &Opts, log: &Log) {
    for d in load_state().and_then(|s| s.dirs).unwrap_or_default() {
        let p = PathBuf::from(&d);
        let empty = std::fs::read_dir(&p).map(|mut r| r.next().is_none()).unwrap_or(false);
        if empty && std::fs::remove_dir(&p).is_ok() {
            log.line(format!("removed empty {d}"));
        }
    }
}

/// Only with `opts.remove_data`: settings and pairing are shared with the original tray.
pub fn remove_data(o: &Opts, _log: &Log) -> Outcome {
    if !o.remove_data {
        return Outcome::Skipped("settings and pairing are kept".into());
    }
    let _ = std::fs::remove_dir_all(roaming());
    let _ = std::fs::remove_dir_all(local());
    Outcome::Done("data removed".into())
}

/// The script's order: firewall rule, sign-in value, imaging bundle, empty folders, data (when
/// asked), then the record.
pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    if load_state().is_none() {
        log.line("nothing recorded by setup; nothing to undo");
        if !o.remove_data {
            return Ok(());
        }
    }
    let r = run_steps(
        log,
        false,
        vec![
            (&REMOVE_FIREWALL, Box::new(|| remove_firewall_rule(o, log))),
            (&REMOVE_AUTOSTART, Box::new(|| remove_autostart(o, log))),
            (&REMOVE_IMAGING, Box::new(|| remove_imaging_bundle(o, log))),
        ],
    );
    remove_empty_folders(o, log);
    let d = log.step(&REMOVE_DATA, || remove_data(o, log));
    if let Some(p) = state_path() {
        let _ = std::fs::remove_file(p);
    }
    if d.failed() {
        return Err(d.message().into());
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_reads_the_scripts_json() {
        let s: State = serde_json::from_str(
            r#"{"imaging":"C:\\x\\imaging","dirs":["C:\\a"],"autostart":true,"firewall":false}"#,
        )
        .unwrap();
        assert_eq!(s.imaging.as_deref(), Some(r"C:\x\imaging"));
        assert_eq!(s.dirs.as_ref().unwrap().len(), 1);
        assert!(s.autostart && !s.firewall);
        let s: State = serde_json::from_str("{}").unwrap();
        assert_eq!(s, State::default());
    }

    #[test]
    fn rule_is_private_tcp() {
        let r = wireless_firewall_rule();
        assert_eq!((r.protocol, r.profiles, r.name.as_str()), (Protocol::Tcp, Profiles::Private, "ClipBridge"));
        assert!(r.local_ports.parse::<u16>().unwrap() >= 1024);
    }

    #[test]
    fn check_is_read_only() {
        let r = check();
        assert_eq!(r.items.len(), 5);
        let _ = needs_admin(&Opts::default());
    }

    #[test]
    fn firewall_step_skips_unless_asked() {
        let o = add_wireless_firewall_rule(&Opts::default(), &Log::new());
        assert!(matches!(o, Outcome::Skipped(_) | Outcome::AlreadyDone(_)), "{o:?}");
    }
}
