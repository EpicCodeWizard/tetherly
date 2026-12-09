//! A "magic ring": one section mapped twice back to back, so any span up to `capacity` is
//! contiguous. Exposed only as `*mut u8`: IRPs and the parsers write through raw pointers.
//!
//! Placeholders (VirtualAlloc2 + MapViewOfFile3, Windows 10 1803) make the double mapping
//! race free; they are resolved at runtime so the exe still loads on older Windows, where the
//! classic reserve, release and map-at-address retry loop is used instead.

use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::*;

pub struct Arena {
    section: HANDLE,
    base: *mut u8,
    view2: *mut u8,
    cap: usize,
    mask: u64,
}

// the mapping is plain memory; who writes which span is the owner's protocol
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

type VirtualAlloc2Fn =
    unsafe extern "system" fn(HANDLE, *const c_void, usize, u32, u32, *mut c_void, u32) -> *mut c_void;
type MapViewOfFile3Fn = unsafe extern "system" fn(
    HANDLE,
    HANDLE,
    *const c_void,
    u64,
    usize,
    u32,
    u32,
    *mut c_void,
    u32,
) -> *mut c_void;

/// kernelbase's placeholder APIs, if this Windows has them (1803+).
fn placeholder_api() -> Option<(VirtualAlloc2Fn, MapViewOfFile3Fn)> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{s, w};
    // SAFETY: kernelbase is loaded in every process; the signatures match memoryapi.h.
    unsafe {
        let m = GetModuleHandleW(w!("kernelbase.dll")).ok()?;
        let va = GetProcAddress(m, s!("VirtualAlloc2"))?;
        let mv = GetProcAddress(m, s!("MapViewOfFile3"))?;
        type Raw = unsafe extern "system" fn() -> isize;
        Some((std::mem::transmute::<Raw, VirtualAlloc2Fn>(va), std::mem::transmute::<Raw, MapViewOfFile3Fn>(mv)))
    }
}

unsafe fn unmap(p: *mut u8) {
    if !p.is_null() {
        let _ = unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: p as _ }) };
    }
}

/// Both views through placeholders: (first, second).
unsafe fn map_placeholders(
    section: HANDLE,
    cap: usize,
    (va2, mv3): (VirtualAlloc2Fn, MapViewOfFile3Fn),
) -> Result<(*mut u8, *mut u8), String> {
    unsafe {
        // reserve 2x as one placeholder, split it, map the section into both halves
        let ph = va2(
            HANDLE::default(),
            std::ptr::null(),
            2 * cap,
            (MEM_RESERVE | MEM_RESERVE_PLACEHOLDER).0,
            PAGE_NOACCESS.0,
            std::ptr::null_mut(),
            0,
        ) as *mut u8;
        if ph.is_null() {
            return Err(format!("VirtualAlloc2(placeholder) failed: {}", GetLastError().0));
        }
        if VirtualFree(ph as _, cap, VIRTUAL_FREE_TYPE(MEM_RELEASE.0 | MEM_PRESERVE_PLACEHOLDER.0)).is_err() {
            let e = GetLastError().0;
            let _ = VirtualFree(ph as _, 0, MEM_RELEASE);
            return Err(format!("placeholder split failed: {e}"));
        }
        let map = |at: *mut u8| {
            mv3(
                section,
                HANDLE::default(),
                at as _,
                0,
                cap,
                MEM_REPLACE_PLACEHOLDER.0,
                PAGE_READWRITE.0,
                std::ptr::null_mut(),
                0,
            ) as *mut u8
        };
        let v1 = map(ph);
        let v2 = map(ph.add(cap));
        if v1.is_null() || v2.is_null() {
            let e = GetLastError().0;
            if v1.is_null() {
                let _ = VirtualFree(ph as _, 0, MEM_RELEASE);
            } else {
                unmap(v1);
            }
            if v2.is_null() {
                let _ = VirtualFree(ph.add(cap) as _, 0, MEM_RELEASE);
            } else {
                unmap(v2);
            }
            return Err(format!("MapViewOfFile3(arena) failed: {e}"));
        }
        Ok((v1, v2))
    }
}

/// Both views at a free 2x range found by reserving and releasing it; another thread can take
/// the range in between, so it retries.
unsafe fn map_at_free_range(section: HANDLE, cap: usize) -> Result<(*mut u8, *mut u8), String> {
    unsafe {
        for _ in 0..32 {
            let r = VirtualAlloc(None, 2 * cap, MEM_RESERVE, PAGE_NOACCESS) as *mut u8;
            if r.is_null() {
                return Err(format!("VirtualAlloc(reserve) failed: {}", GetLastError().0));
            }
            let _ = VirtualFree(r as _, 0, MEM_RELEASE);
            let at = |p: *mut u8| {
                MapViewOfFileEx(section, FILE_MAP_ALL_ACCESS, 0, 0, cap, Some(p as _)).Value as *mut u8
            };
            let v1 = at(r);
            if v1.is_null() {
                continue;
            }
            let v2 = at(r.add(cap));
            if v2.is_null() {
                unmap(v1);
                continue;
            }
            return Ok((v1, v2));
        }
        Err("MapViewOfFileEx(arena) found no free range".into())
    }
}

impl Arena {
    /// `cap` is a power of two. Returns the arena and a one-line description for the log.
    pub fn new(cap: usize) -> Result<(Arena, String), String> {
        assert!(cap.is_power_of_two());
        let mut a = Arena {
            section: HANDLE::default(),
            base: std::ptr::null_mut(),
            view2: std::ptr::null_mut(),
            cap,
            mask: cap as u64 - 1,
        };
        unsafe {
            a.section = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE | SEC_COMMIT,
                ((cap as u64) >> 32) as u32,
                cap as u32,
                None,
            )
            .map_err(|_| format!("CreateFileMapping(arena) failed: {}", GetLastError().0))?;
            let api = placeholder_api();
            let mapped = match api {
                Some(f) => map_placeholders(a.section, cap, f),
                None => map_at_free_range(a.section, cap),
            };
            let (v1, v2) = mapped?;
            a.base = v1;
            a.view2 = v2;
            // pre-touch through the first view (the second shares the pages), then lock
            let mut o = 0;
            while o < cap {
                a.base.add(o).write_volatile(0);
                o += 4096;
            }
            let locked = VirtualLock(a.base as _, cap).is_ok();
            a.base.write_volatile(0xA5);
            let mirrored = a.base.add(cap).read_volatile() == 0xA5;
            a.base.write_volatile(0);
            if !mirrored {
                return Err("arena mirror check failed".into());
            }
            let info = format!(
                "{} MB mirrored ring ({}), {}, 4 KB pages",
                cap >> 20,
                if api.is_some() { "placeholders" } else { "mapped at a free range" },
                if locked {
                    "VirtualLocked"
                } else {
                    "not locked"
                }
            );
            Ok((a, info))
        }
    }

    #[inline]
    pub fn at(&self, pos: u64) -> *mut u8 {
        unsafe { self.base.add((pos & self.mask) as usize) }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.cap
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe {
            unmap(self.view2);
            unmap(self.base);
            if !self.section.is_invalid() && !self.section.0.is_null() {
                let _ = CloseHandle(self.section);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors() {
        let (a, _) = Arena::new(1 << 20).unwrap();
        unsafe {
            let p = a.at((1 << 20) - 2);
            for i in 0..4u8 {
                p.add(i as usize).write(i + 1);
            }
            assert_eq!(*a.at(0), 3);
            assert_eq!(*a.at(1), 4);
        }
    }

    #[test]
    fn the_older_windows_path_mirrors_too() {
        let cap = 1usize << 20;
        unsafe {
            let section = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE | SEC_COMMIT, 0, cap as u32, None)
                .unwrap();
            let (v1, v2) = map_at_free_range(section, cap).unwrap();
            assert_eq!(v2, v1.add(cap));
            v1.write_volatile(7);
            assert_eq!(v2.read_volatile(), 7);
            unmap(v2);
            unmap(v1);
            let _ = CloseHandle(section);
        }
    }
}
