//! Console text of a feature: lines go to the run's [`Ctx`] (or a buffer), else to stdout/stderr
//! or nowhere, as the feature's console is set up. Also the feature's verbose and quit flags,
//! bridged from `Ctx::stop`. Never on a hot path, except [`Console::quit`] and
//! [`Console::verbose`], which are one relaxed load.
//!
//! One static [`Console`] per feature (below). Log through the macros:
//!
//! ```ignore
//! logging::info!(&logging::console::CAMERA; "decoder: {name}");
//! ```

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tetherly_windows::Ctx;

/// Where a console's lines go.
#[derive(Clone)]
pub enum Sink {
    /// stdout/stderr (or nothing, for a console without stdio).
    Stdio,
    Host(Ctx),
    /// Each line plus `\n`.
    Buffer(Arc<Mutex<String>>),
}

/// What `ready` writes when no host is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyLine {
    /// `ready {detail}`, even for an empty detail.
    Prefixed,
    /// `ready`, or `ready {detail}`.
    Trimmed,
    /// `detail`, or `ready` when it is empty.
    Detail,
}

pub struct Console {
    sink: RwLock<Option<Sink>>,
    pub verbose: AtomicBool,
    pub quit: AtomicBool,
    /// Called when the quit flag is set, so a loop that waits between looks at the flag can be
    /// woken instead of finishing its wait.
    quit_waker: RwLock<Option<QuitWaker>>,
    run: AtomicU64,
    /// Without a host or buffer: print on stdout/stderr (true) or drop the line.
    stdio: bool,
    ready_line: ReadyLine,
}

/// See [`Console::set_quit_waker`].
pub type QuitWaker = Arc<dyn Fn() + Send + Sync>;

/// One writer at a time on stdout/stderr.
static OUT_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static ENTERED: Cell<Option<&'static Console>> = const { Cell::new(None) };
    static CAPTURE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Runs `f` with every console line this thread writes captured instead of sent; returns `f`'s
/// result and the lines.
pub fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
    let r = f();
    let lines = CAPTURE.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (r, lines)
}

pub const WARNING: &str = "\x1b[33mwarning:\x1b[0m ";
pub const ERROR: &str = "\x1b[31merror:\x1b[0m ";
pub const VERBOSE: &str = "  ";

pub static CAMERA: Console = Console::new(true, ReadyLine::Prefixed);
pub static MIRROR: Console = Console::new(true, ReadyLine::Detail);
/// csmuxd's threads, run by the screen mirror.
pub static MUXD: Console = Console::new(true, ReadyLine::Detail);
pub static MICROPHONE: Console = Console::new(true, ReadyLine::Trimmed);
pub static NOTIFICATIONS: Console = Console::new(false, ReadyLine::Prefixed);
pub static PHONE: Console = Console::new(true, ReadyLine::Prefixed);

/// The screen mirror's console for this thread: [`MUXD`] on csmuxd threads, else [`MIRROR`].
#[inline]
pub fn mirror() -> &'static Console {
    MIRROR.here()
}

/// Restores the previous sink when dropped.
#[must_use]
pub struct Scope {
    console: &'static Console,
    prev: Option<Sink>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        *self.console.sink.write().unwrap_or_else(|e| e.into_inner()) = self.prev.take();
    }
}

impl Console {
    pub const fn new(stdio: bool, ready_line: ReadyLine) -> Console {
        Console {
            sink: RwLock::new(None),
            verbose: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            quit_waker: RwLock::new(None),
            run: AtomicU64::new(0),
            stdio,
            ready_line,
        }
    }

    /// This thread logs to `self` from now on, wherever [`Console::here`] is asked.
    pub fn enter(&'static self) {
        ENTERED.with(|c| c.set(Some(self)));
    }

    /// The console this thread entered, or `self`.
    #[inline]
    pub fn here(&'static self) -> &'static Console {
        ENTERED.with(|c| c.get()).unwrap_or(self)
    }

    #[inline]
    pub fn quit(&self) -> bool {
        self.quit.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn verbose(&self) -> bool {
        self.verbose.load(Ordering::Relaxed)
    }

    pub fn request_quit(&self) {
        self.quit.store(true, Ordering::SeqCst);
        self.wake_quit();
    }

    /// `f` runs on the stopping thread each time the quit flag is set, until replaced; None
    /// clears it. Keep it to a wake-up (a notify, an event): it must not block.
    pub fn set_quit_waker(&self, f: Option<QuitWaker>) {
        *self.quit_waker.write().unwrap_or_else(|e| e.into_inner()) = f;
    }

    fn wake_quit(&self) {
        let f = self.quit_waker.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = f {
            f();
        }
    }

    /// Starts a run: clears the quit flag, sets it when `Ctx::stop` fires for this run (a host
    /// sink), and routes lines to `sink` until the scope drops.
    pub fn begin(&'static self, sink: Sink) -> Scope {
        let id = self.new_run();
        self.quit.store(false, Ordering::SeqCst);
        if let Sink::Host(ctx) = &sink {
            self.bridge_stop(ctx, id);
        }
        self.route(sink)
    }

    /// Routes lines to `sink` until the scope drops. The quit flag is left alone.
    pub fn route(&'static self, sink: Sink) -> Scope {
        let prev = self
            .sink
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(sink);
        Scope {
            console: self,
            prev,
        }
    }

    /// Starts a run until [`Console::end`]: this thread enters the console, the quit flag is
    /// cleared and bridged from `ctx.stop`, `verbose` is set and lines go to `ctx`.
    pub fn attach(&'static self, ctx: &Ctx, verbose: bool) -> u64 {
        self.enter();
        let id = self.new_run();
        self.quit.store(false, Ordering::SeqCst);
        self.verbose.store(verbose, Ordering::Relaxed);
        *self.sink.write().unwrap_or_else(|e| e.into_inner()) = Some(Sink::Host(ctx.clone()));
        self.bridge_stop(ctx, id);
        id
    }

    /// Ends the run [`Console::attach`] started: a later stop of its `Ctx` no longer sets quit.
    pub fn end(&self) {
        self.new_run();
        *self.sink.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.verbose.store(false, Ordering::Relaxed);
    }

    fn new_run(&self) -> u64 {
        self.run.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn bridge_stop(&'static self, ctx: &Ctx, id: u64) {
        // a stop for an earlier run must not touch a later one
        ctx.stop.on_stop(move || {
            if self.run.load(Ordering::SeqCst) == id {
                self.quit.store(true, Ordering::SeqCst);
                self.wake_quit();
            }
        });
    }

    fn sink(&self) -> Option<Sink> {
        self.sink.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn write_line(&self, err: bool, prefix: &str, msg: &str) {
        let captured = CAPTURE.with(|c| {
            if let Some(v) = c.borrow_mut().as_mut() {
                v.push(format!("{prefix}{msg}"));
                true
            } else {
                false
            }
        });
        if captured {
            return;
        }
        match self.sink() {
            Some(Sink::Host(ctx)) => {
                let l = format!("{prefix}{msg}");
                if err {
                    ctx.err(&l);
                } else {
                    ctx.out(&l);
                }
            }
            Some(Sink::Buffer(b)) => {
                let mut b = b.lock().unwrap_or_else(|e| e.into_inner());
                b.push_str(prefix);
                b.push_str(msg);
                b.push('\n');
            }
            Some(Sink::Stdio) | None if self.stdio => {
                let _g = OUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                if err {
                    let mut e = std::io::stderr().lock();
                    let _ = writeln!(e, "{prefix}{msg}");
                    let _ = e.flush();
                } else {
                    let mut o = std::io::stdout().lock();
                    let _ = writeln!(o, "{prefix}{msg}");
                    let _ = o.flush();
                }
            }
            _ => {}
        }
    }

    pub fn out(&self, line: &str) {
        self.write_line(false, "", line);
    }

    pub fn err(&self, line: &str) {
        self.write_line(true, "", line);
    }

    /// Stderr text that may span lines: one line each.
    pub fn err_text(&self, text: &str) {
        for line in text.split('\n') {
            self.err(line);
        }
    }

    /// Dropped without a host.
    pub fn event(&self, kind: &str, json: &str) {
        if let Some(Sink::Host(ctx)) = self.sink() {
            ctx.event(kind, json);
        }
    }

    pub fn ready(&self, detail: &str) {
        if let Some(Sink::Host(ctx)) = self.sink() {
            return ctx.ready(detail);
        }
        let line = match self.ready_line {
            ReadyLine::Prefixed => format!("ready {detail}"),
            ReadyLine::Trimmed if detail.is_empty() => "ready".to_string(),
            ReadyLine::Trimmed => format!("ready {detail}"),
            ReadyLine::Detail if detail.is_empty() => "ready".to_string(),
            ReadyLine::Detail => detail.to_string(),
        };
        self.write_line(false, "", &line);
    }

    /// A red-framed block for a condition the user must see.
    pub fn banner(&self, title: &str, body: &str) {
        let text = format!(
            "\n\x1b[41;97m !!! {title} !!! \x1b[0m\n{body}\n\x1b[41;97m {:w$} \x1b[0m\n",
            "",
            w = title.len() + 8
        );
        self.write_line(false, "", &text);
    }

    /// With CAMERAFY_MEMTRACE set: private working set / commit at a startup checkpoint.
    pub fn mem_checkpoint(&self, label: &str) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("CAMERAFY_MEMTRACE").is_some()) {
            return;
        }
        use windows::Win32::System::ProcessStatus::*;
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut m = PROCESS_MEMORY_COUNTERS_EX2 {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
            ..Default::default()
        };
        unsafe {
            if GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
                m.cb,
            )
            .is_err()
            {
                return;
            }
        }
        self.write_line(
            false,
            "",
            &format!(
                "[mem] {label:<34} private WS {:7.1} MB  WS {:7.1} MB  commit {:7.1} MB",
                m.PrivateWorkingSetSize as f64 / 1048576.0,
                m.WorkingSetSize as f64 / 1048576.0,
                m.PrivateUsage as f64 / 1048576.0
            ),
        );
    }
}

/// `logging::info!(console; "fmt", args..)`: one line on stdout (or the host's out).
#[macro_export]
macro_rules! info {
    ($c:expr; $($a:tt)*) => { $c.write_line(false, "", &format!($($a)*)) };
}

/// A yellow `warning:` line on stdout.
#[macro_export]
macro_rules! warn {
    ($c:expr; $($a:tt)*) => { $c.write_line(false, $crate::console::WARNING, &format!($($a)*)) };
}

/// A red `error:` line on stderr.
#[macro_export]
macro_rules! error {
    ($c:expr; $($a:tt)*) => { $c.write_line(true, $crate::console::ERROR, &format!($($a)*)) };
}

/// An indented line, formatted only when the console is verbose.
#[macro_export]
macro_rules! verbose {
    ($c:expr; $($a:tt)*) => {{
        let c = $c;
        if c.verbose() {
            c.write_line(false, $crate::console::VERBOSE, &format!($($a)*))
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    static T: Console = Console::new(false, ReadyLine::Prefixed);

    #[test]
    fn buffer_scope_and_ready_lines() {
        let buf = Arc::new(Mutex::new(String::new()));
        {
            let _s = T.route(Sink::Buffer(buf.clone()));
            crate::info!(&T; "a {}", 1);
            crate::warn!(&T; "b");
            T.verbose.store(true, Ordering::Relaxed);
            crate::verbose!(&T; "c");
            T.ready("x");
        }
        T.out("dropped: no stdio and no sink");
        assert_eq!(
            *buf.lock().unwrap(),
            "a 1\n\x1b[33mwarning:\x1b[0m b\n  c\nready x\n"
        );
        let r = |rl: ReadyLine, d: &str| {
            let c: &'static Console = Box::leak(Box::new(Console::new(false, rl)));
            let buf = Arc::new(Mutex::new(String::new()));
            let _s = c.route(Sink::Buffer(buf.clone()));
            c.ready(d);
            let s = buf.lock().unwrap().clone();
            s
        };
        assert_eq!(r(ReadyLine::Prefixed, ""), "ready \n");
        assert_eq!(r(ReadyLine::Trimmed, ""), "ready\n");
        assert_eq!(r(ReadyLine::Trimmed, "d"), "ready d\n");
        assert_eq!(r(ReadyLine::Detail, ""), "ready\n");
        assert_eq!(r(ReadyLine::Detail, "d"), "d\n");
    }

    #[test]
    fn capture_takes_this_threads_lines() {
        let ((), lines) = capture(|| {
            crate::error!(&T; "e{}", 1);
            T.out("o");
        });
        assert_eq!(lines, vec!["[31merror:[0m e1", "o"]);
    }

    #[test]
    fn here_follows_enter() {
        static A: Console = Console::new(false, ReadyLine::Prefixed);
        static B: Console = Console::new(false, ReadyLine::Prefixed);
        std::thread::spawn(|| {
            assert!(std::ptr::eq(A.here(), &A));
            B.enter();
            assert!(std::ptr::eq(A.here(), &B));
        })
        .join()
        .unwrap();
    }
}
