//! The usbmux relay (csmuxd) at HIGH priority without elevating the app: a SYSTEM task runs
//! `relay-boost on|off`, acting only on the current listener on csmuxd's port. Never REALTIME.

use std::path::PathBuf;

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
use windows::Win32::System::Threading::{
    GetPriorityClass, HIGH_PRIORITY_CLASS, OpenProcess,
    PROCESS_CREATION_FLAGS, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_INFORMATION, PROCESS_SET_LIMITED_INFORMATION,
    SetPriorityClass,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::BSTR;

use crate::install::TASK_FOLDER;

pub const RELAY_NAME: &str = "Apple relay priority";
pub const RELAY_TASK: &str = "\\ContinuityMicrophone\\Apple relay priority";
const STATE_FILE: &str = "relay-boost.state";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    On,
    Off,
}

impl Action {
    pub fn parse(s: &str) -> Option<Action> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on" => Some(Action::On),
            "off" => Some(Action::Off),
            _ => None,
        }
    }

    pub fn arg(self) -> &'static str {
        match self {
            Action::On => "on",
            Action::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub pid: u32,
    pub old_class: u32,
}

impl Saved {
    pub fn parse(s: &str) -> Option<Saved> {
        let mut it = s.split_whitespace().map(|x| x.parse::<u32>().ok());
        let (Some(Some(pid)), Some(Some(old_class))) = (it.next(), it.next()) else {
            return None;
        };
        (pid != 0).then_some(Saved { pid, old_class })
    }

    pub fn format(&self) -> String {
        format!("{} {}\n", self.pid, self.old_class)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Boost(u32),
    /// Already ours: HIGH again in case something lowered it.
    Reassert(u32),
    Restore(Saved),
    Forget,
}

/// `listener` 0 = none.
pub fn plan(action: Action, listener: u32, saved: Option<Saved>) -> Vec<Step> {
    match (action, saved) {
        (Action::On, _) if listener == 0 => saved.map(|_| vec![Step::Forget]).unwrap_or_default(),
        (Action::On, Some(s)) if s.pid == listener => vec![Step::Reassert(listener)],
        // the relay restarted; the new process runs at its default
        (Action::On, Some(_)) => vec![Step::Forget, Step::Boost(listener)],
        (Action::On, None) => vec![Step::Boost(listener)],
        (Action::Off, Some(s)) if listener != 0 && s.pid == listener => {
            vec![Step::Restore(s), Step::Forget]
        }
        (Action::Off, Some(_)) => vec![Step::Forget],
        (Action::Off, None) => Vec::new(),
    }
}

/// Never restore to REALTIME (a run killed mid-boost could have left it).
pub use tetherly_windows::process::restorable_class as restorable;

fn state_path() -> PathBuf {
    crate::vmic::exe_dir().join(STATE_FILE)
}

/// `relay-boost on|off`, run by the scheduled task as SYSTEM.
pub fn task_main(arg: &str) -> i32 {
    let Some(action) = Action::parse(arg) else {
        crate::log_error!("relay-boost: expected on or off, got \"{arg}\"");
        return 2;
    };
    let path = state_path();
    let saved = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| Saved::parse(&s));
    let listener = usb::amds::muxd_pid();
    let mut rc = 0;
    for step in plan(action, listener, saved) {
        match step {
            Step::Forget => {
                let _ = std::fs::remove_file(&path);
            }
            Step::Boost(pid) => match set_high(pid, true) {
                Some(old) => {
                    let _ = std::fs::write(
                        &path,
                        Saved {
                            pid,
                            old_class: restorable(old),
                        }
                        .format(),
                    );
                    crate::log_info!("relay (pid {pid}): HIGH, power throttling off");
                }
                None => rc = 1,
            },
            Step::Reassert(pid) => {
                if set_high(pid, false).is_none() {
                    rc = 1;
                }
            }
            Step::Restore(s) => unsafe {
                if let Ok(h) = OpenProcess(
                    PROCESS_SET_INFORMATION | PROCESS_SET_LIMITED_INFORMATION,
                    false,
                    s.pid,
                ) {
                    let _ = SetPriorityClass(h, PROCESS_CREATION_FLAGS(restorable(s.old_class)));
                    tetherly_windows::process::set_throttling(h, false);
                    let _ = CloseHandle(h);
                    crate::log_info!("relay (pid {}): priority restored", s.pid);
                }
            },
        }
    }
    rc
}

/// Returns the previous class, None when the process cannot be opened.
fn set_high(pid: u32, read_old: bool) -> Option<u32> {
    unsafe {
        let access = PROCESS_SET_INFORMATION
            | PROCESS_SET_LIMITED_INFORMATION
            | PROCESS_QUERY_INFORMATION
            | PROCESS_QUERY_LIMITED_INFORMATION;
        let h = OpenProcess(access, false, pid).ok()?;
        let old = if read_old { GetPriorityClass(h) } else { 0 };
        let _ = SetPriorityClass(h, HIGH_PRIORITY_CLASS);
        tetherly_windows::process::set_throttling(h, true);
        let _ = CloseHandle(h);
        Some(old)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TriggerError {
    NotInstalled,
    Failed(String),
}

/// Returns once the task is queued; the change lands within a few hundred ms.
pub fn trigger(action: Action) -> Result<(), TriggerError> {
    // a scheduled task runs without our environment: a test copy (TETHERLY_INSTANCE) never uses it
    if tetherly_windows::instance::active() {
        return Err(TriggerError::NotInstalled);
    }
    unsafe {
        // fails on an STA thread, where COM already works
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let r = (|| {
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| TriggerError::Failed(e.message()))?;
            let e = VARIANT::default();
            svc.Connect(&e, &e, &e, &e)
                .map_err(|e| TriggerError::Failed(e.message()))?;
            let folder = svc
                .GetFolder(&BSTR::from(format!("\\{TASK_FOLDER}")))
                .map_err(|_| TriggerError::NotInstalled)?;
            let task = folder
                .GetTask(&BSTR::from(RELAY_NAME))
                .map_err(|_| TriggerError::NotInstalled)?;
            task.Run(&VARIANT::from(BSTR::from(action.arg())))
                .map(|_| ())
                .map_err(|e| TriggerError::Failed(e.message()))
        })();
        if com {
            CoUninitialize();
        }
        r
    }
}

pub use usb::amds::priority_of;

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::REALTIME_PRIORITY_CLASS;

    const N: u32 = 0x20; // NORMAL_PRIORITY_CLASS

    #[test]
    fn on_boosts_the_listener_once() {
        assert_eq!(plan(Action::On, 100, None), vec![Step::Boost(100)]);
        let s = Saved {
            pid: 100,
            old_class: N,
        };
        assert_eq!(plan(Action::On, 100, Some(s)), vec![Step::Reassert(100)]);
    }

    #[test]
    fn on_after_a_relay_restart_forgets_the_old_pid() {
        let s = Saved {
            pid: 99,
            old_class: N,
        };
        assert_eq!(
            plan(Action::On, 100, Some(s)),
            vec![Step::Forget, Step::Boost(100)]
        );
        assert_eq!(plan(Action::On, 0, Some(s)), vec![Step::Forget]);
        assert!(plan(Action::On, 0, None).is_empty());
    }

    #[test]
    fn off_restores_only_the_process_it_boosted() {
        let s = Saved {
            pid: 100,
            old_class: N,
        };
        assert_eq!(
            plan(Action::Off, 100, Some(s)),
            vec![Step::Restore(s), Step::Forget]
        );
        // a different listener now: never touch the new one
        assert_eq!(plan(Action::Off, 101, Some(s)), vec![Step::Forget]);
        assert_eq!(plan(Action::Off, 0, Some(s)), vec![Step::Forget]);
        assert!(plan(Action::Off, 100, None).is_empty());
    }

    #[test]
    fn state_round_trips_and_rejects_junk() {
        let s = Saved {
            pid: 4242,
            old_class: N,
        };
        assert_eq!(Saved::parse(&s.format()), Some(s));
        assert_eq!(Saved::parse(""), None);
        assert_eq!(Saved::parse("0 32"), None);
        assert_eq!(Saved::parse("12"), None);
        assert_eq!(Saved::parse("x 32"), None);
    }

    #[test]
    fn never_restores_realtime() {
        assert_eq!(restorable(REALTIME_PRIORITY_CLASS.0), N);
        assert_eq!(restorable(0), N);
        assert_eq!(restorable(HIGH_PRIORITY_CLASS.0), HIGH_PRIORITY_CLASS.0);
    }

    #[test]
    fn actions_parse() {
        assert_eq!(Action::parse("on"), Some(Action::On));
        assert_eq!(Action::parse(" OFF "), Some(Action::Off));
        assert_eq!(Action::parse("high"), None);
    }

    #[test]
    fn task_xml_queues_and_passes_the_argument() {
        let x = crate::install::relay_task_xml(
            "C:\\Program Files\\continuitymicrophone\\tetherly.exe",
        );
        assert!(x.contains("<MultipleInstancesPolicy>Queue</MultipleInstancesPolicy>"));
        assert!(x.contains("<Arguments>--tool microphone relay-boost $(Arg0)</Arguments>"));
        assert!(x.contains("<UserId>S-1-5-18</UserId>"));
        assert!(x.contains(crate::install::TASK_SDDL));
    }
}
