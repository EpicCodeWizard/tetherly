//! The shape every feature's `setup` module shares: step metadata, typed step results, the
//! read-only check report, options, the progress log and the `--tool <feature> setup|uninstall`
//! runner. Windows helpers the steps use (services, processes, signatures, firewall, registry)
//! are in [`sys`] and [`firewall`].
//!
//! A step is one public function `fn(&Opts, &Log) -> Outcome`: small, idempotent (a second call
//! answers [`Outcome::AlreadyDone`]), never prints, and reports progress through the [`Log`].
//! Each has a matching read-only check. A feature's `install`/`uninstall` call its steps in the
//! order the old scripts used.

#[cfg(windows)]
pub mod firewall;
#[cfg(windows)]
pub mod pnp;
#[cfg(windows)]
pub mod sys;

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Static facts about one step, for listing and for the guided setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub id: &'static str,
    pub title: &'static str,
    /// Needs an elevated process.
    pub admin: bool,
}

/// What one step did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done(String),
    AlreadyDone(String),
    Skipped(String),
    /// A short user-facing message.
    Failed(String),
}

impl Outcome {
    pub fn failed(&self) -> bool {
        matches!(self, Outcome::Failed(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Outcome::Done(m) | Outcome::AlreadyDone(m) | Outcome::Skipped(m) | Outcome::Failed(m) => m,
        }
    }

    pub fn word(&self) -> &'static str {
        match self {
            Outcome::Done(_) => "done",
            Outcome::AlreadyDone(_) => "already done",
            Outcome::Skipped(_) => "skipped",
            Outcome::Failed(_) => "failed",
        }
    }

    /// `Failed(e)` for an `Err(e)`, `Done(msg)` otherwise.
    pub fn from_result(r: Result<String, String>) -> Outcome {
        match r {
            Ok(m) => Outcome::Done(m),
            Err(e) => Outcome::Failed(e),
        }
    }
}

/// One line of a read-only check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: &'static str,
    pub title: String,
    pub ok: bool,
    /// False: optional, never makes the report fail.
    pub required: bool,
    pub detail: String,
}

/// What `check()` returns: every requirement, installed or missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupReport {
    pub items: Vec<Item>,
}

impl SetupReport {
    pub fn push(&mut self, id: &'static str, title: impl Into<String>, ok: bool, required: bool, detail: impl Into<String>) {
        self.items.push(Item {
            id,
            title: title.into(),
            ok,
            required,
            detail: detail.into(),
        });
    }

    /// Every required item is in place.
    pub fn ok(&self) -> bool {
        self.items.iter().all(|i| i.ok || !i.required)
    }

    pub fn get(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn is_ok(&self, id: &str) -> bool {
        self.get(id).is_some_and(|i| i.ok)
    }

    pub fn missing(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| !i.ok && i.required)
    }

    /// One line per item: `ok`, `missing` or `missing (optional)`, the title and the detail.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for i in &self.items {
            let state = if i.ok {
                "ok"
            } else if i.required {
                "missing"
            } else {
                "missing (optional)"
            };
            s.push_str(&format!("{state:<18} {}: {}\n", i.title, i.detail));
        }
        s
    }
}

/// Choices for install and uninstall. Defaults are what the old scripts did with `-Yes`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Opts {
    /// Uninstall: also remove shared components this feature installed (WinFsp, usbip-win2).
    pub remove_shared: bool,
    /// Uninstall: also delete settings, pairing and received data (clipboard).
    pub remove_data: bool,
    /// Install: add the optional firewall rule for wireless mode (clipboard). Default off.
    pub firewall: bool,
    /// Install: keep Windows' capture effects on the USB microphone.
    pub keep_windows_effects: bool,
    /// Driver switch: the phone's USB product id (hex) when no phone is plugged in.
    pub product_id: Option<String>,
    /// Where the tool writes its log.
    pub log: Option<PathBuf>,
}

impl Opts {
    /// `--remove-shared --remove-data --firewall --keep-windows-effects --product-id X --log P`.
    pub fn from_args(args: &[String]) -> Result<Opts, String> {
        let mut o = Opts::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--remove-shared" => o.remove_shared = true,
                "--remove-data" => o.remove_data = true,
                "--firewall" => o.firewall = true,
                "--keep-windows-effects" => o.keep_windows_effects = true,
                "--product-id" => {
                    let v = it.next().ok_or("--product-id needs a value")?;
                    if v.len() != 4 || !v.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Err(format!("--product-id {v}: four hex digits expected"));
                    }
                    o.product_id = Some(v.to_ascii_uppercase());
                }
                "--log" => o.log = Some(PathBuf::from(it.next().ok_or("--log needs a path")?)),
                other => return Err(format!("unknown option {other}")),
            }
        }
        Ok(o)
    }

    /// The arguments [`Opts::from_args`] reads back.
    pub fn to_args(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (on, flag) in [
            (self.remove_shared, "--remove-shared"),
            (self.remove_data, "--remove-data"),
            (self.firewall, "--firewall"),
            (self.keep_windows_effects, "--keep-windows-effects"),
        ] {
            if on {
                v.push(flag.to_string());
            }
        }
        if let Some(p) = &self.product_id {
            v.extend(["--product-id".to_string(), p.clone()]);
        }
        if let Some(l) = &self.log {
            v.extend(["--log".to_string(), l.display().to_string()]);
        }
        v
    }
}

type Sink = Box<dyn Fn(&str) + Send + Sync>;

/// One step and the call that runs it, for [`run_steps`].
pub type StepCall<'a> = (&'a Step, Box<dyn FnOnce() -> Outcome + 'a>);

/// Progress lines of a setup run: kept in memory, appended to a file, and passed to a callback.
#[derive(Default)]
pub struct Log {
    file: Mutex<Option<File>>,
    lines: Mutex<Vec<String>>,
    sink: Option<Sink>,
}

impl Log {
    pub fn new() -> Log {
        Log::default()
    }

    /// Also writes every line to `path` (created, truncated).
    pub fn to_file(path: &Path) -> std::io::Result<Log> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        Ok(Log {
            file: Mutex::new(Some(File::create(path)?)),
            ..Log::default()
        })
    }

    /// Calls `f` with every line, on the calling thread.
    pub fn with_sink(mut self, f: impl Fn(&str) + Send + Sync + 'static) -> Log {
        self.sink = Some(Box::new(f));
        self
    }

    pub fn line(&self, s: impl AsRef<str>) {
        let s = s.as_ref();
        if let Some(f) = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = writeln!(f, "{s}");
            let _ = f.flush();
        }
        if let Some(sink) = &self.sink {
            sink(s);
        }
        self.lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(s.to_string());
    }

    pub fn warn(&self, s: impl AsRef<str>) {
        self.line(format!("warning: {}", s.as_ref()));
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Runs one step, logging its title and outcome.
    pub fn step(&self, s: &Step, f: impl FnOnce() -> Outcome) -> Outcome {
        self.line(format!("== {}", s.title));
        let o = f();
        self.line(format!("{}: {}", o.word(), o.message()));
        o
    }
}

/// Runs `steps` in order; with `stop_on_failure` the first failure ends the run.
/// Err holds every failure message.
pub fn run_steps(
    log: &Log,
    stop_on_failure: bool,
    steps: Vec<StepCall<'_>>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for (s, f) in steps {
        let o = log.step(s, f);
        if let Outcome::Failed(m) = o {
            failures.push(format!("{}: {m}", s.title));
            if stop_on_failure {
                break;
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// Default log file of `tetherly.exe --tool <feature> <verb>`:
/// `%LOCALAPPDATA%\Tetherly\setup\<feature>-<verb>.log`.
pub fn default_log_path(feature: &str, verb: &str) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly")
        .join("setup")
        .join(format!("{feature}-{verb}.log"))
}

/// The body of a `--tool <feature> <verb> [opts]` entry: parses [`Opts`], opens the log file
/// (`--log`, else [`default_log_path`] when there is no sink), runs `f`, writes the result as the last line and returns
/// the exit code (0 ok, 1 failed, 2 bad options). No console output.
pub fn run_tool(
    feature: &str,
    verb: &str,
    args: &[String],
    sink: Option<Sink>,
    f: impl FnOnce(&Opts, &Log) -> Result<(), String>,
) -> i32 {
    let opts = match Opts::from_args(args) {
        Ok(o) => o,
        Err(e) => {
            if let Some(s) = &sink {
                s(&e);
            }
            return 2;
        }
    };
    // with a sink the host already writes the lines (its `--tool-log`); a file only when asked
    // for (`--log`) or when nobody else keeps them
    let path = opts
        .log
        .clone()
        .or_else(|| sink.is_none().then(|| default_log_path(feature, verb)));
    let mut log = path.map(|p| Log::to_file(&p).unwrap_or_default()).unwrap_or_default();
    if let Some(s) = sink {
        log.sink = Some(s);
    }
    log.line(format!("tetherly {feature} {verb}"));
    match f(&opts, &log) {
        Ok(()) => {
            log.line("RESULT ok");
            0
        }
        Err(e) => {
            log.line(format!("RESULT failed: {e}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opts_round_trip() {
        let o = Opts {
            remove_shared: true,
            firewall: true,
            product_id: Some("12A8".into()),
            log: Some(PathBuf::from(r"C:\t\x.log")),
            ..Opts::default()
        };
        assert_eq!(Opts::from_args(&o.to_args()).unwrap(), o);
        assert!(Opts::from_args(&["--product-id".into(), "12".into()]).is_err());
        assert!(Opts::from_args(&["--nope".into()]).is_err());
    }

    #[test]
    fn report_required_only() {
        let mut r = SetupReport::default();
        r.push("a", "A", true, true, "x");
        r.push("b", "B", false, false, "y");
        assert!(r.ok());
        r.push("c", "C", false, true, "z");
        assert!(!r.ok());
        assert_eq!(r.missing().count(), 1);
        assert!(r.text().contains("missing (optional) B: y"));
    }

    #[test]
    fn steps_stop_or_continue() {
        const A: Step = Step { id: "a", title: "A", admin: false };
        const B: Step = Step { id: "b", title: "B", admin: false };
        let log = Log::new();
        let ran = std::cell::Cell::new(0);
        let r = run_steps(
            &log,
            true,
            vec![
                (&A, Box::new(|| Outcome::Failed("no".into()))),
                (&B, Box::new(|| {
                    ran.set(1);
                    Outcome::Done(String::new())
                })),
            ],
        );
        assert_eq!(r.unwrap_err(), "A: no");
        assert_eq!(ran.get(), 0);
        let r = run_steps(
            &log,
            false,
            vec![
                (&A, Box::new(|| Outcome::Failed("no".into()))),
                (&B, Box::new(|| {
                    ran.set(2);
                    Outcome::AlreadyDone(String::new())
                })),
            ],
        );
        assert!(r.is_err());
        assert_eq!(ran.get(), 2);
        assert!(log.lines().iter().any(|l| l == "already done: "));
    }

    #[test]
    fn tool_writes_log() {
        let dir = std::env::temp_dir().join(format!("tetherly-setup-tool-{}", std::process::id()));
        let p = dir.join("t.log");
        let code = run_tool("x", "setup", &["--log".into(), p.display().to_string()], None, |_, log| {
            log.line("hello");
            Err("bad".into())
        });
        assert_eq!(code, 1);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("hello") && text.contains("RESULT failed: bad"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
