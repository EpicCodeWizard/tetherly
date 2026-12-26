//! Log files: a daily file rolled by size and pruned by age ([`RollingFileLog`]), a file that
//! takes a line only when it changed ([`ChangeLog`]), and a process-wide timestamped log with a
//! host sink ([`StampedLog`]).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// Where logged lines go instead of stderr (the in-process host's `Ctx::err`, for example).
pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

/// `<dir>\<prefix>-YYYYMMDD.log`, one per local day. A file over `max_bytes` is renamed to
/// `<prefix>-YYYYMMDD-HHMMSS.log`; `<prefix>-*.log` files older than `keep_days` are deleted
/// when the day's file opens.
pub struct RollingFileLog {
    dir: PathBuf,
    prefix: String,
    max_bytes: u64,
    keep_days: u64,
    current: Mutex<Option<(PathBuf, chrono::NaiveDate)>>,
}

impl RollingFileLog {
    pub fn new(dir: PathBuf, prefix: &str, max_bytes: u64, keep_days: u64) -> Self {
        Self {
            dir,
            prefix: prefix.to_string(),
            max_bytes,
            keep_days,
            current: Mutex::new(None),
        }
    }

    pub fn directory(&self) -> &PathBuf {
        &self.dir
    }

    pub fn append(&self, line: &str) {
        let _ = (|| -> std::io::Result<()> {
            let today = chrono::Local::now().date_naive();
            let mut cur = self.current.lock().unwrap();
            if cur.as_ref().is_none_or(|c| c.1 != today) {
                std::fs::create_dir_all(&self.dir)?;
                *cur = Some((
                    self.dir.join(format!("{}-{}.log", self.prefix, today.format("%Y%m%d"))),
                    today,
                ));
                self.prune();
            }
            let path = cur.as_ref().unwrap().0.clone();
            if std::fs::metadata(&path).map(|m| m.len() > self.max_bytes).unwrap_or(false) {
                let rolled = self.dir.join(format!(
                    "{}-{}-{}.log",
                    self.prefix,
                    today.format("%Y%m%d"),
                    chrono::Local::now().format("%H%M%S")
                ));
                let _ = std::fs::rename(&path, rolled);
            }
            let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
            f.write_all(line.as_bytes())?;
            f.write_all(b"\n")
        })();
    }

    fn prune(&self) {
        let cutoff = Duration::from_secs(self.keep_days * 86400);
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return };
        let start = format!("{}-", self.prefix);
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if !(n.starts_with(&start) && n.ends_with(".log")) {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|a| a > cutoff);
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Appends `YYYY-MM-DD HH:MM:SS <msg>\r\n` to its file, only when the message differs from the
/// last one. Every logged line also goes to stderr or to the sink. `ChangeLog::default()` only
/// prints on stderr.
#[derive(Clone, Default)]
pub struct ChangeLog {
    sink: Option<Sink>,
    last: Arc<Mutex<Option<String>>>,
    file: Option<Arc<PathBuf>>,
    quiet: bool,
}

impl ChangeLog {
    /// Also writes `%LOCALAPPDATA%\<rel>` (no file without LOCALAPPDATA).
    pub fn in_local_app_data(rel: &str) -> ChangeLog {
        let file = std::env::var_os("LOCALAPPDATA").map(|d| Arc::new(PathBuf::from(d).join(rel)));
        ChangeLog {
            file,
            ..Default::default()
        }
    }

    /// Lines go to `sink` instead of stderr.
    pub fn with_sink(mut self, sink: Sink) -> ChangeLog {
        self.sink = Some(sink);
        self
    }

    /// Only the log file, nothing on stderr.
    pub fn quiet(mut self) -> ChangeLog {
        self.quiet = true;
        self
    }

    pub fn log(&self, msg: impl Into<String>) {
        let msg = msg.into();
        {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(msg.as_str()) {
                return;
            }
            *last = Some(msg.clone());
        }
        if let Some(sink) = &self.sink {
            sink(&msg);
        } else if !self.quiet {
            eprintln!("{msg}");
        }
        let Some(path) = &self.file else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path.as_ref()) {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = write!(f, "{now} {msg}\r\n");
        }
    }
}

/// A process-wide log: `HH:MM:SS.mmm <line>` to stderr (or the sink set last) and, once a path
/// is set, appended to that file.
pub struct StampedLog {
    path: Mutex<Option<String>>,
    sink: Mutex<Option<(u64, Sink)>>,
    sink_gen: AtomicU64,
}

/// TetherFS's log (`tetherfs.log`); the volume DLL logs through it too.
pub static TETHERFS: StampedLog = StampedLog::new();

impl Default for StampedLog {
    fn default() -> Self {
        Self::new()
    }
}

impl StampedLog {
    pub const fn new() -> StampedLog {
        StampedLog {
            path: Mutex::new(None),
            sink: Mutex::new(None),
            sink_gen: AtomicU64::new(1),
        }
    }

    /// Routes lines to `sink` until `clear_sink` with the returned token. The most recent caller
    /// wins (the sink is process-wide, like the log file).
    pub fn set_sink(&self, sink: Sink) -> u64 {
        let id = self.sink_gen.fetch_add(1, Ordering::SeqCst);
        *self.sink.lock().unwrap() = Some((id, sink));
        id
    }

    /// Back to stderr, unless someone else set a sink since.
    pub fn clear_sink(&self, token: u64) {
        let mut g = self.sink.lock().unwrap();
        if g.as_ref().is_some_and(|(id, _)| *id == token) {
            *g = None;
        }
    }

    pub fn set_log_file(&self, path: &str) {
        *self.path.lock().unwrap() = Some(path.to_string());
    }

    pub fn log_line(&self, line: &str) {
        let s = format!("{} {}", stamp(), line);
        let sink = self.sink.lock().unwrap().as_ref().map(|(_, f)| f.clone());
        match sink {
            Some(f) => f(&s),
            None => {
                let _ = writeln!(std::io::stderr(), "{s}");
            }
        }
        let guard = self.path.lock().unwrap();
        if let Some(p) = guard.as_deref() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{s}");
            }
        }
    }
}

fn stamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}:{:02}:{:02}.{:03}", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

/// `logging::logf!(log; "fmt", args..)`: one line to a [`StampedLog`].
#[macro_export]
macro_rules! logf {
    ($log:expr; $($arg:tt)*) => { $log.log_line(&format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_names_and_change_log() {
        let dir = std::env::temp_dir().join(format!("logging-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let r = RollingFileLog::new(dir.clone(), "unit", 2 * 1024 * 1024, 14);
        r.append("one");
        r.append("two");
        let today = chrono::Local::now().format("%Y%m%d").to_string();
        let body = std::fs::read_to_string(dir.join(format!("unit-{today}.log"))).unwrap();
        assert_eq!(body, "one\ntwo\n");

        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let c = ChangeLog::default().with_sink(Arc::new(move |l: &str| g2.lock().unwrap().push(l.to_string())));
        c.log("a");
        c.log("a");
        c.log("b");
        assert_eq!(*got.lock().unwrap(), vec!["a", "b"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamped_log_sink_tokens() {
        let log = StampedLog::new();
        let got = Arc::new(Mutex::new(Vec::new()));
        let g2 = got.clone();
        let t = log.set_sink(Arc::new(move |l: &str| g2.lock().unwrap().push(l.to_string())));
        crate::logf!(log; "x {}", 1);
        let t2 = log.set_sink(Arc::new(|_: &str| {}));
        log.clear_sink(t);
        crate::logf!(log; "y");
        log.clear_sink(t2);
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].ends_with(" x 1") && got[0].len() == 12 + 4, "{}", got[0]);
    }
}
