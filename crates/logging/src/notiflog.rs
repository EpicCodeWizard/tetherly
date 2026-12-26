//! `%LOCALAPPDATA%\Tetherly\logs\notifications.log`: one line per notification event (ANCS
//! source, attribute fetch, toast posted, hidden, dismissed, the on-screen FIFO), with a local
//! timestamp in ms. Off until [`enable`], so unit tests never write it.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

static ENABLED: AtomicBool = AtomicBool::new(false);
static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The app turns it on when the notifications feature starts.
pub fn enable() {
    let Some(dir) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = PathBuf::from(dir).join("Tetherly").join("logs");
    let _ = std::fs::create_dir_all(&dir);
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.join("notifications.log"));
    ENABLED.store(true, Ordering::SeqCst);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// `what` is a short event name; `detail` is free text (`key=value` pairs).
pub fn log(what: &str, detail: &str) {
    if !enabled() {
        return;
    }
    let line = format!(
        "{} {what} {detail}\r\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
    );
    let file = FILE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = file.as_ref() else { return };
    // 4 MB, then start over: it is a debugging trail, not history
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 4 << 20) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}
