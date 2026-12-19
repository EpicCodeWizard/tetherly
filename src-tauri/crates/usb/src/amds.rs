//! The usbmux service (csmuxd on 127.0.0.1:[`crate::usbmux::port`]): finding the process that
//! listens there, and keeping it (and the camera's Frame Server) at HIGH priority while a feature
//! streams through it. HIGH is the ceiling: REALTIME is never set and never restored to (the
//! muxd is busy for every USB packet; at REALTIME Apple's once froze the whole PC). Apple's
//! service is never looked up or touched here. The power plan is never
//! touched.
//!
//! Boost keys are shared by every feature in the process: the first holder applies, the others
//! join, and the restore runs when the last holder lets go.

use tetherly_windows::process::{self, Shared};
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::System::Threading::*;

/// Value: the pid the first holder boosted (0 when it joined).
pub const AMDS_BOOST: &str = "amds-boost";
pub const FRAME_SERVER_BOOST: &str = "frameserver-boost";

/// The pid listening on TCP `port` (on 127.0.0.1 only with `loopback_only`), 0 if none.
pub fn listener_pid(port: u16, loopback_only: bool) -> u32 {
    unsafe {
        let mut size = 0u32;
        let _ = GetExtendedTcpTable(None, &mut size, false, AF_INET.0 as u32, TCP_TABLE_OWNER_PID_LISTENER, 0);
        let mut buf = vec![0u64; (size as usize + 4096) / 8];
        size = (buf.len() * 8) as u32;
        if GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as _),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        ) != 0
        {
            return 0;
        }
        let t = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize);
        rows.iter()
            .find(|r| {
                u16::from_be(r.dwLocalPort as u16) == port
                    && (!loopback_only || r.dwLocalAddr == u32::from_ne_bytes([127, 0, 0, 1]))
            })
            .map_or(0, |r| r.dwOwningPid)
    }
}

/// The usbmux service in use ([`crate::usbmux::port`]): whoever listens on it on 127.0.0.1.
pub fn muxd_pid() -> u32 {
    listener_pid(crate::usbmux::port(), true)
}

/// A process's priority class, None when it cannot be read.
pub fn priority_of(pid: u32) -> Option<u32> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let c = GetPriorityClass(h);
        let _ = CloseHandle(h);
        (c != 0).then_some(c)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskError {
    NotInstalled,
    Failed(String),
}

/// Starts (true) or ends (false) a boost done by an elevated scheduled task when this process
/// may not open the service itself (the microphone's relay priority task).
pub type Task = fn(bool) -> Result<(), TaskError>;

/// How a feature boosts.
#[derive(Clone, Copy)]
pub struct BoostRules {
    /// Also the GPU scheduling class HIGH (camera, mirror).
    pub gpu: bool,
    /// Ends the "cannot open" line ("run elevated to boost it").
    pub elevate_hint: &'static str,
    /// After a refusal keep holding the key (camera) instead of letting it go.
    pub keep_key_when_denied: bool,
    /// Put HIGH back when another program lowered it (microphone).
    pub reassert: bool,
    /// When the service cannot be opened (microphone).
    pub task: Option<Task>,
}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

pub type Restore = Box<dyn FnOnce() + Send>;
/// (Ok((open handle, line)) or Err(line), restore).
pub type Applied = (Result<(HANDLE, String), String>, Restore);

/// HIGH priority class and efficiency mode off (and the GPU class with `rules.gpu`) on `pid`.
/// The restore puts back what was there and closes the handle.
pub fn apply_boost(pid: u32, label: &str, rules: &BoostRules) -> Applied {
    unsafe {
        let h = OpenProcess(
            PROCESS_SET_INFORMATION
                | PROCESS_SET_LIMITED_INFORMATION
                | PROCESS_QUERY_LIMITED_INFORMATION
                | PROCESS_QUERY_INFORMATION,
            false,
            pid,
        )
        .or_else(|_| OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid));
        let h = match h {
            Ok(h) => h,
            Err(_) => {
                let msg = format!(
                    "{label} (pid {pid}): cannot open (error {}; {})",
                    GetLastError().0,
                    rules.elevate_hint
                );
                return (Err(msg), Box::new(|| {}));
            }
        };
        let old_class = process::restorable_class(GetPriorityClass(h));
        let old_gpu = if rules.gpu { process::restorable_gpu_class(h) } else { -1 };
        let _ = SetPriorityClass(h, HIGH_PRIORITY_CLASS);
        let cls = GetPriorityClass(h);
        let eco = process::set_throttling(h, true);
        let mut line = format!(
            "{label} (pid {pid}): priority {}, efficiency mode {}",
            if cls == HIGH_PRIORITY_CLASS.0 { "HIGH" } else { "unchanged (denied)" },
            if eco { "off" } else { "unchanged (denied)" }
        );
        if rules.gpu {
            line += &format!(", GPU priority {}", process::gpu_class_name(process::set_gpu_priority(h)));
        }
        let owned = SendHandle(h);
        let restore = Box::new(move || {
            let owned = owned;
            let _ = SetPriorityClass(owned.0, PROCESS_CREATION_FLAGS(old_class));
            process::set_throttling(owned.0, false);
            if old_gpu >= 0 {
                process::set_gpu_class(owned.0, old_gpu);
            }
            let _ = CloseHandle(owned.0);
        });
        (Ok((h, line)), restore)
    }
}

pub enum Outcome {
    Direct(HANDLE, String),
    Task,
    /// Refused; the line says why (empty: another holder took the key meanwhile).
    Denied(String),
}

/// Applies once for the process: directly when the service can be opened, else through
/// `task`, else not at all with one line.
pub fn acquire_boost(
    key: &'static str,
    pid: u32,
    label: &str,
    apply: impl FnOnce(u32, &str) -> Applied,
    task: Option<Task>,
) -> (Shared, Outcome) {
    let mut outcome = None;
    let (g, _) = process::shared(key, || {
        let (r, restore) = apply(pid, label);
        match r {
            Ok((h, line)) => {
                outcome = Some(Outcome::Direct(h, line));
                (pid, restore)
            }
            Err(msg) => match task.map(|t| (t, t(true))) {
                None => {
                    outcome = Some(Outcome::Denied(msg));
                    (pid, restore)
                }
                Some((t, Ok(()))) => {
                    outcome = Some(Outcome::Task);
                    let off: Restore = Box::new(move || {
                        let _ = t(false);
                    });
                    (pid, off)
                }
                Some((_, Err(TaskError::NotInstalled))) => {
                    outcome = Some(Outcome::Denied(format!(
                        "{msg}; the relay priority task is not installed (run Set up)"
                    )));
                    (pid, restore)
                }
                Some((_, Err(TaskError::Failed(e)))) => {
                    outcome = Some(Outcome::Denied(format!("{msg}; the relay priority task did not start ({e})")));
                    (pid, restore)
                }
            },
        }
    });
    (g, outcome.unwrap_or(Outcome::Denied(String::new())))
}

/// One boosted process, followed across restarts of the service.
#[derive(Default)]
pub struct Boost {
    pid: u32,
    guard: Option<Shared>,
    /// Closed by the shared restore.
    h: Option<SendHandle>,
    denied: bool,
    /// When to check once what the task did.
    task_check: Option<std::time::Instant>,
}

impl Boost {
    /// Call every second or so with the service's current pid (0: not running). Returns lines
    /// worth logging.
    pub fn refresh(&mut self, key: &'static str, pid: u32, label: &str, rules: &BoostRules) -> Vec<String> {
        let mut out = Vec::new();
        let r = self.step(key, pid, label, rules, |p, l| apply_boost(p, l, rules));
        if !r.is_empty() {
            out.push(r);
        }
        let r = self.check_task(label);
        if !r.is_empty() {
            out.push(r);
        }
        out
    }

    fn step(
        &mut self,
        key: &'static str,
        pid: u32,
        label: &str,
        rules: &BoostRules,
        apply: impl FnOnce(u32, &str) -> Applied,
    ) -> String {
        if pid == 0 {
            if self.guard.is_some() {
                self.release();
                return format!("{label}: process gone; boost dropped");
            }
            return String::new();
        }
        if pid == self.pid && self.denied {
            return String::new();
        }
        if let (true, true, Some(h)) = (pid == self.pid, rules.reassert, &self.h) {
            // another tool (a run restoring its own boost on exit) may have lowered it
            if unsafe { GetPriorityClass(h.0) } == HIGH_PRIORITY_CLASS.0 {
                return String::new();
            }
            unsafe {
                let _ = SetPriorityClass(h.0, HIGH_PRIORITY_CLASS);
            }
            return format!("{label}: priority was lowered by another program; back to HIGH");
        }
        if pid == self.pid && self.guard.is_some() {
            return String::new();
        }
        self.release();
        self.pid = pid;
        // another feature here already boosts it: just hold the key
        if process::holders(key) > 0 {
            let (g, _) = process::shared(key, || (0u32, || {}));
            self.guard = Some(g);
            return format!("{label} (pid {pid}): already boosted in this process");
        }
        let (g, outcome) = acquire_boost(key, pid, label, apply, rules.task);
        self.guard = Some(g);
        match outcome {
            Outcome::Direct(h, line) => {
                self.h = Some(SendHandle(h));
                line
            }
            Outcome::Task => {
                self.task_check = Some(std::time::Instant::now() + std::time::Duration::from_millis(1500));
                format!("{label} (pid {pid}): HIGH requested through the relay priority task")
            }
            Outcome::Denied(msg) if msg.is_empty() => {
                format!("{label} (pid {pid}): already boosted in this process")
            }
            Outcome::Denied(msg) => {
                self.denied = true;
                if !rules.keep_key_when_denied {
                    self.guard = None;
                }
                msg
            }
        }
    }

    fn check_task(&mut self, label: &str) -> String {
        match self.task_check {
            Some(at) if std::time::Instant::now() >= at => {
                self.task_check = None;
                match priority_of(self.pid) {
                    Some(c) if c == HIGH_PRIORITY_CLASS.0 => {
                        format!("{label} (pid {}): HIGH (set by the relay priority task)", self.pid)
                    }
                    Some(_) => format!(
                        "{label} (pid {}): the relay priority task ran but the priority is unchanged",
                        self.pid
                    ),
                    None => String::new(),
                }
            }
            _ => String::new(),
        }
    }

    /// Lets go; the restore runs once no other holder is left.
    pub fn release(&mut self) {
        *self = Boost::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    const RULES: BoostRules = BoostRules {
        gpu: false,
        elevate_hint: "run elevated to boost it",
        keep_key_when_denied: false,
        reassert: false,
        task: None,
    };

    fn denied(pid: u32, label: &str) -> Applied {
        (Err(format!("{label} (pid {pid}): cannot open")), Box::new(|| {}))
    }

    static CALLS: Mutex<Vec<(&'static str, bool)>> = Mutex::new(Vec::new());
    fn task_ok(on: bool) -> Result<(), TaskError> {
        CALLS.lock().unwrap().push(("ok", on));
        Ok(())
    }
    fn task_missing(on: bool) -> Result<(), TaskError> {
        CALLS.lock().unwrap().push(("missing", on));
        Err(TaskError::NotInstalled)
    }
    fn calls(tag: &str) -> Vec<bool> {
        CALLS.lock().unwrap().iter().filter(|c| c.0 == tag).map(|c| c.1).collect()
    }

    #[test]
    fn denied_boost_goes_through_the_task_and_the_last_holder_restores() {
        let key = "amds-boost-test-task";
        let (g, o) = acquire_boost(key, 7, "relay", denied, Some(task_ok));
        assert!(matches!(o, Outcome::Task));
        assert_eq!(calls("ok"), vec![true]);
        // a second holder joins without starting the task again
        let (g2, v) = process::shared(key, || (0u32, || {}));
        assert_eq!(*v, 7);
        drop(g);
        assert_eq!(calls("ok"), vec![true]);
        drop(g2);
        assert_eq!(calls("ok"), vec![true, false]);
        assert_eq!(process::holders(key), 0);
    }

    #[test]
    fn without_the_task_it_falls_back_with_one_line() {
        let key = "amds-boost-test-missing";
        let (g, o) = acquire_boost(key, 8, "relay", denied, Some(task_missing));
        let Outcome::Denied(msg) = o else { panic!("expected the fallback") };
        assert!(msg.contains("cannot open") && msg.contains("not installed"), "{msg}");
        assert!(!msg.contains('\n'));
        drop(g);
        // no "off" for a boost that never happened
        assert_eq!(calls("missing"), vec![true]);
    }

    #[test]
    fn direct_boost_never_starts_the_task() {
        let key = "amds-boost-test-direct";
        let restored = Arc::new(AtomicBool::new(false));
        let r2 = restored.clone();
        let apply = move |_pid: u32, _l: &str| -> Applied {
            (
                Ok((HANDLE::default(), "HIGH".into())),
                Box::new(move || r2.store(true, Ordering::SeqCst)),
            )
        };
        fn never(_: bool) -> Result<(), TaskError> {
            panic!("the task must not run")
        }
        let (g, o) = acquire_boost(key, 9, "relay", apply, Some(never));
        assert!(matches!(o, Outcome::Direct(..)));
        drop(g);
        assert!(restored.load(Ordering::SeqCst));
    }

    /// Another feature holds the key with its own value type: this one joins without applying.
    #[test]
    fn joins_a_key_held_with_another_type() {
        let key = "amds-boost-test-join";
        let (other, _) = process::shared(key, || (String::from("mic"), || {}));
        let applied = Arc::new(AtomicU32::new(0));
        let a2 = applied.clone();
        let mut b = Boost::default();
        let line = b.step(key, 42, "svc", &RULES, move |p, l| {
            a2.fetch_add(1, Ordering::SeqCst);
            denied(p, l)
        });
        assert_eq!(applied.load(Ordering::SeqCst), 0);
        assert_eq!(line, "svc (pid 42): already boosted in this process");
        assert_eq!(process::holders(key), 2);
        drop(other);
        drop(b);
        assert_eq!(process::holders(key), 0);
    }

    /// Applied once; the restore runs when the last holder of any type goes; a refusal is
    /// reported once and, with `keep_key_when_denied`, the key stays held.
    #[test]
    fn restore_once_and_denial_rules() {
        let key = "amds-boost-test-restore";
        let restored = Arc::new(AtomicU32::new(0));
        let r2 = restored.clone();
        let mut b1 = Boost::default();
        let line = b1.step(key, 7, "svc", &RULES, move |_, _| {
            (
                Ok((HANDLE::default(), "applied".into())),
                Box::new(move || {
                    r2.fetch_add(1, Ordering::SeqCst);
                }),
            )
        });
        assert_eq!(line, "applied");
        assert_eq!(b1.step(key, 7, "svc", &RULES, |_, _| panic!("must not apply twice")), "");
        let (g2, _) = process::shared(key, || (0u32, || {}));
        b1.release();
        assert_eq!(restored.load(Ordering::SeqCst), 0);
        drop(g2);
        assert_eq!(restored.load(Ordering::SeqCst), 1);

        let key = "amds-boost-test-denied";
        let mut b = Boost::default();
        assert!(b.step(key, 5, "svc", &RULES, denied).contains("cannot open"));
        assert_eq!(process::holders(key), 0);
        assert_eq!(b.step(key, 5, "svc", &RULES, denied), "");
        let keep = BoostRules { keep_key_when_denied: true, ..RULES };
        let mut c = Boost::default();
        assert!(c.step(key, 6, "svc", &keep, denied).contains("cannot open"));
        assert_eq!(process::holders(key), 1);
        assert_eq!(c.step(key, 0, "svc", &keep, denied), "svc: process gone; boost dropped");
        assert_eq!(process::holders(key), 0);
    }

    #[test]
    fn finds_no_listener_on_a_closed_port() {
        assert_eq!(listener_pid(1, true), 0);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert_eq!(listener_pid(port, true), std::process::id());
    }
}
