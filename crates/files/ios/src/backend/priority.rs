//! Who gets the phone's link first. A request never starts while a more important
//! class is running or waiting (user reads share with user writes); a 300 ms quiet
//! period after a class finishes holds back only the crawl.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{DeviceInfo, Entry, FsBackend, TreeChunkFn};
use crate::error::FsError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    UserWrite = 0,
    UserRead = 1,
    DeviceChange = 2,
    Background = 3,
}

const LEVELS: usize = 4;
const QUIET: Duration = Duration::from_millis(300);

#[derive(Default)]
struct GateState {
    active: [i32; LEVELS],
    waiting: [i32; LEVELS],
    last_end: [Option<Instant>; LEVELS],
    /// Stopping: nobody waits any more.
    open: bool,
}

impl GateState {
    fn clear_above(&self, p: usize, now: Instant) -> bool {
        if self.open {
            return true;
        }
        for l in 0..p {
            if p == Priority::UserRead as usize && l == Priority::UserWrite as usize {
                continue;
            }
            if self.active[l] != 0 || self.waiting[l] != 0 {
                return false;
            }
            if p >= Priority::Background as usize && self.last_end[l].is_some_and(|t| now - t < QUIET) {
                return false;
            }
        }
        true
    }
}

#[derive(Default)]
pub struct PriorityGate {
    m: Mutex<GateState>,
    cv: Condvar,
}

pub struct Ticket<'a> {
    gate: &'a PriorityGate,
    p: usize,
}

impl PriorityGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn ticket(&self, p: Priority) -> Ticket<'_> {
        let p = p as usize;
        let mut g = self.m.lock().unwrap();
        g.waiting[p] += 1;
        while !g.clear_above(p, Instant::now()) {
            g = self.cv.wait_timeout(g, QUIET).unwrap().0; // re-check when the quiet period ends
        }
        g.waiting[p] -= 1;
        g.active[p] += 1;
        Ticket { gate: self, p }
    }

    /// At stop: every waiting and later ticket goes through, so nothing queued behind
    /// the crawl holds the unmount.
    pub fn open_all(&self) {
        self.m.lock().unwrap().open = true;
        self.cv.notify_all();
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        {
            let mut g = self.gate.m.lock().unwrap();
            g.active[self.p] -= 1;
            g.last_end[self.p] = Some(Instant::now());
        }
        self.gate.cv.notify_all();
    }
}

/// Writes pass the gate as UserWrite, everything else at `reads`.
pub struct PriorityBackend {
    inner: Arc<dyn FsBackend>,
    gate: Arc<PriorityGate>,
    reads: Priority,
}

impl PriorityBackend {
    pub fn new(inner: Arc<dyn FsBackend>, gate: Arc<PriorityGate>, reads: Priority) -> Self {
        Self { inner, gate, reads }
    }
}

impl FsBackend for PriorityBackend {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        let _t = self.gate.ticket(self.reads);
        self.inner.enumerate(path)
    }
    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        let _t = self.gate.ticket(self.reads);
        self.inner.stat(path)
    }
    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        let _t = self.gate.ticket(self.reads);
        self.inner.read_range(path, offset, out)
    }
    fn read_range_streamed(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        let _t = self.gate.ticket(self.reads);
        self.inner.read_range_streamed(path, offset, out, progress)
    }
    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        let _t = self.gate.ticket(self.reads);
        self.inner.enumerate_tree(root, on_chunk)
    }
    fn device_info(&self) -> Option<DeviceInfo> {
        let _t = self.gate.ticket(self.reads);
        self.inner.device_info()
    }
    fn app_device_info(&self) -> Option<DeviceInfo> {
        let _t = self.gate.ticket(self.reads);
        self.inner.app_device_info()
    }
    fn abort(&self) {
        self.inner.abort()
    }
    fn writing(&self) -> bool {
        self.inner.writing()
    }
    fn create_node(&self, path: &str, directory: bool) -> Result<(), FsError> {
        let _t = self.gate.ticket(Priority::UserWrite);
        self.inner.create_node(path, directory)
    }
    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        let _t = self.gate.ticket(Priority::UserWrite);
        self.inner.write_range(path, offset, data)
    }
    fn truncate(&self, path: &str, size: u64) -> Result<(), FsError> {
        let _t = self.gate.ticket(Priority::UserWrite);
        self.inner.truncate(path, size)
    }
    fn remove_node(&self, path: &str) -> Result<(), FsError> {
        let _t = self.gate.ticket(Priority::UserWrite);
        self.inner.remove_node(path)
    }
    fn rename_node(&self, from: &str, to: &str) -> Result<(), FsError> {
        let _t = self.gate.ticket(Priority::UserWrite);
        self.inner.rename_node(from, to)
    }
    fn set_attr(&self, path: &str, modified: u64, flags: u8) -> Result<(), FsError> {
        let _t = self.gate.ticket(Priority::UserWrite);
        self.inner.set_attr(path, modified, flags)
    }
    fn set_request_timeout_ms(&self, ms: u32) {
        self.inner.set_request_timeout_ms(ms)
    }
    fn display_name(&self) -> String {
        self.inner.display_name()
    }
    fn connected(&self) -> bool {
        self.inner.connected()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn quiet_period_and_class_order() {
        let gate = PriorityGate::new();
        {
            let _w = gate.ticket(Priority::UserWrite);
            let _r = gate.ticket(Priority::UserRead);
        }
        let t0 = Instant::now();
        drop(gate.ticket(Priority::Background));
        assert!(t0.elapsed() >= Duration::from_millis(250), "background held for the quiet period");

        let w = gate.ticket(Priority::UserWrite);
        let done = Arc::new(AtomicBool::new(false));
        let d2 = Arc::clone(&done);
        let g3 = Arc::clone(&gate);
        let h = std::thread::spawn(move || {
            let _t = g3.ticket(Priority::DeviceChange);
            d2.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!done.load(Ordering::SeqCst), "a device change waits while a write runs");
        drop(w);
        h.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
    }
}
