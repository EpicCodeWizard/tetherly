//! Requests and metadata on one set of lanes, file data on another, so the data link carries
//! them at their own priority (interactive and bulk). Every call waits for its reply, so a
//! caller's create then write stays in order across the two.

use super::{DeviceInfo, Entry, FsBackend, TreeChunkFn};
use crate::error::FsError;

pub struct SplitBackend {
    meta: Box<dyn FsBackend>,
    data: Box<dyn FsBackend>,
}

impl SplitBackend {
    pub fn new(meta: Box<dyn FsBackend>, data: Box<dyn FsBackend>) -> Self {
        Self { meta, data }
    }
}

impl FsBackend for SplitBackend {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        self.meta.enumerate(path)
    }
    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        self.meta.stat(path)
    }
    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        self.data.read_range(path, offset, out)
    }
    fn read_range_streamed(&self, path: &str, offset: u64, out: &mut [u8], progress: &mut dyn FnMut(usize)) -> Result<usize, FsError> {
        self.data.read_range_streamed(path, offset, out, progress)
    }
    fn enumerate_tree(&self, root: &str, on_chunk: &mut TreeChunkFn<'_>) -> Result<(), FsError> {
        self.meta.enumerate_tree(root, on_chunk)
    }
    fn device_info(&self) -> Option<DeviceInfo> {
        self.meta.device_info()
    }
    fn app_device_info(&self) -> Option<DeviceInfo> {
        self.meta.app_device_info()
    }
    fn abort(&self) {
        self.meta.abort();
        self.data.abort();
    }
    fn writing(&self) -> bool {
        self.meta.writing() || self.data.writing()
    }
    fn create_node(&self, path: &str, directory: bool) -> Result<(), FsError> {
        self.meta.create_node(path, directory)
    }
    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        self.data.write_range(path, offset, data)
    }
    fn truncate(&self, path: &str, size: u64) -> Result<(), FsError> {
        self.meta.truncate(path, size)
    }
    fn remove_node(&self, path: &str) -> Result<(), FsError> {
        self.meta.remove_node(path)
    }
    fn rename_node(&self, from: &str, to: &str) -> Result<(), FsError> {
        self.meta.rename_node(from, to)
    }
    fn set_attr(&self, path: &str, modified: u64, flags: u8) -> Result<(), FsError> {
        self.meta.set_attr(path, modified, flags)
    }
    fn set_request_timeout_ms(&self, ms: u32) {
        self.meta.set_request_timeout_ms(ms);
        self.data.set_request_timeout_ms(ms);
    }
    fn display_name(&self) -> String {
        self.meta.display_name()
    }
    fn connected(&self) -> bool {
        self.meta.connected() || self.data.connected()
    }
}
