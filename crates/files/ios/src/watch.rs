//! Phone-side change push: a ReqWatch long poll on its own connection. An app
//! without ReqWatch closes the connection and the volume keeps its 10 s refresh.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::backend::usbmux_fs::UsbmuxFsBackend;
use crate::error::FsError;
use crate::logf;
use crate::proto::{WATCH_CAP_PUSH, WATCH_FLAG_OVERFLOW};

/// The volume's "everything may have changed" kind (`files_windows::volume::CHANGE_ALL`).
pub const CHANGE_ALL: u32 = 3;

/// What the watch drives: the mounted volume's notifier in files-windows.
pub trait WatchTarget {
    /// Folders the volume wants watched.
    fn watch_set(&self) -> Vec<String>;
    /// `kind` is a wire change kind or CHANGE_ALL.
    fn phone_changed(&self, path: &str, kind: u32);
}

/// Also bounds how late a new folder joins the watch set and how long a stop waits.
pub const WAIT_MS: u32 = 500;
const REPROBE: Duration = Duration::from_secs(60);
/// The background retry while no path is up.
const REDIAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Probe,
    Live,
    Old { since: Instant, epoch: u64 },
}

fn nap(stop: &AtomicBool, d: Duration) {
    let t = Instant::now();
    while t.elapsed() < d && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `conn` is not shared with file I/O. Keep this thread at normal priority: at the
/// lowest, a busy machine delayed pushed changes by seconds.
pub fn run(conn: &UsbmuxFsBackend, volume: impl WatchTarget, stop: &AtomicBool) {
    let mut state = State::Probe;
    let mut missed = false;
    let mut said_old = false;
    while !stop.load(Ordering::SeqCst) {
        if let State::Old { since, epoch } = state {
            if since.elapsed() < REPROBE && crate::transport::link_epoch() == epoch {
                nap(stop, Duration::from_millis(250));
                continue;
            }
            state = State::Probe;
        }
        let paths = volume.watch_set();
        let epoch = crate::transport::link_epoch();
        let r = conn.watch(WATCH_CAP_PUSH, WAIT_MS, &paths);
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match r {
            Ok(r) if r.status == 0 && r.caps & WATCH_CAP_PUSH != 0 => {
                if state != State::Live {
                    logf!("phone watch: on ({} paths)", paths.len());
                    state = State::Live;
                    said_old = false;
                    if missed {
                        // changes while the watch was down were not seen
                        volume.phone_changed("/", CHANGE_ALL);
                        missed = false;
                    }
                }
                if r.flags & WATCH_FLAG_OVERFLOW != 0 {
                    volume.phone_changed("/", CHANGE_ALL);
                }
                for c in &r.changes {
                    volume.phone_changed(&c.path, c.kind as u32);
                }
            }
            Ok(_) => {
                if !said_old {
                    logf!("phone watch: the phone app does not push changes; folders refresh every 10 s");
                    said_old = true;
                }
                missed |= state == State::Live;
                state = State::Old { since: Instant::now(), epoch: crate::transport::link_epoch() };
            }
            Err(FsError::NotConnected) => {
                missed |= state == State::Live;
                if state == State::Live {
                    state = State::Probe;
                }
                // no path: dial again when the link changes (a stop aborts `conn`, which wakes this too)
                crate::transport::wait_link_change(epoch, REDIAL);
            }
            Err(_) if state == State::Live => {
                logf!("phone watch: connection lost; reconnecting");
                missed = true;
                state = State::Probe;
                nap(stop, Duration::from_millis(200));
            }
            Err(_) => {
                // an app without ReqWatch drops the connection on an unknown message
                if !said_old {
                    logf!("phone watch: the phone app does not push changes; folders refresh every 10 s");
                    said_old = true;
                }
                conn.disconnect();
                state = State::Old { since: Instant::now(), epoch: crate::transport::link_epoch() };
            }
        }
    }
}
