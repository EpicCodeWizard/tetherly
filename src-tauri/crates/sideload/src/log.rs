//! `%LOCALAPPDATA%\Tetherly\logs\sideload.log`, in the style of `airplay.log`: one line per event
//! with a local time stamp in milliseconds, appended; at 5 MB the file moves to `sideload.log.1`
//! and a new one starts. Every line is redacted first ([`crate::redact`]).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const MAX_BYTES: u64 = 5 << 20;

/// The log file and its open handle. [`Logger::system`] is the real place; tests use [`Logger::at`].
pub struct Logger {
    path: PathBuf,
    max_bytes: u64,
    file: Mutex<Option<(File, u64)>>,
}

/// `%LOCALAPPDATA%\Tetherly\logs\sideload.log`.
pub fn default_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("logs").join("sideload.log")
}

/// Local time as `YYYY-MM-DD HH:MM:SS.mmm`.
pub fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

impl Logger {
    pub fn system() -> Logger {
        Logger::at(default_path(), MAX_BYTES)
    }

    pub fn at(path: PathBuf, max_bytes: u64) -> Logger {
        Logger { path, max_bytes, file: Mutex::new(None) }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    fn open(&self) -> Option<(File, u64)> {
        std::fs::create_dir_all(self.path.parent()?).ok()?;
        let f = OpenOptions::new().create(true).append(true).open(&self.path).ok()?;
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        Some((f, len))
    }

    /// Appends one already redacted line; never fails the caller.
    pub fn write_line(&self, line: &str) {
        let mut g = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = self.open();
        }
        if g.as_ref().is_some_and(|(_, n)| *n >= self.max_bytes) {
            *g = None;
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
            *g = self.open();
        }
        if let Some((f, n)) = g.as_mut() {
            let l = format!("{} {}\r\n", stamp(), line);
            if f.write_all(l.as_bytes()).is_ok() {
                *n += l.len() as u64;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sideload-log-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn appends_lines_with_a_stamp() {
        let d = temp("append");
        let l = Logger::at(d.join("sideload.log"), MAX_BYTES);
        l.write_line("[install] cert: started");
        l.write_line("[install] cert: ok");
        let t = std::fs::read_to_string(d.join("sideload.log")).unwrap();
        assert_eq!(t.lines().count(), 2);
        assert!(t.lines().next().unwrap().ends_with("[install] cert: started"));
        assert!(t.as_bytes()[4] == b'-' && t.as_bytes()[19] == b'.', "stamp shape: {t}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotates_to_dot_one_at_the_limit() {
        let d = temp("rotate");
        let l = Logger::at(d.join("sideload.log"), 200);
        for i in 0..20 {
            l.write_line(&format!("line number {i} with some padding to fill the file"));
        }
        assert!(d.join("sideload.log.1").exists());
        assert!(std::fs::metadata(d.join("sideload.log")).unwrap().len() < 400);
        let _ = std::fs::remove_dir_all(&d);
    }
}
