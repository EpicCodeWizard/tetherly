//! Spreads requests over several connections: each call takes the first idle lane,
//! so one slow request never stalls every other folder.

use std::sync::{Condvar, Mutex};

use super::{DeviceInfo, Entry, FsBackend, TreeChunkFn};
use crate::error::FsError;

struct Slot {
    backend: Box<dyn FsBackend>,
    busy: Mutex<()>,
}

pub struct PooledBackend {
    slots: Vec<Slot>,
    free: Mutex<Vec<usize>>,
    free_cv: Condvar,
}

struct GiveBack<'a> {
    pool: &'a PooledBackend,
    idx: usize,
}

impl Drop for GiveBack<'_> {
    fn drop(&mut self) {
        self.pool.free.lock().unwrap().push(self.idx);
        self.pool.free_cv.notify_one();
    }
}

impl PooledBackend {
    pub fn new(members: Vec<Box<dyn FsBackend>>) -> Self {
        let slots: Vec<Slot> = members.into_iter().map(|b| Slot { backend: b, busy: Mutex::new(()) }).collect();
        let free = (0..slots.len()).collect();
        Self { slots, free: Mutex::new(free), free_cv: Condvar::new() }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// True once no lane is writing; false after `limit`. Reads are not waited for.
    pub fn wait_writes(&self, limit: std::time::Duration) -> bool {
        let t = std::time::Instant::now();
        loop {
            if !self.writing() {
                return true;
            }
            if t.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn with<R>(&self, f: impl FnOnce(&dyn FsBackend) -> R) -> R {
        let idx = {
            let mut free = self.free_cv.wait_while(self.free.lock().unwrap(), |f| f.is_empty()).unwrap();
            free.pop().unwrap()
        };
        let _give_back = GiveBack { pool: self, idx };
        let s = &self.slots[idx];
        let _busy = s.busy.lock().unwrap();
        f(&*s.backend)
    }
}

impl FsBackend for PooledBackend {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        self.with(|b| b.enumerate(path))
    }
    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        self.with(|b| b.stat(path))
    }
    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        self.with(|b| b.read_range(path, offset, out))
    }
    fn read_range_streamed(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        self.with(|b| b.read_range_streamed(path, offset, out, progress))
    }
    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        self.with(|b| b.enumerate_tree(root, on_chunk))
    }
    fn device_info(&self) -> Option<DeviceInfo> {
        self.with(|b| b.device_info())
    }
    fn app_device_info(&self) -> Option<DeviceInfo> {
        self.with(|b| b.app_device_info())
    }
    /// Every lane, busy or not.
    fn abort(&self) {
        for s in &self.slots {
            s.backend.abort();
        }
    }
    fn writing(&self) -> bool {
        self.slots.iter().any(|s| s.backend.writing())
    }
    fn create_node(&self, path: &str, directory: bool) -> Result<(), FsError> {
        self.with(|b| b.create_node(path, directory))
    }
    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        self.with(|b| b.write_range(path, offset, data))
    }
    fn truncate(&self, path: &str, size: u64) -> Result<(), FsError> {
        self.with(|b| b.truncate(path, size))
    }
    fn remove_node(&self, path: &str) -> Result<(), FsError> {
        self.with(|b| b.remove_node(path))
    }
    fn rename_node(&self, from: &str, to: &str) -> Result<(), FsError> {
        self.with(|b| b.rename_node(from, to))
    }
    fn set_attr(&self, path: &str, modified: u64, flags: u8) -> Result<(), FsError> {
        self.with(|b| b.set_attr(path, modified, flags))
    }
    fn set_request_timeout_ms(&self, ms: u32) {
        for s in &self.slots {
            let _busy = s.busy.lock().unwrap();
            s.backend.set_request_timeout_ms(ms);
        }
    }
    fn display_name(&self) -> String {
        self.slots.first().map(|s| s.backend.display_name()).unwrap_or_default()
    }
    fn connected(&self) -> bool {
        self.slots.iter().any(|s| s.backend.connected())
    }
}
