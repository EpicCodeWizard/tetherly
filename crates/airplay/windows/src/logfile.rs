//! `%LOCALAPPDATA%\Tetherly\logs\airplay.log`: every receiver line with a local time stamp in
//! milliseconds, appended; at 5 MB the file moves to `airplay.log.1` and a new one starts.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const MAX_BYTES: u64 = 5 << 20;

static FILE: Mutex<Option<(File, u64)>> = Mutex::new(None);

pub fn path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("logs").join("airplay.log")
}

fn stamp() -> String {
    // SAFETY: fills a plain struct.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

fn open() -> Option<(File, u64)> {
    let p = path();
    std::fs::create_dir_all(p.parent()?).ok()?;
    let f = OpenOptions::new().create(true).append(true).open(&p).ok()?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    Some((f, len))
}

/// Appends one line; never fails the caller.
pub fn line(text: &str) {
    let mut g = FILE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = open();
    }
    if g.as_ref().is_some_and(|(_, n)| *n >= MAX_BYTES) {
        *g = None;
        let p = path();
        let _ = std::fs::rename(&p, p.with_extension("log.1"));
        *g = open();
    }
    if let Some((f, n)) = g.as_mut() {
        let l = format!("{} {}\r\n", stamp(), text);
        if f.write_all(l.as_bytes()).is_ok() {
            *n += l.len() as u64;
        }
    }
}
