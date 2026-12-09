//! Contract between the Tetherly host exe and a feature it runs in process.
//!
//! A feature crate exposes a typed `api` module built on these types:
//!
//! ```ignore
//! pub mod api {
//!     pub struct Options { .. }                       // typed, Default
//!     pub enum Command { .. }                         // only if the feature takes commands while running
//!     pub fn run(opts: Options, ctx: Ctx) -> i32      // blocks until stopped; the exe's exit code
//!     pub fn some_one_shot(..) -> Result<T, String>   // actions that used to be separate exe runs
//! }
//! ```
//!
//! Inside `run` a feature never exits the process, reads stdin or prints: it stops on
//! [`Ctx::stop`] and logs through [`Ctx`].

#[cfg(windows)]
pub mod arena;
pub mod cpu;
#[cfg(windows)]
pub mod dll;
pub mod elevate;
#[cfg(windows)]
pub mod precise_sleep;
#[cfg(windows)]
pub mod qpc;
pub mod setup;
pub mod thread;

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// With the `mimalloc` feature, every exe that links this crate allocates through mimalloc.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

/// What the host gives a running feature. All methods may be called from any thread.
pub trait Host: Send + Sync + 'static {
    /// One log line, without the trailing newline.
    fn log(&self, stream: Stream, line: &str);
    /// The feature is up. `detail` may be empty.
    fn ready(&self, detail: &str);
    /// A structured event, for example one status snapshot as JSON.
    fn event(&self, _kind: &str, _json: &str) {}
}

type Hook = Box<dyn FnOnce() + Send>;

struct StopState {
    stopped: bool,
    hooks: Vec<Hook>,
}

struct StopInner {
    flag: AtomicBool,
    state: Mutex<StopState>,
    cv: Condvar,
}

/// Cooperative stop signal. Cheap to clone and to poll.
#[derive(Clone)]
pub struct StopToken {
    inner: Arc<StopInner>,
}

impl Default for StopToken {
    fn default() -> Self {
        Self::new()
    }
}

impl StopToken {
    pub fn new() -> Self {
        StopToken {
            inner: Arc::new(StopInner {
                flag: AtomicBool::new(false),
                state: Mutex::new(StopState {
                    stopped: false,
                    hooks: Vec::new(),
                }),
                cv: Condvar::new(),
            }),
        }
    }

    /// Requests a stop. Runs every registered hook once, on the calling thread.
    pub fn stop(&self) {
        let hooks = {
            let mut s = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.stopped {
                return;
            }
            s.stopped = true;
            self.inner.flag.store(true, Ordering::SeqCst);
            std::mem::take(&mut s.hooks)
        };
        self.inner.cv.notify_all();
        for h in hooks {
            h();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.flag.load(Ordering::Relaxed)
    }

    /// The flag itself, for hot loops and for code that already takes an `&AtomicBool`.
    pub fn flag(&self) -> &AtomicBool {
        &self.inner.flag
    }

    /// Blocks until stopped or the timeout passes. Returns true if stopped.
    pub fn wait(&self, timeout: Duration) -> bool {
        let s = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.stopped {
            return true;
        }
        let (s, _) = self
            .inner
            .cv
            .wait_timeout_while(s, timeout, |s| !s.stopped)
            .unwrap_or_else(|e| e.into_inner());
        s.stopped
    }

    /// Blocks until stopped.
    pub fn wait_forever(&self) {
        let s = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let _s = self
            .inner
            .cv
            .wait_while(s, |s| !s.stopped)
            .unwrap_or_else(|e| e.into_inner());
    }

    /// Runs `f` when a stop is requested (at once if it already was).
    pub fn on_stop(&self, f: impl FnOnce() + Send + 'static) {
        let mut s = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.stopped {
            drop(s);
            f();
        } else {
            s.hooks.push(Box::new(f));
        }
    }
}

/// Handed to a feature's `run`.
#[derive(Clone)]
pub struct Ctx {
    host: Arc<dyn Host>,
    pub stop: StopToken,
    lines: Arc<Mutex<Receiver<String>>>,
}

/// The host's side of a [`Ctx`].
pub struct Controller {
    pub stop: StopToken,
    lines: Sender<String>,
}

impl Controller {
    /// Sends one text line to the feature.
    pub fn send_line(&self, line: impl Into<String>) -> bool {
        self.lines.send(line.into()).is_ok()
    }
}

impl Ctx {
    pub fn new(host: Arc<dyn Host>) -> (Ctx, Controller) {
        let (tx, rx) = mpsc::channel();
        let stop = StopToken::new();
        (
            Ctx {
                host,
                stop: stop.clone(),
                lines: Arc::new(Mutex::new(rx)),
            },
            Controller { stop, lines: tx },
        )
    }

    pub fn host(&self) -> &Arc<dyn Host> {
        &self.host
    }

    pub fn out(&self, line: &str) {
        self.host.log(Stream::Out, line);
    }

    pub fn err(&self, line: &str) {
        self.host.log(Stream::Err, line);
    }

    pub fn ready(&self, detail: &str) {
        self.host.ready(detail);
    }

    pub fn event(&self, kind: &str, json: &str) {
        self.host.event(kind, json);
    }

    /// Next text line from the host. `None` on timeout or when the host has gone away.
    pub fn recv_line(&self, timeout: Duration) -> Option<String> {
        let rx = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        match rx.recv_timeout(timeout) {
            Ok(l) => Some(l),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}

/// A host that prints to stdout/stderr and writes the classic `ready` line (standalone exes).
pub struct StdioHost;

// write errors ignored: a closed pipe must not panic the feature, as `println!` would
impl Host for StdioHost {
    fn log(&self, stream: Stream, line: &str) {
        use std::io::Write;
        match stream {
            Stream::Out => {
                let _ = writeln!(std::io::stdout(), "{line}");
            }
            Stream::Err => {
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        }
    }

    fn ready(&self, detail: &str) {
        use std::io::Write;
        let mut o = std::io::stdout();
        let _ = if detail.is_empty() {
            writeln!(o, "ready")
        } else {
            writeln!(o, "ready {detail}")
        };
        let _ = o.flush();
    }

    fn event(&self, _kind: &str, json: &str) {
        use std::io::Write;
        let mut o = std::io::stdout();
        let _ = writeln!(o, "{json}");
        let _ = o.flush();
    }
}

pub mod process {
    //! Reference-counted process-wide settings: applied by the first holder, restored when the
    //! last one drops.

    use super::*;

    pub const PRIORITY_CLASS: &str = "priority-class";
    pub const GPU_PRIORITY: &str = "gpu-priority";
    pub const POWER_THROTTLING: &str = "power-throttling";
    pub const TIMER_RESOLUTION: &str = "timer-resolution";
    pub const KEEP_AWAKE: &str = "keep-awake";
    pub const WORKING_SET: &str = "working-set";

    type Restore = Box<dyn FnOnce() + Send>;

    struct Entry {
        users: usize,
        restore: Option<Restore>,
        value: Arc<dyn Any + Send + Sync>,
    }

    fn table() -> &'static Mutex<HashMap<&'static str, Entry>> {
        static T: OnceLock<Mutex<HashMap<&'static str, Entry>>> = OnceLock::new();
        T.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Held by a feature for as long as it needs the setting.
    pub struct Shared {
        key: &'static str,
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            let restore = {
                let mut t = table().lock().unwrap_or_else(|e| e.into_inner());
                match t.get_mut(self.key) {
                    Some(e) if e.users > 1 => {
                        e.users -= 1;
                        None
                    }
                    Some(_) => t.remove(self.key).and_then(|e| e.restore),
                    None => None,
                }
            };
            if let Some(r) = restore {
                r();
            }
        }
    }

    /// Applies a process-wide setting once and restores it when the last holder lets go.
    /// `apply` runs only for the first holder and returns (value shared with later holders, undo).
    pub fn shared<T, R>(key: &'static str, apply: impl FnOnce() -> (T, R)) -> (Shared, Arc<T>)
    where
        T: Any + Send + Sync,
        R: FnOnce() + Send + 'static,
    {
        let mut t = table().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = t.get_mut(key) {
            if let Ok(v) = e.value.clone().downcast::<T>() {
                e.users += 1;
                return (Shared { key }, v);
            }
        }
        let (value, restore) = apply();
        let value = Arc::new(value);
        match t.get_mut(key) {
            // same key with another value type: count the user, keep the first restore
            Some(e) => e.users += 1,
            None => {
                t.insert(
                    key,
                    Entry {
                        users: 1,
                        restore: Some(Box::new(restore)),
                        value: value.clone(),
                    },
                );
            }
        }
        (Shared { key }, value)
    }

    /// How many holders a key has right now (for tests and status output).
    pub fn holders(key: &str) -> usize {
        table()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|e| e.users)
            .unwrap_or(0)
    }

    /// What [`realtime`] holds. Dropping it lets go of each key.
    pub struct RealtimeHold {
        _guards: Vec<Shared>,
        /// One line on what was applied.
        pub report: String,
    }

    /// Takes HIGH priority class, power throttling off, a 1 ms timer and keep-awake.
    /// Values are `bool`, the type the camera uses for these keys, so either may take them first.
    pub fn realtime(reason: &str) -> RealtimeHold {
        let mut guards = Vec::new();
        let mut parts = Vec::new();
        #[cfg(windows)]
        {
            let (g, v) = shared(PRIORITY_CLASS, guards::high_priority);
            guards.push(g);
            if *v {
                parts.push("HIGH priority class");
            }
            let (g, v) = shared(POWER_THROTTLING, guards::throttling_off);
            guards.push(g);
            if *v {
                parts.push("power throttling off");
            }
            let (g, v) = shared(TIMER_RESOLUTION, guards::timer_1ms);
            guards.push(g);
            if *v {
                parts.push("1 ms timer");
            }
            let why = reason.to_string();
            let (g, v) = shared(KEEP_AWAKE, move || guards::keep_awake(&why, false));
            guards.push(g);
            if *v {
                parts.push("kept awake");
            }
        }
        #[cfg(not(windows))]
        let _ = reason;
        RealtimeHold {
            _guards: guards,
            report: parts.join(", "),
        }
    }

    #[cfg(windows)]
    mod guards;
    #[cfg(windows)]
    pub use guards::{
        active_scheme, active_scheme_name, gpu_class_name, gpu_priority_guard, gpu_priority_of,
        have_lock_memory_privilege, keep_awake_guard, priority_class_guard, restorable_class,
        restorable_gpu_class, service_pid, set_gpu_class, set_gpu_priority, set_throttling,
        set_throttling_mask, throttling_guard, working_set_guard,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Capture(Mutex<Vec<String>>);
    impl Host for Capture {
        fn log(&self, _s: Stream, line: &str) {
            self.0.lock().unwrap().push(line.to_string());
        }
        fn ready(&self, detail: &str) {
            self.0.lock().unwrap().push(format!("ready {detail}"));
        }
    }

    #[test]
    fn stop_runs_hooks_once_and_wakes_waiters() {
        let t = StopToken::new();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        t.on_stop(move || {
            n2.fetch_add(1, Ordering::SeqCst);
        });
        assert!(!t.wait(Duration::from_millis(5)));
        let t2 = t.clone();
        let w = std::thread::spawn(move || t2.wait(Duration::from_secs(5)));
        t.stop();
        t.stop();
        assert!(w.join().unwrap());
        assert_eq!(n.load(Ordering::SeqCst), 1);
        let n3 = n.clone();
        t.on_stop(move || {
            n3.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(
            n.load(Ordering::SeqCst),
            2,
            "a hook added after stop runs at once"
        );
        assert!(t.is_stopped());
    }

    #[test]
    fn ctx_routes_logs_ready_and_lines() {
        let cap = Arc::new(Capture(Mutex::new(Vec::new())));
        let (ctx, ctl) = Ctx::new(cap.clone());
        ctx.out("hello");
        ctx.ready("P:");
        assert!(ctl.send_line("answer"));
        assert_eq!(
            ctx.recv_line(Duration::from_millis(100)).as_deref(),
            Some("answer")
        );
        assert_eq!(ctx.recv_line(Duration::from_millis(5)), None);
        ctl.stop.stop();
        assert!(ctx.stop.is_stopped());
        assert_eq!(
            *cap.0.lock().unwrap(),
            vec!["hello".to_string(), "ready P:".to_string()]
        );
    }

    #[test]
    fn realtime_hold_takes_and_releases_the_shared_keys() {
        let a = process::realtime("test");
        let b = process::realtime("test");
        for k in [
            process::PRIORITY_CLASS,
            process::POWER_THROTTLING,
            process::TIMER_RESOLUTION,
            process::KEEP_AWAKE,
        ] {
            assert_eq!(
                process::holders(k),
                if cfg!(windows) { 2 } else { 0 },
                "{k}"
            );
        }
        assert_eq!(a.report, b.report);
        drop(a);
        drop(b);
        for k in [
            process::PRIORITY_CLASS,
            process::POWER_THROTTLING,
            process::TIMER_RESOLUTION,
            process::KEEP_AWAKE,
        ] {
            assert_eq!(process::holders(k), 0, "{k}");
        }
    }

    #[test]
    fn shared_setting_applies_once_and_restores_last() {
        static APPLIED: AtomicUsize = AtomicUsize::new(0);
        static RESTORED: AtomicUsize = AtomicUsize::new(0);
        let acquire = || {
            process::shared("test-key", || {
                APPLIED.fetch_add(1, Ordering::SeqCst);
                (42u32, || {
                    RESTORED.fetch_add(1, Ordering::SeqCst);
                })
            })
        };
        let (a, va) = acquire();
        let (b, vb) = acquire();
        assert_eq!((*va, *vb), (42, 42));
        assert_eq!(APPLIED.load(Ordering::SeqCst), 1);
        assert_eq!(process::holders("test-key"), 2);
        drop(a);
        assert_eq!(RESTORED.load(Ordering::SeqCst), 0);
        drop(b);
        assert_eq!(RESTORED.load(Ordering::SeqCst), 1);
        assert_eq!(process::holders("test-key"), 0);
        let (c, _) = acquire();
        assert_eq!(APPLIED.load(Ordering::SeqCst), 2);
        drop(c);
        assert_eq!(RESTORED.load(Ordering::SeqCst), 2);
    }
}
