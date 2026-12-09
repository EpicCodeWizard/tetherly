//! Data sources behind the volume: the protocol client with reconnect and resend
//! (`usbmux_fs`), the first-free lane pool, the metadata/data split, the priority gate,
//! and a local folder mirror used by `mount --local` and the tests.

pub mod local_fs;
pub mod pooled;
pub mod priority;
pub mod split;
pub mod usbmux_fs;

use std::collections::VecDeque;

use crate::error::FsError;
use crate::path_util::{join_backend, normalize_backend};
pub use crate::proto::Entry;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub total_capacity: u64,
    pub free_capacity: u64,
}

/// Once per directory, parents before children. Return false to stop.
pub type TreeChunkFn<'a> = dyn FnMut(&str, &[Entry], bool) -> bool + 'a;

/// Everything the volume needs from a data source. Writes default to AccessDenied.
pub trait FsBackend: Send + Sync {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError>;
    fn stat(&self, path: &str) -> Result<Entry, FsError>;
    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError>;

    /// Calls `progress(filled)` as bytes land at the start of `out`.
    fn read_range_streamed(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        let n = self.read_range(path, offset, out)?;
        if n > 0 {
            progress(n);
        }
        Ok(n)
    }

    /// Default: breadth-first on enumerate(), soft-capped at 200000 folders.
    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        const MAX_DIRS: usize = 200000;
        let mut queue = VecDeque::from([normalize_backend(root)]);
        let mut processed = 0;
        while let Some(dir) = queue.pop_front() {
            if processed >= MAX_DIRS {
                break;
            }
            processed += 1;
            let r = self.enumerate(&dir);
            // unreadable: streamed empty and left on demand
            let partial = r.is_err();
            let entries = r.unwrap_or_default();
            if !on_chunk(&dir, &entries, partial) {
                return Ok(());
            }
            for e in entries.iter().filter(|e| e.is_dir && !e.is_symlink) {
                queue.push_back(join_backend(&dir, &e.name));
            }
        }
        Ok(())
    }

    fn device_info(&self) -> Option<DeviceInfo> {
        None
    }
    /// The app's own answer only, no lockdownd round.
    fn app_device_info(&self) -> Option<DeviceInfo> {
        self.device_info()
    }
    /// From any thread: requests in flight fail at once and nothing is dialled again.
    fn abort(&self) {}
    /// A request that changes the phone is in flight.
    fn writing(&self) -> bool {
        false
    }
    fn create_node(&self, _path: &str, _directory: bool) -> Result<(), FsError> {
        Err(FsError::AccessDenied)
    }
    /// Bytes written, as the device replied.
    fn write_range(&self, _path: &str, _offset: u64, _data: &[u8]) -> Result<u64, FsError> {
        Err(FsError::AccessDenied)
    }
    fn truncate(&self, _path: &str, _size: u64) -> Result<(), FsError> {
        Err(FsError::AccessDenied)
    }
    fn remove_node(&self, _path: &str) -> Result<(), FsError> {
        Err(FsError::AccessDenied)
    }
    fn rename_node(&self, _from: &str, _to: &str) -> Result<(), FsError> {
        Err(FsError::AccessDenied)
    }
    fn set_attr(&self, _path: &str, _modified: u64, _flags: u8) -> Result<(), FsError> {
        Err(FsError::AccessDenied)
    }
    fn set_request_timeout_ms(&self, _ms: u32) {}
    fn display_name(&self) -> String;
    fn connected(&self) -> bool;
}

impl<T: FsBackend + ?Sized> FsBackend for std::sync::Arc<T> {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        (**self).enumerate(path)
    }
    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        (**self).stat(path)
    }
    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        (**self).read_range(path, offset, out)
    }
    fn read_range_streamed(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        (**self).read_range_streamed(path, offset, out, progress)
    }
    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        (**self).enumerate_tree(root, on_chunk)
    }
    fn device_info(&self) -> Option<DeviceInfo> {
        (**self).device_info()
    }
    fn app_device_info(&self) -> Option<DeviceInfo> {
        (**self).app_device_info()
    }
    fn abort(&self) {
        (**self).abort()
    }
    fn writing(&self) -> bool {
        (**self).writing()
    }
    fn create_node(&self, path: &str, directory: bool) -> Result<(), FsError> {
        (**self).create_node(path, directory)
    }
    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        (**self).write_range(path, offset, data)
    }
    fn truncate(&self, path: &str, size: u64) -> Result<(), FsError> {
        (**self).truncate(path, size)
    }
    fn remove_node(&self, path: &str) -> Result<(), FsError> {
        (**self).remove_node(path)
    }
    fn rename_node(&self, from: &str, to: &str) -> Result<(), FsError> {
        (**self).rename_node(from, to)
    }
    fn set_attr(&self, path: &str, modified: u64, flags: u8) -> Result<(), FsError> {
        (**self).set_attr(path, modified, flags)
    }
    fn set_request_timeout_ms(&self, ms: u32) {
        (**self).set_request_timeout_ms(ms)
    }
    fn display_name(&self) -> String {
        (**self).display_name()
    }
    fn connected(&self) -> bool {
        (**self).connected()
    }
}
