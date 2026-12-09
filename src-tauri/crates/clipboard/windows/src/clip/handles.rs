#![allow(clippy::missing_safety_doc)] // raw Win32 handle helpers; callers pass handles the clipboard just gave them
//! Clipboard and STGMEDIUM handles to payloads and back.

use std::ffi::c_void;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

use bytes::Bytes;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Memory::*;

use super::restore_plan::{HandleKind, RestorePayload};
use crate::core::{WinEntryStatus, limits};

const CHUNK: usize = 1 << 20;

/// Status plus bytes in memory or in a spill file.
#[derive(Clone, Debug)]
pub struct Payload {
    pub status: WinEntryStatus,
    pub bytes: Option<Bytes>,
    pub path: Option<PathBuf>,
    pub length: u64,
}

impl Payload {
    pub fn unavailable() -> Self {
        Self { status: WinEntryStatus::Unavailable, bytes: None, path: None, length: 0 }
    }
    pub fn too_large() -> Self {
        Self { status: WinEntryStatus::TooLarge, bytes: None, path: None, length: 0 }
    }
    pub fn timeout() -> Self {
        Self { status: WinEntryStatus::Timeout, bytes: None, path: None, length: 0 }
    }
    pub fn of(b: Vec<u8>) -> Self {
        let n = b.len() as u64;
        Self { status: WinEntryStatus::Ok, bytes: Some(Bytes::from(b)), path: None, length: n }
    }
}

/// Size limits shared by every entry of one capture attempt.
pub struct CaptureBudget {
    pub max_entry: i64,
    max_total: i64,
    used: AtomicI64,
    refused: std::sync::atomic::AtomicBool,
}

impl CaptureBudget {
    pub fn new(max_entry: u64, max_total: u64) -> Self {
        Self { max_entry: max_entry as i64, max_total: max_total as i64, used: AtomicI64::new(0), refused: false.into() }
    }
    /// Something did not fit: a larger budget would hold more.
    pub fn was_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }
    pub fn note_refused(&self) {
        self.refused.store(true, Ordering::SeqCst);
    }
    pub fn remaining(&self) -> i64 {
        self.max_total - self.used.load(Ordering::SeqCst)
    }
    pub fn reset(&self) {
        self.used.store(0, Ordering::SeqCst);
        self.refused.store(false, Ordering::SeqCst);
    }
    pub fn try_reserve(&self, n: i64) -> bool {
        if n > self.max_entry {
            self.note_refused();
            return false;
        }
        loop {
            let cur = self.used.load(Ordering::SeqCst);
            if cur + n > self.max_total {
                self.note_refused();
                return false;
            }
            if self.used.compare_exchange(cur, cur + n, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                return true;
            }
        }
    }
}

/// Per-capture directory for disk-backed entries.
pub struct SpillStore {
    pub directory: PathBuf,
    counter: AtomicU32,
}

impl SpillStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory, counter: AtomicU32::new(0) }
    }
    pub fn new_path(&self) -> PathBuf {
        let _ = std::fs::create_dir_all(&self.directory);
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.directory.join(format!("e{n:05}.bin"))
    }
    pub fn try_delete(p: Option<&PathBuf>) {
        if let Some(p) = p {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Copies an HGLOBAL; Unavailable when it is not a valid global.
pub unsafe fn read_hglobal(h: HGLOBAL, budget: &CaptureBudget, spill: &SpillStore, threshold: u64) -> Payload {
    unsafe {
        SetLastError(WIN32_ERROR(0));
        let size = GlobalSize(h) as u64;
        if size == 0 && GetLastError().0 != 0 {
            return Payload::unavailable();
        }
        if !budget.try_reserve(size as i64) {
            return Payload::too_large();
        }
        if size == 0 {
            return Payload::of(Vec::new());
        }
        let p = GlobalLock(h) as *const u8;
        if p.is_null() {
            return Payload::unavailable();
        }
        let res = (|| {
            if size < threshold {
                return Payload::of(std::slice::from_raw_parts(p, size as usize).to_vec());
            }
            let path = spill.new_path();
            let r = (|| -> std::io::Result<()> {
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
                let mut off = 0usize;
                while (off as u64) < size {
                    let n = CHUNK.min(size as usize - off);
                    f.write_all(std::slice::from_raw_parts(p.add(off), n))?;
                    off += n;
                }
                Ok(())
            })();
            match r {
                Ok(()) => Payload { status: WinEntryStatus::Ok, bytes: None, path: Some(path), length: size },
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                    Payload::unavailable()
                }
            }
        })();
        let _ = GlobalUnlock(h);
        res
    }
}

/// Packed DIB (BITMAPINFOHEADER + color table + bits) of an HBITMAP.
pub unsafe fn bitmap_to_dib(hbm: HBITMAP) -> Option<Vec<u8>> {
    unsafe {
        let mut bm = BITMAP::default();
        if GetObjectW(hbm.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) == 0 {
            return None;
        }
        if bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }
        let raw = bm.bmBitsPixel as i32 * (bm.bmPlanes as i32).max(1);
        let bpp: i32 = match raw {
            ..=1 => 1,
            2..=4 => 4,
            5..=8 => 8,
            9..=16 => 16,
            17..=24 => 24,
            _ => 32,
        };
        let colors = if bpp <= 8 { 1usize << bpp } else { 0 };
        let stride = (bm.bmWidth as i64 * bpp as i64 + 31) / 32 * 4;
        let image = stride * bm.bmHeight as i64;
        if image as u64 > limits::MAX_PAYLOAD {
            return None;
        }
        let header_len = 40 + colors * 4;
        let mut bmi = vec![0u8; 40 + 256 * 4];
        bmi[0..4].copy_from_slice(&40i32.to_le_bytes());
        bmi[4..8].copy_from_slice(&bm.bmWidth.to_le_bytes());
        bmi[8..12].copy_from_slice(&bm.bmHeight.to_le_bytes());
        bmi[12..14].copy_from_slice(&1u16.to_le_bytes());
        bmi[14..16].copy_from_slice(&(bpp as u16).to_le_bytes());
        let mut bits = vec![0u8; image as usize];
        let hdc = GetDC(None);
        let lines =
            GetDIBits(hdc, hbm, 0, bm.bmHeight as u32, Some(bits.as_mut_ptr() as *mut c_void), bmi.as_mut_ptr() as *mut BITMAPINFO, DIB_RGB_COLORS);
        ReleaseDC(None, hdc);
        if lines == 0 {
            return None;
        }
        let mut out = Vec::with_capacity(header_len + image as usize);
        out.extend_from_slice(&bmi[..header_len]);
        out[16..20].copy_from_slice(&0u32.to_le_bytes());
        out[20..24].copy_from_slice(&(image as u32).to_le_bytes());
        out[32..36].copy_from_slice(&0u32.to_le_bytes());
        out[36..40].copy_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&bits);
        Some(out)
    }
}

/// LOGPALETTE bytes of an HPALETTE.
pub unsafe fn palette_bytes(hpal: HPALETTE) -> Option<Vec<u8>> {
    unsafe {
        let mut count: u16 = 0;
        if GetObjectW(hpal.into(), 2, Some(&mut count as *mut u16 as *mut c_void)) == 0 {
            return None;
        }
        let mut entries = vec![PALETTEENTRY::default(); count as usize];
        if count > 0 && GetPaletteEntries(hpal, 0, Some(&mut entries)) == 0 {
            return None;
        }
        let mut b = Vec::with_capacity(4 + count as usize * 4);
        b.extend_from_slice(&0x300u16.to_le_bytes());
        b.extend_from_slice(&count.to_le_bytes());
        for e in entries {
            b.extend_from_slice(&[e.peRed, e.peGreen, e.peBlue, e.peFlags]);
        }
        Some(b)
    }
}

#[repr(C)]
struct MetaFilePict {
    mm: i32,
    x_ext: i32,
    y_ext: i32,
    hmf: *mut c_void,
}

const MFPICT_HANDLE_OFFSET: usize = std::mem::offset_of!(MetaFilePict, hmf);

/// 16-byte METAFILEPICT header plus GetMetaFileBitsEx bytes, from the HGLOBAL holding the METAFILEPICT.
pub unsafe fn metafile_pict(hglobal: HGLOBAL) -> Option<Vec<u8>> {
    unsafe {
        let p = GlobalLock(hglobal) as *const MetaFilePict;
        if p.is_null() {
            return None;
        }
        let (mm, x, y, hmf) = ((*p).mm, (*p).x_ext, (*p).y_ext, (*p).hmf);
        let _ = GlobalUnlock(hglobal);
        let bits = metafile_bits(HMETAFILE(hmf))?;
        let mut b = Vec::with_capacity(16 + bits.len());
        b.extend_from_slice(&mm.to_le_bytes());
        b.extend_from_slice(&x.to_le_bytes());
        b.extend_from_slice(&y.to_le_bytes());
        b.extend_from_slice(&0i32.to_le_bytes());
        b.extend_from_slice(&bits);
        Some(b)
    }
}

pub unsafe fn metafile_bits(hmf: HMETAFILE) -> Option<Vec<u8>> {
    unsafe {
        let n = GetMetaFileBitsEx(hmf, 0, None);
        if n == 0 {
            return None;
        }
        let mut b = vec![0u8; n as usize];
        if GetMetaFileBitsEx(hmf, n, Some(b.as_mut_ptr() as *mut c_void)) == 0 { None } else { Some(b) }
    }
}

pub unsafe fn enh_metafile(hemf: HENHMETAFILE) -> Option<Vec<u8>> {
    unsafe {
        let n = GetEnhMetaFileBits(hemf, None);
        if n == 0 {
            return None;
        }
        let mut b = vec![0u8; n as usize];
        if GetEnhMetaFileBits(hemf, Some(&mut b)) == 0 { None } else { Some(b) }
    }
}

const OBJ_PAL: u32 = 5;
const OBJ_BITMAP: u32 = 7;
const OBJ_METAFILE: u32 = 9;
const OBJ_ENHMETAFILE: u32 = 13;

/// Payload of a GDI object handle (bitmap, palette, metafiles).
pub unsafe fn gdi_object(h: *mut c_void) -> Option<Vec<u8>> {
    unsafe {
        match GetObjectType(HGDIOBJ(h)) {
            OBJ_BITMAP => bitmap_to_dib(HBITMAP(h)),
            OBJ_PAL => palette_bytes(HPALETTE(h)),
            OBJ_ENHMETAFILE => enh_metafile(HENHMETAFILE(h)),
            OBJ_METAFILE => metafile_bits(HMETAFILE(h)),
            _ => None,
        }
    }
}

/// Reads an IStream from position 0 to its end, spilling past the threshold.
pub unsafe fn read_stream(stream: &IStream, budget: &CaptureBudget, spill: &SpillStore, threshold: u64) -> Payload {
    unsafe {
        let _ = stream.Seek(0, STREAM_SEEK_SET, None);
        let mut buf = vec![0u8; CHUNK];
        let mut mem: Option<Vec<u8>> = Some(Vec::new());
        let mut file: Option<std::fs::File> = None;
        let mut path: Option<PathBuf> = None;
        let mut total: i64 = 0;
        let fail = |path: &Option<PathBuf>| {
            SpillStore::try_delete(path.as_ref());
            Payload::unavailable()
        };
        loop {
            let mut n: u32 = 0;
            let hr = stream.Read(buf.as_mut_ptr() as *mut c_void, buf.len() as u32, Some(&mut n));
            if hr.is_err() {
                drop(file.take());
                return fail(&path);
            }
            if n == 0 {
                break;
            }
            total += n as i64;
            if total > budget.max_entry {
                drop(file.take());
                SpillStore::try_delete(path.as_ref());
                return Payload::too_large();
            }
            if file.is_none() && total as u64 >= threshold {
                let p = spill.new_path();
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                    Ok(mut f) => {
                        if f.write_all(mem.as_ref().unwrap()).is_err() {
                            path = Some(p);
                            return fail(&path);
                        }
                        file = Some(f);
                        path = Some(p);
                        mem = None;
                    }
                    Err(_) => return Payload::unavailable(),
                }
            }
            let chunk = &buf[..n as usize];
            match file.as_mut() {
                Some(f) => {
                    if f.write_all(chunk).is_err() {
                        drop(file.take());
                        return fail(&path);
                    }
                }
                None => mem.as_mut().unwrap().extend_from_slice(chunk),
            }
        }
        drop(file);
        if !budget.try_reserve(total) {
            SpillStore::try_delete(path.as_ref());
            return Payload::too_large();
        }
        match path {
            Some(p) => Payload { status: WinEntryStatus::Ok, bytes: None, path: Some(p), length: total as u64 },
            None => Payload::of(mem.unwrap()),
        }
    }
}

/// Serializes an IStorage as a compound file (StgCreateDocfileOnILockBytes + CopyTo).
pub unsafe fn serialize_storage(src: &IStorage) -> Option<Vec<u8>> {
    unsafe {
        let lb = CreateILockBytesOnHGlobal(None, true).ok()?;
        let dst = StgCreateDocfileOnILockBytes(&lb, STGM_CREATE | STGM_READWRITE | STGM_SHARE_EXCLUSIVE, 0).ok()?;
        src.CopyTo(None, None, &dst).ok()?;
        dst.Commit(0).ok()?;
        let mut st = STATSTG::default();
        lb.Stat(&mut st, STATFLAG_NONAME.0 as u32).ok()?;
        if st.cbSize > limits::MAX_PAYLOAD {
            return None;
        }
        let mut b = vec![0u8; st.cbSize as usize];
        let mut read = 0u32;
        lb.ReadAt(0, b.as_mut_ptr() as *mut c_void, b.len() as u32, Some(&mut read)).ok()?;
        b.truncate(read as usize);
        Some(b)
    }
}

/// GMEM_MOVEABLE HGLOBAL holding the payload; null on failure.
pub fn alloc_hglobal(p: &RestorePayload) -> HGLOBAL {
    unsafe {
        let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, p.length as usize) else { return HGLOBAL::default() };
        if p.length == 0 {
            return h;
        }
        let ptr = GlobalLock(h) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(h));
            return HGLOBAL::default();
        }
        let ok = (|| -> std::io::Result<bool> {
            let mut s = p.open_read()?;
            let dst = std::slice::from_raw_parts_mut(ptr, p.length as usize);
            let mut off = 0usize;
            while off < dst.len() {
                let end = (off + CHUNK).min(dst.len());
                let n = s.read(&mut dst[off..end])?;
                if n == 0 {
                    break;
                }
                off += n;
            }
            Ok(off == dst.len())
        })()
        .unwrap_or(false);
        let _ = GlobalUnlock(h);
        if !ok {
            let _ = GlobalFree(Some(h));
            return HGLOBAL::default();
        }
        h
    }
}

pub fn alloc_hglobal_bytes(b: &[u8]) -> HGLOBAL {
    alloc_hglobal(&RestorePayload::of_bytes(b.to_vec()))
}

/// Handle of the right type for SetClipboardData / STGMEDIUM; null on failure.
pub fn create(kind: HandleKind, p: &RestorePayload) -> HANDLE {
    let read = || p.read_all().unwrap_or_default();
    unsafe {
        match kind {
            HandleKind::HGlobal | HandleKind::PrivateHGlobal => HANDLE(alloc_hglobal(p).0),
            HandleKind::Bitmap => HANDLE(create_bitmap(&read()).0),
            HandleKind::Palette => {
                let b = read();
                if b.len() < 4 {
                    return HANDLE::default();
                }
                HANDLE(CreatePalette(b.as_ptr() as *const LOGPALETTE).0)
            }
            HandleKind::MetafilePict => HANDLE(create_metafile_pict(&read()).0),
            HandleKind::EnhMetafile => {
                let b = read();
                if b.is_empty() {
                    return HANDLE::default();
                }
                HANDLE(SetEnhMetaFileBits(&b).0)
            }
            _ => HANDLE::default(),
        }
    }
}

pub fn free(kind: HandleKind, h: HANDLE) {
    if h.0.is_null() {
        return;
    }
    unsafe {
        match kind {
            HandleKind::Bitmap | HandleKind::Palette => {
                let _ = DeleteObject(HGDIOBJ(h.0));
            }
            HandleKind::EnhMetafile => {
                let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(h.0)));
            }
            HandleKind::MetafilePict => {
                let p = GlobalLock(HGLOBAL(h.0)) as *const u8;
                if !p.is_null() {
                    let hmf = *(p.add(MFPICT_HANDLE_OFFSET) as *const *mut c_void);
                    let _ = DeleteMetaFile(HMETAFILE(hmf));
                    let _ = GlobalUnlock(HGLOBAL(h.0));
                }
                let _ = GlobalFree(Some(HGLOBAL(h.0)));
            }
            _ => {
                let _ = GlobalFree(Some(HGLOBAL(h.0)));
            }
        }
    }
}

/// Offset of the bits in a packed DIB (header + masks + color table).
pub fn dib_bits_offset(dib: &[u8]) -> Option<usize> {
    if dib.len() < 12 {
        return None;
    }
    let size = i32::from_le_bytes(dib[..4].try_into().unwrap());
    if size == 12 {
        let bc = u16::from_le_bytes([dib[10], dib[11]]) as u32;
        let colors = if bc <= 8 { 1usize << bc } else { 0 };
        return Some(12 + colors * 3);
    }
    if size < 40 || dib.len() < size as usize {
        return None;
    }
    let bc = u16::from_le_bytes([dib[14], dib[15]]) as u32;
    let comp = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let used = u32::from_le_bytes(dib[32..36].try_into().unwrap());
    let colors = if used != 0 {
        used.min(256) as usize
    } else if bc <= 8 {
        1 << bc
    } else {
        0
    };
    let masks = if size == 40 && (comp == 3 || comp == 6) { if comp == 6 { 16 } else { 12 } } else { 0 };
    let off = size as usize + masks + colors * 4;
    (off <= dib.len()).then_some(off)
}

unsafe fn create_bitmap(dib: &[u8]) -> HBITMAP {
    let Some(off) = dib_bits_offset(dib) else { return HBITMAP::default() };
    unsafe {
        let hdc = GetDC(None);
        let p = dib.as_ptr();
        let h = CreateDIBitmap(
            hdc,
            Some(p as *const BITMAPINFOHEADER),
            CBM_INIT as u32,
            Some(p.add(off) as *const c_void),
            Some(p as *const BITMAPINFO),
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, hdc);
        h
    }
}

// Payload: mm, xExt, yExt, reserved (i32 each), then GetMetaFileBitsEx bytes.
unsafe fn create_metafile_pict(b: &[u8]) -> HGLOBAL {
    if b.len() <= 16 {
        return HGLOBAL::default();
    }
    unsafe {
        let hmf = SetMetaFileBitsEx(&b[16..]);
        if hmf.0.is_null() {
            return HGLOBAL::default();
        }
        let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of::<MetaFilePict>()) else {
            let _ = DeleteMetaFile(hmf);
            return HGLOBAL::default();
        };
        let p = GlobalLock(h) as *mut MetaFilePict;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            let _ = DeleteMetaFile(hmf);
            return HGLOBAL::default();
        }
        let i = |o: usize| i32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        *p = MetaFilePict { mm: i(0), x_ext: i(4), y_ext: i(8), hmf: hmf.0 };
        let _ = GlobalUnlock(h);
        h
    }
}

/// Bytes of an HGLOBAL (GlobalSize long).
pub unsafe fn hglobal_bytes(h: HGLOBAL) -> Vec<u8> {
    unsafe {
        let size = GlobalSize(h);
        if size == 0 {
            return Vec::new();
        }
        let p = GlobalLock(h) as *const u8;
        if p.is_null() {
            return Vec::new();
        }
        let v = std::slice::from_raw_parts(p, size).to_vec();
        let _ = GlobalUnlock(h);
        v
    }
}
