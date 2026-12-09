//! The Global\ frame section, created here: the user's receiver lacks SeCreateGlobalPrivilege.

use crate::trace;
use camera_ipc::{self as ipc, names};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, AtomicIsize, AtomicPtr, Ordering};
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::*;
use windows::Win32::Security::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::*;
use windows::core::{HRESULT, PCWSTR};

/// SYSTEM, LocalService, Administrators: full. Interactive users (the receiver): full section
/// access, since it writes frames. App containers: read.
const SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GA;;;IU)(A;;GR;;;AC)";

#[derive(Clone, Copy, Debug)]
pub struct StreamFormat {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

impl Default for StreamFormat {
    fn default() -> Self {
        StreamFormat { width: 1920, height: 1080, fps_num: 30, fps_den: 1 }
    }
}

pub(crate) struct Sa {
    pub sa: SECURITY_ATTRIBUTES,
    sd: PSECURITY_DESCRIPTOR,
}

impl Sa {
    pub fn new() -> Option<Sa> {
        let w = names::wide(SDDL);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(w.as_ptr()), SDDL_REVISION_1, &mut sd, None).ok()?;
        }
        Some(Sa {
            sa: SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() },
            sd,
        })
    }
}

impl Drop for Sa {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.sd.0)));
        }
    }
}

/// Handles are atomics for the lock-free delivery thread; open and close take `lock`.
#[derive(Default)]
pub struct SharedFrames {
    lock: Mutex<()>,
    section: AtomicIsize,
    fmt_event: AtomicIsize,
    event: AtomicIsize,
    base: AtomicPtr<u8>,
    reader: AtomicI32,
}

fn h(v: isize) -> HANDLE {
    HANDLE(v as *mut c_void)
}

impl SharedFrames {
    pub fn new() -> Self {
        let s = SharedFrames::default();
        s.reader.store(-1, Ordering::Relaxed);
        s
    }

    pub fn base(&self) -> *mut u8 {
        self.base.load(Ordering::Acquire)
    }
    pub fn header(&self) -> Option<&ipc::RegionHeader> {
        let b = self.base();
        if b.is_null() { None } else { Some(unsafe { ipc::header(b) }) }
    }
    pub fn event(&self) -> HANDLE {
        h(self.event.load(Ordering::Relaxed))
    }
    pub fn reader_index(&self) -> i32 {
        self.reader.load(Ordering::Relaxed)
    }

    pub fn open(&self) -> windows::core::Result<bool> {
        let _g = self.lock.lock().unwrap();
        if !self.base().is_null() {
            return Ok(false);
        }
        let sa = Sa::new();
        let psa = sa.as_ref().map(|s| &s.sa as *const SECURITY_ATTRIBUTES);
        let name = names::wide(&names::mf_section());
        let mut is_new = false;
        unsafe {
            let section = match CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                psa,
                PAGE_READWRITE | SEC_COMMIT,
                (ipc::REGION_BYTES >> 32) as u32,
                ipc::REGION_BYTES as u32,
                PCWSTR(name.as_ptr()),
            ) {
                Ok(s) => {
                    is_new = GetLastError() != ERROR_ALREADY_EXISTS;
                    s
                }
                Err(e) => {
                    // not in the Frame Server (no SeCreateGlobalPrivilege): open an existing one
                    trace(&format!("CreateFileMapping(Global) failed {:?}; trying open", e.code()));
                    OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, PCWSTR(name.as_ptr())).inspect_err(|e| {
                        trace(&format!("OpenFileMapping(Global) failed {:?}", e.code()));
                    })?
                }
            };
            let v = MapViewOfFile(section, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0);
            if v.Value.is_null() {
                let e = GetLastError();
                let _ = CloseHandle(section);
                return Err(HRESULT::from_win32(e.0).into());
            }
            let b = v.Value as *mut u8;
            if is_new {
                ipc::init_region(b);
                // header only: payload pages are committed as frames arrive
                ipc::pretouch(b, ipc::REGION_HEADER_BYTES as u64);
            } else if !ipc::valid_region(b) {
                trace("existing Global section has a foreign layout");
                let _ = UnmapViewOfFile(v);
                let _ = CloseHandle(section);
                return Err(windows::Win32::Foundation::E_UNEXPECTED.into());
            }
            self.section.store(section.0 as isize, Ordering::Relaxed);
            let fname = names::wide(&names::mf_format_ready());
            let fmt = CreateEventW(psa, true, false, PCWSTR(fname.as_ptr()))
                .or_else(|_| OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(fname.as_ptr())));
            if let Ok(f) = fmt {
                self.fmt_event.store(f.0 as isize, Ordering::Relaxed);
            }
            let hdr = ipc::header(b);
            let r = ipc::claim_reader(hdr, ipc::KIND_MEDIA_FOUNDATION);
            self.reader.store(r, Ordering::Relaxed);
            if r >= 0 {
                let en = names::wide(&names::mf_event(r as u32));
                let e = CreateEventW(psa, false, false, PCWSTR(en.as_ptr()))
                    .or_else(|_| OpenEventW(SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE, false, PCWSTR(en.as_ptr())));
                if let Ok(e) = e {
                    self.event.store(e.0 as isize, Ordering::Relaxed);
                }
            }
            self.base.store(b, Ordering::Release);
            trace(&format!("Global section {}, reader {r}", if is_new { "created" } else { "opened" }));
        }
        Ok(is_new)
    }

    pub fn wait_for_format(&self, timeout_ms: u64) -> Option<StreamFormat> {
        let hdr = self.header()?;
        let end = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            let (w, hh) = (hdr.width.load(Ordering::Relaxed), hdr.height.load(Ordering::Relaxed));
            if hdr.format_seq.load(Ordering::Acquire) != 0 && w != 0 && hh != 0 {
                let n = hdr.fps_num.load(Ordering::Relaxed);
                let d = hdr.fps_den.load(Ordering::Relaxed);
                return Some(StreamFormat { width: w, height: hh, fps_num: if n != 0 { n } else { 30 }, fps_den: if d != 0 { d } else { 1 } });
            }
            let now = std::time::Instant::now();
            if now >= end {
                return None;
            }
            let left = (end - now).as_millis().min(50) as u32;
            let f = self.fmt_event.load(Ordering::Relaxed);
            unsafe {
                if f != 0 {
                    WaitForSingleObject(h(f), left);
                } else {
                    Sleep(5);
                }
            }
        }
    }

    pub fn close(&self) {
        let _g = self.lock.lock().unwrap();
        let b = self.base.swap(std::ptr::null_mut(), Ordering::AcqRel);
        let r = self.reader.swap(-1, Ordering::Relaxed);
        unsafe {
            if !b.is_null() && r >= 0 {
                ipc::release_reader(ipc::header(b), r);
            }
            for a in [&self.event, &self.fmt_event] {
                let v = a.swap(0, Ordering::Relaxed);
                if v != 0 {
                    let _ = CloseHandle(h(v));
                }
            }
            if !b.is_null() {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: b as *mut c_void });
            }
            let s = self.section.swap(0, Ordering::Relaxed);
            if s != 0 {
                let _ = CloseHandle(h(s));
            }
        }
    }
}

impl Drop for SharedFrames {
    fn drop(&mut self) {
        self.close();
    }
}
