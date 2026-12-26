//! Remote control diagnostics: HID subscriptions, every keyboard report sent and what the phone
//! made of it, and why the pointer lock started or ended, one line each in
//! `%LOCALAPPDATA%\Tetherly\logs\hid-diag.log`.
//!
//! Off unless `TETHERLY_HID_DIAG=1` is set or the flag file `%LOCALAPPDATA%\Tetherly\logs\hid-diag.on`
//! exists (looked for at most every few seconds, so it takes effect in a running app). Turn it on
//! or off with `tetherly.exe --tool remote-control hid-diag on|off` ([`set_flag`]), or create or
//! delete the empty file by hand. Nothing here creates any file in that folder but the flag (only
//! when asked) and, while on, `hid-diag.log`. Never call it from a hook body: it writes a file.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

fn logs_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Tetherly").join("logs"))
}

/// UTC time with milliseconds.
fn stamp() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let s = logging::timestamp::format_epoch_secs(d.as_secs() as i64);
    format!("{}.{:03}Z", s.trim_end_matches('Z'), d.subsec_millis())
}

fn env_on(v: Option<&str>) -> bool {
    matches!(v.map(str::trim), Some(v) if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

/// The flag file's name in the logs folder.
pub const FLAG_FILE: &str = "hid-diag.on";
const LOG_FILE: &str = "hid-diag.log";
const RECHECK_MS: u64 = 3000;

static REOPEN: AtomicBool = AtomicBool::new(false);

/// The flag file's path.
pub fn flag_path() -> Option<PathBuf> {
    logs_dir().map(|d| d.join(FLAG_FILE))
}

pub fn enabled() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    if *ENV.get_or_init(|| env_on(std::env::var("TETHERLY_HID_DIAG").ok().as_deref())) {
        return true;
    }
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    static NEXT_MS: AtomicU64 = AtomicU64::new(0);
    static ON: AtomicBool = AtomicBool::new(false);
    let now = EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64;
    let next = NEXT_MS.load(Ordering::Relaxed);
    if now >= next && NEXT_MS.compare_exchange(next, now + RECHECK_MS, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let on = flag_path().is_some_and(|p| p.exists());
        // turned on again: the log may have been deleted meanwhile
        if on && !ON.swap(on, Ordering::Relaxed) {
            REOPEN.store(true, Ordering::Relaxed);
        } else {
            ON.store(on, Ordering::Relaxed);
        }
    }
    ON.load(Ordering::Relaxed)
}

/// Creates (on) or deletes (off) the flag file; a running app follows within a few seconds.
/// Returns the flag's path.
pub fn set_flag(on: bool) -> std::io::Result<PathBuf> {
    let Some(p) = flag_path() else {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "LOCALAPPDATA is not set"));
    };
    if on {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&p, b"")?;
    } else if let Err(e) = std::fs::remove_file(&p) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    Ok(p)
}

/// Appends one stamped line when diagnostics are on.
pub fn log(line: impl AsRef<str>) {
    if !enabled() {
        return;
    }
    static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let mut f = FILE.lock().unwrap_or_else(|e| e.into_inner());
    if REOPEN.swap(false, Ordering::Relaxed) {
        *f = None;
    }
    if f.is_none() {
        let Some(dir) = logs_dir() else { return };
        let _ = std::fs::create_dir_all(&dir);
        *f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(LOG_FILE)).ok();
        if let Some(file) = f.as_mut() {
            let _ = writeln!(file, "{} --- hid diagnostics, pid {}", stamp(), std::process::id());
        }
    }
    if let Some(file) = f.as_mut() {
        let _ = writeln!(file, "{} {}", stamp(), line.as_ref());
    }
}

/// `log(format!(..))` without formatting when off.
#[macro_export]
macro_rules! hid_diag {
    ($($t:tt)*) => {
        if $crate::hid::diag::enabled() {
            $crate::hid::diag::log(format!($($t)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values() {
        assert!(env_on(Some("1")) && env_on(Some("yes")) && env_on(Some(" true ")));
        assert!(!env_on(None) && !env_on(Some("")) && !env_on(Some("0")) && !env_on(Some("FALSE")));
    }
}
