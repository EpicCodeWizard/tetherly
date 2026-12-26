//! Where an ANCS start spends its time: one stamped line per stage in
//! `%LOCALAPPDATA%\Tetherly\logs\ancs-timing.log`, each with the milliseconds since the run
//! began and since the previous stage. A dozen lines per connection, never per notification, so
//! it is on by default; `TETHERLY_ANCS_DIAG=0` turns it off. Lines carry Unix epoch seconds with
//! milliseconds so they line up with `pairing.log`.

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Clock {
    start: Instant,
    last: Instant,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(std::env::var("TETHERLY_ANCS_DIAG").ok().as_deref().map(str::trim), Some("0" | "false" | "off"))
    })
}

/// Starts the clock for a run (row start, or a reconnect).
pub fn begin(what: &str) {
    let now = Instant::now();
    *CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Clock { start: now, last: now });
    write(&format!("--- {what}, pid {}", std::process::id()));
}

/// One stage done.
pub fn mark(stage: &str) {
    let now = Instant::now();
    let (total, step) = {
        let mut g = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
        let c = g.get_or_insert(Clock { start: now, last: now });
        let r = (now - c.start, now - c.last);
        c.last = now;
        r
    };
    let line = line(total.as_millis(), step.as_millis(), stage);
    tracing::debug!(target: "ancs_timing", "{line}");
    write(&line);
}

fn line(total_ms: u128, step_ms: u128, stage: &str) -> String {
    format!("+{total_ms}ms (+{step_ms}ms) {stage}")
}

fn write(line: &str) {
    if !enabled() {
        return;
    }
    static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let mut f = FILE.lock().unwrap_or_else(|e| e.into_inner());
    if f.is_none() {
        let Some(base) = std::env::var_os("LOCALAPPDATA") else { return };
        let dir = std::path::PathBuf::from(base).join("Tetherly").join("logs");
        let _ = std::fs::create_dir_all(&dir);
        *f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("ancs-timing.log")).ok();
    }
    if let Some(file) = f.as_mut() {
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let _ = writeln!(file, "{}.{:03} {line}", d.as_secs(), d.subsec_millis());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_shows_total_and_step() {
        assert_eq!(line(1520, 20, "subscribed"), "+1520ms (+20ms) subscribed");
    }
}
