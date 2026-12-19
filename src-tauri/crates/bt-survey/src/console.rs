//! Keyboard input (stalls, y/N prompts, ending a live window with Enter), the cleanup registry
//! that restores system changes, and the Ctrl+C handler that runs it.

use crate::log;
use std::io::BufRead;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static INPUT: OnceLock<Mutex<Receiver<Option<String>>>> = OnceLock::new();

/// Starts the stdin reader thread. A closed stdin (piped run) answers every stall at once and
/// every y/N with the default No.
pub fn init_input() {
    INPUT.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("stdin".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                let mut lock = stdin.lock();
                loop {
                    let mut s = String::new();
                    match lock.read_line(&mut s) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(None);
                            return;
                        }
                        Ok(_) => {
                            if tx.send(Some(s.trim_end_matches(['\r', '\n']).to_string())).is_err() {
                                return;
                            }
                        }
                    }
                }
            })
            .ok();
        Mutex::new(rx)
    });
}

/// Next line typed, `None` at end of input.
fn read_line() -> Option<String> {
    let rx = INPUT.get()?.lock().unwrap_or_else(|e| e.into_inner());
    rx.recv().ok().flatten()
}

/// Throws away lines typed ahead (so an old Enter does not skip a stall).
fn drain() {
    if let Some(rx) = INPUT.get() {
        let rx = rx.lock().unwrap_or_else(|e| e.into_inner());
        while let Ok(Some(_)) = rx.try_recv() {}
    }
}

/// True once if Enter was pressed since the last check.
pub fn enter_pressed() -> bool {
    let Some(rx) = INPUT.get() else { return false };
    let rx = rx.lock().unwrap_or_else(|e| e.into_inner());
    match rx.try_recv() {
        Ok(Some(_)) => true,
        Ok(None) | Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => false,
    }
}

/// Prints the message and waits for Enter.
pub fn stall(msg: &str) {
    drain();
    log::line("");
    log::line(&format!(">>> {msg}"));
    log::line(">>> Press Enter to continue.");
    log::flush();
    let got = read_line();
    log::text_only(&format!("(input: {:?})", got.as_deref().unwrap_or("<end of input>")));
}

/// [`stall`] that reports whether a real line was typed (false at end of input), and the line.
pub fn stall_line(msg: &str) -> Option<String> {
    drain();
    log::line("");
    log::line(&format!(">>> {msg}"));
    log::flush();
    let got = read_line();
    log::text_only(&format!("(input: {:?})", got.as_deref().unwrap_or("<end of input>")));
    got
}

/// y/N question, default No (also at end of input).
pub fn confirm(msg: &str) -> bool {
    drain();
    log::line("");
    log::line(&format!(">>> {msg}"));
    print!(">>> Type y and press Enter to allow, or just press Enter for no [y/N]: ");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    log::flush();
    let ans = read_line().unwrap_or_default();
    let yes = matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    log::line(&format!(">>> Answer: {}", if yes { "yes" } else { "no" }));
    yes
}

/// Free text answer (empty at end of input).
pub fn ask(msg: &str) -> String {
    drain();
    log::line(&format!(">>> {msg}"));
    print!(">>> ");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let ans = read_line().unwrap_or_default();
    log::line(&format!(">>> Answer: {ans:?}"));
    ans.trim().to_string()
}

/// A timed live window with prompts at given offsets; Enter ends it early.
pub struct Window {
    start: Instant,
    len: Duration,
    prompts: Vec<(u64, String)>,
    next: usize,
    last_tick_s: u64,
    pub ended_early: bool,
}

impl Window {
    pub fn new(secs: u64, title: &str, prompts: Vec<(u64, String)>) -> Window {
        drain();
        log::line("");
        log::line(&format!("=== Live window: {title}. {secs} s. Press Enter to end it early. ==="));
        let mut prompts = prompts;
        prompts.sort_by_key(|p| p.0);
        Window { start: Instant::now(), len: Duration::from_secs(secs), prompts, next: 0, last_tick_s: 0, ended_early: false }
    }

    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// Prints due prompts; false once the window is over.
    pub fn tick(&mut self) -> bool {
        let el = self.start.elapsed();
        while self.next < self.prompts.len() && el.as_secs() >= self.prompts[self.next].0 {
            log::line(&format!(">>> [T+{:>2} s] Try now: {}", self.prompts[self.next].0, self.prompts[self.next].1));
            self.next += 1;
        }
        let s = el.as_secs();
        if s >= self.last_tick_s + 15 && s > 0 {
            self.last_tick_s = s;
            log::line(&format!("    ... {} s left", self.len.as_secs().saturating_sub(s)));
        }
        if enter_pressed() {
            self.ended_early = true;
            log::line("=== Window ended by Enter ===");
            return false;
        }
        if el >= self.len {
            log::line("=== Window over ===");
            return false;
        }
        true
    }

    /// True once per whole second (for periodic lines).
    pub fn second_passed(&mut self, last: &mut u64) -> bool {
        let s = self.start.elapsed().as_secs();
        if s != *last {
            *last = s;
            true
        } else {
            false
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

static CLEANUP: Mutex<Vec<(u64, String, Job)>> = Mutex::new(Vec::new());
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Registers a restore action; it runs on [`run_cleanup`], on Ctrl+C, or at exit.
pub fn on_cleanup(name: &str, job: impl FnOnce() + Send + 'static) -> u64 {
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    CLEANUP.lock().unwrap_or_else(|e| e.into_inner()).push((id, name.to_string(), Box::new(job)));
    id
}

/// Runs one registered action now (no-op if it already ran).
pub fn run_cleanup(id: u64) {
    let job = {
        let mut v = CLEANUP.lock().unwrap_or_else(|e| e.into_inner());
        v.iter().position(|(i, _, _)| *i == id).map(|p| v.remove(p))
    };
    if let Some((_, name, job)) = job {
        log::line(&format!("    restore: {name}"));
        job();
    }
}

/// Runs every pending action, newest first.
pub fn run_all_cleanup() {
    loop {
        let job = CLEANUP.lock().unwrap_or_else(|e| e.into_inner()).pop();
        match job {
            Some((_, name, job)) => {
                log::line(&format!("    restore: {name}"));
                job();
            }
            None => break,
        }
    }
}

/// Runs its cleanup when dropped (normal end, early return or panic unwind).
pub struct Guard(pub u64);

impl Drop for Guard {
    fn drop(&mut self) {
        run_cleanup(self.0);
    }
}

/// Ctrl+C: restore what was changed, flush the log, exit.
pub fn install_ctrl_c() {
    let _ = ctrlc::set_handler(|| {
        log::line("");
        log::line("Ctrl+C: restoring changes and exiting.");
        run_all_cleanup();
        log::line("Stopped by Ctrl+C. The log so far is in the output folder.");
        log::flush();
        std::process::exit(130);
    });
}
