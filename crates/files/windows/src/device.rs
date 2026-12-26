//! The drive's label and sizes while it is mounted: the app's DeviceInfo on the
//! drive's lanes, then free space every 30 s.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::backend::FsBackend;
use crate::logf;
use crate::volume::DeviceSink;

pub const EVERY: Duration = Duration::from_secs(30);

pub enum Msg {
    Stop,
}

/// Runs until `Msg::Stop`.
pub fn run(app: &dyn FsBackend, sink: DeviceSink<'_>, rx: &Receiver<Msg>, shell_letter: Option<char>) {
    let mut backoff = Duration::from_millis(250);
    let mut first = true;
    let started = Instant::now();
    loop {
        let a = app.app_device_info();
        if let Some(d) = &a {
            if first {
                logf!("device: answered {} ms after the mount", started.elapsed().as_millis());
                first = false;
            }
            if sink.set(&d.name, d.total_capacity, d.free_capacity)
                && let Some(l) = shell_letter
            {
                tell_explorer(l);
            }
        }
        let wait = if a.is_some() {
            backoff = Duration::from_millis(250);
            EVERY
        } else {
            let w = backoff;
            backoff = (backoff * 2).min(Duration::from_secs(5));
            w
        };
        match rx.recv_timeout(wait) {
            Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Explorer caches a drive's label and size; this makes it ask again. The item is
/// built without touching the drive, which this process serves.
fn tell_explorer(letter: char) {
    use windows::Win32::UI::Shell::{ILFree, SHCNE_UPDATEITEM, SHCNF_FLUSHNOWAIT, SHCNF_IDLIST, SHChangeNotify, SHSimpleIDListFromPath};
    use windows::core::HSTRING;
    let root = HSTRING::from(format!("{letter}:\\"));
    unsafe {
        let pidl = SHSimpleIDListFromPath(&root);
        if pidl.is_null() {
            return;
        }
        SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_IDLIST | SHCNF_FLUSHNOWAIT, Some(pidl as *const _), None);
        ILFree(Some(pidl));
    }
}
