//! Loads tetherfs_volume.dll and hands it the backends through the C ABI in
//! native/include/tetherfs_volume.h. The DLL owns the WinFsp callbacks and mounting.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use libloading::Library;

use crate::backend::{Entry, FsBackend};
use crate::error::FsError;

pub const DLL_NAME: &str = "tetherfs_volume.dll";
/// The DLL this build made (build.rs), for the tests; None without the WinFsp SDK.
pub const BUILT_DLL_PATH: Option<&str> = option_env!("TFV_DLL_PATH");
pub const ABI_VERSION: u32 = 4;
/// 3 and 4 only added optional calls.
pub const MIN_ABI_VERSION: u32 = 2;

pub const BG_LOW_PRIORITY: u32 = 0x01;
/// The wire change kinds, plus CHANGE_ALL.
pub const CHANGE_DIR: u32 = 0;
pub const CHANGE_FILE: u32 = 1;
pub const CHANGE_GONE: u32 = 2;
pub const CHANGE_ALL: u32 = 3;

pub const ENTRY_DIR: u32 = 0x01;
pub const ENTRY_SYMLINK: u32 = 0x02;
pub const ENTRY_READONLY: u32 = 0x04;
pub const ENTRY_HIDDEN: u32 = 0x08;

#[repr(C)]
pub struct TfvEntry {
    pub name: *const u16,
    pub name_len: u32,
    pub symlink_target: *const u16,
    pub symlink_target_len: u32,
    pub flags: u32,
    pub size: u64,
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
    pub changed: u64,
}

pub type EntrySink = unsafe extern "C" fn(*mut c_void, *const TfvEntry);
pub type ChunkSink = unsafe extern "C" fn(*mut c_void, *const u16, u32, *const TfvEntry, u32, i32) -> i32;
pub type StringSink = unsafe extern "C" fn(*mut c_void, *const u16, u32);
pub type LogFn = unsafe extern "C" fn(*mut c_void, *const u16, u32);
pub type ProgressFn = unsafe extern "C" fn(*mut c_void, u64, u64);
pub type ReadProgressFn = unsafe extern "C" fn(*mut c_void, u32);

#[repr(C)]
pub struct TfvBackend {
    pub ctx: *mut c_void,
    pub enumerate: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, EntrySink, *mut c_void) -> i32>,
    pub stat: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, EntrySink, *mut c_void) -> i32>,
    pub read: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, u64, u32, *mut u8, *mut u32) -> i32>,
    pub enumerate_tree: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, ChunkSink, *mut c_void) -> i32>,
    pub device_info: Option<unsafe extern "C" fn(*mut c_void, StringSink, *mut c_void, *mut u64, *mut u64) -> i32>,
    pub create_node: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, i32) -> i32>,
    pub write: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, u64, *const u8, u32, *mut u32) -> i32>,
    pub truncate: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, u64) -> i32>,
    pub remove_node: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32) -> i32>,
    pub rename_node: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, *const u16, u32) -> i32>,
    pub set_attr: Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, u64, u8) -> i32>,
    pub set_request_timeout_ms: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub connected: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    pub display_name: Option<unsafe extern "C" fn(*mut c_void, StringSink, *mut c_void)>,
    #[allow(clippy::type_complexity)]
    pub read_streamed:
        Option<unsafe extern "C" fn(*mut c_void, *const u16, u32, u64, u32, *mut u8, *mut u32, ReadProgressFn, *mut c_void) -> i32>,
}

#[repr(C)]
pub struct TfvVolumeConfig {
    pub abi_version: u32,
    pub interactive: *const TfvBackend,
    pub sweep: *const TfvBackend,
    pub changes: *const TfvBackend,
    pub slow_read: *const TfvBackend,
    pub cache_file: *const u16,
    pub fallback_name: *const u16,
    pub read_block: u32,
    pub read_depth: u32,
    pub write_block: u32,
    pub write_depth: u32,
    pub first_read: u32,
    pub flags: u32,
    pub file_info_timeout_ms: u32,
    pub reserved: u32,
}

pub const VOL_KERNEL_CACHE: u32 = 0x01;
pub const VOL_NO_FLUSH_PURGE: u32 = 0x02;
pub const VOL_CACHED_WRITES: u32 = 0x04;
pub const VOL_NO_IDLE_FLUSH: u32 = 0x08;
/// ABI 4: the host sends the device name and sizes.
pub const VOL_HOST_DEVICE_INFO: u32 = 0x10;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TfvStage {
    pub kind: u32,
    pub n: u32,
    pub p50_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub bytes: u64,
    pub busy_us: u64,
}

pub const STAGE_FIRST_BYTE: u32 = 0;
pub const STAGE_READ_WAIT: u32 = 1;
pub const STAGE_DEVICE_READ: u32 = 2;
pub const STAGE_DEVICE_WRITE: u32 = 3;

/// How the volume moves file data. Defaults are the best cells measured on the cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoShape {
    pub read_block: u32,
    pub read_depth: u32,
    pub write_block: u32,
    pub write_depth: u32,
    pub first_read: u32,
    /// Windows caches file data (WinFsp FileInfoTimeout infinite).
    pub kernel_cache: bool,
    /// With the kernel cache: write out and drop the cached data at the last close.
    pub flush_purge_on_cleanup: bool,
    /// Metadata cache time when the kernel cache is off.
    pub file_info_timeout_ms: u32,
    /// Large requests moving data at once while a stream is live on the cable (0 = no limit).
    pub paced_lanes: u32,
    /// With the kernel cache, writes are cached too; else writer handles bypass it.
    pub cached_writes: bool,
    /// A partial write buffer goes to the phone after 1 s without writes.
    pub idle_write_flush: bool,
    /// Ask the phone to push changes to folders on screen and open files.
    pub phone_watch: bool,
    /// Crawl and refresh threads on the host plan's file-crawl CPUs, crawl at lowest priority.
    pub background_cpus: bool,
}

impl Default for IoShape {
    fn default() -> Self {
        Self {
            read_block: 1 << 20,
            read_depth: 6,
            write_block: 256 << 10,
            write_depth: 6,
            first_read: 128 << 10,
            kernel_cache: true,
            flush_purge_on_cleanup: true,
            file_info_timeout_ms: 10000,
            paced_lanes: 2,
            cached_writes: false,
            idle_write_flush: true,
            phone_watch: true,
            background_cpus: true,
        }
    }
}

type Ctx = Arc<dyn FsBackend>;

fn path_of(p: *const u16, n: u32) -> String {
    if p.is_null() || n == 0 {
        return String::new();
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n as usize) })
}

fn guard(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(FsError::Io as i32)
}

fn code<T>(r: &Result<T, FsError>) -> i32 {
    match r {
        Ok(_) => 0,
        Err(e) => *e as i32,
    }
}

/// Must outlive the TfvEntry that points at it.
struct WideEntry {
    name: Vec<u16>,
    target: Vec<u16>,
}

fn wide_entry(e: &Entry) -> (WideEntry, u32) {
    let mut flags = 0;
    if e.is_dir {
        flags |= ENTRY_DIR;
    }
    if e.is_symlink {
        flags |= ENTRY_SYMLINK;
    }
    if e.read_only {
        flags |= ENTRY_READONLY;
    }
    if e.hidden {
        flags |= ENTRY_HIDDEN;
    }
    (WideEntry { name: e.name.encode_utf16().collect(), target: e.symlink_target.encode_utf16().collect() }, flags)
}

fn abi_entry(e: &Entry, w: &WideEntry, flags: u32) -> TfvEntry {
    TfvEntry {
        name: w.name.as_ptr(),
        name_len: w.name.len() as u32,
        symlink_target: w.target.as_ptr(),
        symlink_target_len: w.target.len() as u32,
        flags,
        size: e.size,
        created: e.created,
        modified: e.modified,
        accessed: e.accessed,
        changed: e.changed,
    }
}

unsafe fn ctx<'a>(c: *mut c_void) -> &'a Ctx {
    unsafe { &*(c as *const Ctx) }
}

unsafe extern "C" fn cb_enumerate(c: *mut c_void, p: *const u16, n: u32, sink: EntrySink, sc: *mut c_void) -> i32 {
    guard(|| {
        let r = unsafe { ctx(c) }.enumerate(&path_of(p, n));
        if let Ok(list) = &r {
            for e in list {
                let (w, f) = wide_entry(e);
                let a = abi_entry(e, &w, f);
                unsafe { sink(sc, &a) };
            }
        }
        code(&r)
    })
}

unsafe extern "C" fn cb_stat(c: *mut c_void, p: *const u16, n: u32, sink: EntrySink, sc: *mut c_void) -> i32 {
    guard(|| {
        let r = unsafe { ctx(c) }.stat(&path_of(p, n));
        if let Ok(e) = &r {
            let (w, f) = wide_entry(e);
            let a = abi_entry(e, &w, f);
            unsafe { sink(sc, &a) };
        }
        code(&r)
    })
}

unsafe extern "C" fn cb_read(c: *mut c_void, p: *const u16, n: u32, off: u64, len: u32, out: *mut u8, done: *mut u32) -> i32 {
    guard(|| {
        let buf: &mut [u8] = if len == 0 || out.is_null() {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(out, len as usize) }
        };
        let r = unsafe { ctx(c) }.read_range(&path_of(p, n), off, buf);
        if let Ok(k) = &r {
            unsafe { *done = *k as u32 };
        }
        code(&r)
    })
}

unsafe extern "C" fn cb_read_streamed(
    c: *mut c_void,
    p: *const u16,
    n: u32,
    off: u64,
    len: u32,
    out: *mut u8,
    done: *mut u32,
    progress: ReadProgressFn,
    pc: *mut c_void,
) -> i32 {
    guard(|| {
        let buf: &mut [u8] = if len == 0 || out.is_null() {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(out, len as usize) }
        };
        let mut on_progress = |filled: usize| unsafe { progress(pc, filled as u32) };
        let r = unsafe { ctx(c) }.read_range_streamed(&path_of(p, n), off, buf, &mut on_progress);
        if let Ok(k) = &r {
            unsafe { *done = *k as u32 };
        }
        code(&r)
    })
}

unsafe extern "C" fn cb_tree(c: *mut c_void, p: *const u16, n: u32, sink: ChunkSink, sc: *mut c_void) -> i32 {
    guard(|| {
        let mut on_chunk = |dir: &str, entries: &[Entry], partial: bool| -> bool {
            let wides: Vec<(WideEntry, u32)> = entries.iter().map(wide_entry).collect();
            let abis: Vec<TfvEntry> = entries.iter().zip(&wides).map(|(e, (w, f))| abi_entry(e, w, *f)).collect();
            let d: Vec<u16> = dir.encode_utf16().collect();
            unsafe { sink(sc, d.as_ptr(), d.len() as u32, abis.as_ptr(), abis.len() as u32, partial as i32) != 0 }
        };
        code(&unsafe { ctx(c) }.enumerate_tree(&path_of(p, n), &mut on_chunk))
    })
}

unsafe extern "C" fn cb_device_info(c: *mut c_void, sink: StringSink, sc: *mut c_void, total: *mut u64, free: *mut u64) -> i32 {
    catch_unwind(AssertUnwindSafe(|| match unsafe { ctx(c) }.device_info() {
        Some(d) => {
            let w: Vec<u16> = d.name.encode_utf16().collect();
            unsafe {
                sink(sc, w.as_ptr(), w.len() as u32);
                *total = d.total_capacity;
                *free = d.free_capacity;
            }
            1
        }
        None => 0,
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn cb_create(c: *mut c_void, p: *const u16, n: u32, dir: i32) -> i32 {
    guard(|| code(&unsafe { ctx(c) }.create_node(&path_of(p, n), dir != 0)))
}

unsafe extern "C" fn cb_write(
    c: *mut c_void,
    p: *const u16,
    n: u32,
    off: u64,
    data: *const u8,
    len: u32,
    done: *mut u32,
) -> i32 {
    guard(|| {
        let buf: &[u8] = if len == 0 || data.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data, len as usize) } };
        let r = unsafe { ctx(c) }.write_range(&path_of(p, n), off, buf);
        if let Ok(v) = &r {
            unsafe { *done = *v as u32 };
        }
        code(&r)
    })
}

unsafe extern "C" fn cb_truncate(c: *mut c_void, p: *const u16, n: u32, size: u64) -> i32 {
    guard(|| code(&unsafe { ctx(c) }.truncate(&path_of(p, n), size)))
}

unsafe extern "C" fn cb_remove(c: *mut c_void, p: *const u16, n: u32) -> i32 {
    guard(|| code(&unsafe { ctx(c) }.remove_node(&path_of(p, n))))
}

unsafe extern "C" fn cb_rename(c: *mut c_void, a: *const u16, an: u32, b: *const u16, bn: u32) -> i32 {
    guard(|| code(&unsafe { ctx(c) }.rename_node(&path_of(a, an), &path_of(b, bn))))
}

unsafe extern "C" fn cb_set_attr(c: *mut c_void, p: *const u16, n: u32, modified: u64, flags: u8) -> i32 {
    guard(|| code(&unsafe { ctx(c) }.set_attr(&path_of(p, n), modified, flags)))
}

unsafe extern "C" fn cb_timeout(c: *mut c_void, ms: u32) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { ctx(c) }.set_request_timeout_ms(ms)));
}

unsafe extern "C" fn cb_connected(c: *mut c_void) -> i32 {
    catch_unwind(AssertUnwindSafe(|| unsafe { ctx(c) }.connected() as i32)).unwrap_or(0)
}

unsafe extern "C" fn cb_name(c: *mut c_void, sink: StringSink, sc: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let w: Vec<u16> = unsafe { ctx(c) }.display_name().encode_utf16().collect();
        unsafe { sink(sc, w.as_ptr(), w.len() as u32) };
    }));
}

/// Keeps the Arc at a stable address for as long as the DLL may call into it.
pub struct ExportedBackend {
    _ctx: Box<Ctx>,
    table: Box<TfvBackend>,
}

impl ExportedBackend {
    pub fn new(b: Arc<dyn FsBackend>) -> Self {
        let mut ctx = Box::new(b);
        let p = &mut *ctx as *mut Ctx as *mut c_void;
        let table = Box::new(TfvBackend {
            ctx: p,
            enumerate: Some(cb_enumerate),
            stat: Some(cb_stat),
            read: Some(cb_read),
            enumerate_tree: Some(cb_tree),
            device_info: Some(cb_device_info),
            create_node: Some(cb_create),
            write: Some(cb_write),
            truncate: Some(cb_truncate),
            remove_node: Some(cb_remove),
            rename_node: Some(cb_rename),
            set_attr: Some(cb_set_attr),
            set_request_timeout_ms: Some(cb_timeout),
            connected: Some(cb_connected),
            display_name: Some(cb_name),
            read_streamed: Some(cb_read_streamed),
        });
        Self { _ctx: ctx, table }
    }

    pub fn table(&self) -> *const TfvBackend {
        &*self.table
    }
}

unsafe extern "C" fn log_sink(_ctx: *mut c_void, line: *const u16, len: u32) {
    let _ = catch_unwind(|| crate::log::log_line(&path_of(line, len)));
}

type FnAbiVersion = unsafe extern "C" fn() -> u32;
type FnSetLogger = unsafe extern "C" fn(Option<LogFn>, *mut c_void);
type FnWinfspLoad = unsafe extern "C" fn() -> i32;
type FnCreate = unsafe extern "C" fn(*const TfvVolumeConfig) -> *mut c_void;
type FnPreload = unsafe extern "C" fn(*mut c_void, Option<ProgressFn>, *mut c_void, *mut u64, *mut u64, *mut i32) -> i32;
type FnMount = unsafe extern "C" fn(*mut c_void, u16, *mut u16, u32) -> i32;
type FnUnmount = unsafe extern "C" fn(*mut c_void);
type FnTakeStats = unsafe extern "C" fn(*mut c_void, *mut TfvStage, u32) -> u32;
type FnSetBackground = unsafe extern "C" fn(*mut c_void, *const u32, u32, u32);
type FnPhoneChanged = unsafe extern "C" fn(*mut c_void, *const u16, u32, u32);
type FnWatchSet = unsafe extern "C" fn(*mut c_void, StringSink, *mut c_void) -> u32;
type FnSetDeviceInfo = unsafe extern "C" fn(*mut c_void, *const u16, u32, u64, u64) -> i32;

pub struct VolumeDll {
    lib: Library,
    version: u32,
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

impl VolumeDll {
    /// From next to the exe; also routes its log.
    pub fn load() -> Result<Self, String> {
        Self::load_from(&exe_dir().join(DLL_NAME))
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        tetherly_windows::dll::check_app_dll(path, tetherly_windows::dll::Publisher::Tetherly)?;
        let lib = unsafe { Library::new(path) }.map_err(|e| format!("could not load {}: {e}", path.display()))?;
        let mut dll = Self { lib, version: 0 };
        let v = unsafe { dll.sym::<FnAbiVersion>(b"tfv_abi_version\0")?() };
        if !(MIN_ABI_VERSION..=ABI_VERSION).contains(&v) {
            return Err(format!("{DLL_NAME} has ABI {v}, expected {MIN_ABI_VERSION} to {ABI_VERSION}"));
        }
        dll.version = v;
        unsafe { dll.sym::<FnSetLogger>(b"tfv_set_logger\0")?(Some(log_sink), std::ptr::null_mut()) };
        Ok(dll)
    }

    unsafe fn sym<T: Copy>(&self, name: &[u8]) -> Result<T, String> {
        unsafe { self.lib.get::<T>(name) }
            .map(|s| *s)
            .map_err(|e| format!("{DLL_NAME}: missing {}: {e}", String::from_utf8_lossy(&name[..name.len() - 1])))
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    fn optional<T: Copy>(&self, min: u32, name: &[u8]) -> Option<T> {
        if self.version < min {
            return None;
        }
        unsafe { self.sym::<T>(name) }.ok()
    }

    /// True when the WinFsp runtime is installed.
    pub fn winfsp_load(&self) -> bool {
        unsafe { self.sym::<FnWinfspLoad>(b"tfv_winfsp_load\0") }.map(|f| unsafe { f() } == 1).unwrap_or(false)
    }
}

pub struct VolumeRoles {
    pub interactive: Arc<dyn FsBackend>,
    pub sweep: Option<Arc<dyn FsBackend>>,
    pub changes: Option<Arc<dyn FsBackend>>,
    pub slow_read: Option<Arc<dyn FsBackend>>,
}

pub struct PreloadResult {
    pub ok: bool,
    pub dirs: u64,
    pub items: u64,
    pub complete: bool,
}

/// Drop unmounts and frees it before the exported backends go away.
pub struct Volume<'a> {
    dll: &'a VolumeDll,
    handle: *mut c_void,
    _backends: Vec<ExportedBackend>,
}

unsafe extern "C" fn progress_tramp(ctx: *mut c_void, dirs: u64, items: u64) {
    let f = unsafe { &mut *(ctx as *mut &mut dyn FnMut(u64, u64)) };
    let _ = catch_unwind(AssertUnwindSafe(|| f(dirs, items)));
}

impl<'a> Volume<'a> {
    pub fn create(dll: &'a VolumeDll, roles: VolumeRoles, cache_file: &str, fallback_name: &str, io: IoShape) -> Result<Self, String> {
        let mut backends = vec![ExportedBackend::new(roles.interactive)];
        let mut slot = |b: Option<Arc<dyn FsBackend>>| -> *const TfvBackend {
            match b {
                Some(b) => {
                    backends.push(ExportedBackend::new(b));
                    backends.last().unwrap().table()
                }
                None => std::ptr::null(),
            }
        };
        let sweep = slot(roles.sweep);
        let changes = slot(roles.changes);
        let slow_read = slot(roles.slow_read);
        let cache: Vec<u16> = cache_file.encode_utf16().chain([0]).collect();
        let name: Vec<u16> = fallback_name.encode_utf16().chain([0]).collect();
        let cfg = TfvVolumeConfig {
            abi_version: dll.version,
            interactive: backends[0].table(),
            sweep,
            changes,
            slow_read,
            cache_file: cache.as_ptr(),
            fallback_name: name.as_ptr(),
            read_block: io.read_block,
            read_depth: io.read_depth,
            write_block: io.write_block,
            write_depth: io.write_depth,
            first_read: io.first_read,
            flags: if io.kernel_cache { VOL_KERNEL_CACHE } else { 0 }
                | if io.flush_purge_on_cleanup { 0 } else { VOL_NO_FLUSH_PURGE }
                | if io.cached_writes { VOL_CACHED_WRITES } else { 0 }
                | if io.idle_write_flush { 0 } else { VOL_NO_IDLE_FLUSH }
                | if dll.version >= 4 { VOL_HOST_DEVICE_INFO } else { 0 },
            file_info_timeout_ms: io.file_info_timeout_ms,
            reserved: 0,
        };
        let handle = unsafe { dll.sym::<FnCreate>(b"tfv_volume_create\0")?(&cfg) };
        if handle.is_null() {
            return Err("could not create the volume".into());
        }
        Ok(Self { dll, handle, _backends: backends })
    }

    pub fn preload(&self, mut progress: impl FnMut(u64, u64)) -> PreloadResult {
        let mut r = PreloadResult { ok: false, dirs: 0, items: 0, complete: false };
        let mut c = 0i32;
        let mut dynf: &mut dyn FnMut(u64, u64) = &mut progress;
        let Ok(f) = (unsafe { self.dll.sym::<FnPreload>(b"tfv_volume_preload\0") }) else { return r };
        r.ok = unsafe {
            f(self.handle, Some(progress_tramp), &mut dynf as *mut _ as *mut c_void, &mut r.dirs, &mut r.items, &mut c)
        } == 1;
        r.complete = c != 0;
        r
    }

    pub fn mount(&self, letter: char) -> Result<(), String> {
        let f = unsafe { self.dll.sym::<FnMount>(b"tfv_volume_mount\0")? };
        let mut err = [0u16; 512];
        if unsafe { f(self.handle, letter as u16, err.as_mut_ptr(), err.len() as u32) } == 1 {
            Ok(())
        } else {
            let n = err.iter().position(|&c| c == 0).unwrap_or(err.len());
            Err(String::from_utf16_lossy(&err[..n]))
        }
    }

    /// `cpus` are CPU set IDs (empty: no change). False before ABI 3.
    pub fn set_background(&self, cpus: &[u32], low: bool) -> bool {
        let Some(f) = self.dll.optional::<FnSetBackground>(3, b"tfv_volume_set_background\0") else { return false };
        unsafe { f(self.handle, cpus.as_ptr(), cpus.len() as u32, if low { BG_LOW_PRIORITY } else { 0 }) };
        true
    }

    /// None before ABI 3.
    pub fn notifier(&self) -> Option<Notifier<'_>> {
        Some(Notifier {
            handle: self.handle,
            changed: self.dll.optional::<FnPhoneChanged>(3, b"tfv_volume_phone_changed\0")?,
            watch: self.dll.optional::<FnWatchSet>(3, b"tfv_volume_watch_set\0")?,
            _volume: std::marker::PhantomData,
        })
    }

    /// Since the last call, one entry per operation class that ran.
    pub fn take_stats(&self) -> Vec<TfvStage> {
        let Ok(f) = (unsafe { self.dll.sym::<FnTakeStats>(b"tfv_volume_take_stats\0") }) else { return Vec::new() };
        let mut out = [TfvStage::default(); 8];
        let n = unsafe { f(self.handle, out.as_mut_ptr(), out.len() as u32) } as usize;
        out[..n.min(out.len())].to_vec()
    }

    pub fn unmount(&self) {
        if let Ok(f) = unsafe { self.dll.sym::<FnUnmount>(b"tfv_volume_unmount\0") } {
            unsafe { f(self.handle) };
        }
    }

    /// The drive goes at once; threads are told to stop but not joined. False before ABI 4.
    pub fn unmount_begin(&self) -> bool {
        let Some(f) = self.dll.optional::<FnUnmount>(4, b"tfv_volume_unmount_begin\0") else { return false };
        unsafe { f(self.handle) };
        true
    }

    /// The drive stays. False before ABI 4.
    pub fn stop_background(&self) -> bool {
        let Some(f) = self.dll.optional::<FnUnmount>(4, b"tfv_volume_stop_background\0") else { return false };
        unsafe { f(self.handle) };
        true
    }

    /// None before ABI 4 (that volume asks the backend itself).
    pub fn device_sink(&self) -> Option<DeviceSink<'_>> {
        Some(DeviceSink {
            handle: self.handle,
            set: self.dll.optional::<FnSetDeviceInfo>(4, b"tfv_volume_set_device_info\0")?,
            _volume: std::marker::PhantomData,
        })
    }
}

/// Usable from any thread while the volume lives.
#[derive(Clone, Copy)]
pub struct DeviceSink<'a> {
    handle: *mut c_void,
    set: FnSetDeviceInfo,
    _volume: std::marker::PhantomData<&'a ()>,
}

// SAFETY: the call takes the volume's lock; the lifetime keeps the handle valid.
unsafe impl Send for DeviceSink<'_> {}
unsafe impl Sync for DeviceSink<'_> {}

impl DeviceSink<'_> {
    /// An empty name or a 0 keeps the current value. True when the label or total changed.
    pub fn set(&self, name: &str, total: u64, free: u64) -> bool {
        let w: Vec<u16> = name.encode_utf16().collect();
        unsafe { (self.set)(self.handle, w.as_ptr(), w.len() as u32, total, free) == 1 }
    }
}

/// Usable from any thread while the volume lives.
#[derive(Clone, Copy)]
pub struct Notifier<'a> {
    handle: *mut c_void,
    changed: FnPhoneChanged,
    watch: FnWatchSet,
    _volume: std::marker::PhantomData<&'a ()>,
}

// SAFETY: both calls are thread safe; the lifetime keeps the handle valid.
unsafe impl Send for Notifier<'_> {}
unsafe impl Sync for Notifier<'_> {}

impl Notifier<'_> {
    /// `kind` is one of `CHANGE_*`.
    pub fn phone_changed(&self, path: &str, kind: u32) {
        let w: Vec<u16> = path.encode_utf16().collect();
        unsafe { (self.changed)(self.handle, w.as_ptr(), w.len() as u32, kind) };
    }

    pub fn watch_set(&self) -> Vec<String> {
        unsafe extern "C" fn push(ctx: *mut c_void, s: *const u16, n: u32) {
            let out = unsafe { &mut *(ctx as *mut Vec<String>) };
            let units = if s.is_null() || n == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(s, n as usize) } };
            out.push(String::from_utf16_lossy(units));
        }
        let mut out: Vec<String> = Vec::new();
        unsafe { (self.watch)(self.handle, push, &mut out as *mut _ as *mut c_void) };
        out
    }
}

impl files_ios::watch::WatchTarget for Notifier<'_> {
    fn watch_set(&self) -> Vec<String> {
        Notifier::watch_set(self)
    }
    fn phone_changed(&self, path: &str, kind: u32) {
        Notifier::phone_changed(self, path, kind)
    }
}

const _: () = assert!(CHANGE_ALL == files_ios::watch::CHANGE_ALL);

impl Drop for Volume<'_> {
    fn drop(&mut self) {
        if let Ok(f) = unsafe { self.dll.sym::<FnUnmount>(b"tfv_volume_destroy\0") } {
            unsafe { f(self.handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// x64 MSVC layout of the structs in tetherfs_volume.h.
    #[test]
    fn abi_layout() {
        assert_eq!(size_of::<TfvEntry>(), 72);
        assert_eq!(offset_of!(TfvEntry, flags), 28);
        assert_eq!(offset_of!(TfvEntry, size), 32);
        assert_eq!(offset_of!(TfvEntry, changed), 64);
        assert_eq!(size_of::<TfvBackend>(), 16 * 8);
        assert_eq!(offset_of!(TfvBackend, display_name), 14 * 8);
        assert_eq!(offset_of!(TfvBackend, read_streamed), 15 * 8);
        assert_eq!(size_of::<TfvVolumeConfig>(), 88);
        assert_eq!(offset_of!(TfvVolumeConfig, fallback_name), 48);
        assert_eq!(offset_of!(TfvVolumeConfig, read_block), 56);
        assert_eq!(offset_of!(TfvVolumeConfig, flags), 76);
        assert_eq!(size_of::<TfvStage>(), 48);
        assert_eq!(offset_of!(TfvStage, busy_us), 40);
    }
}
