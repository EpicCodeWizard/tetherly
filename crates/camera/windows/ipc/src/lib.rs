//! Shared-memory frame exchange, byte for byte the layout of `native/ds_filter/src/common/ipc.h`.

#![allow(clippy::missing_safety_doc)]

pub mod copy;
pub mod names;
pub mod qpc;

use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering, fence};

pub use copy::{ParallelCopier, copy_nv12, copy_nv12_rows, fill_black_nv12, nv12_to_yuy2, nv12_to_yuy2_rows};

pub const MAGIC: u32 = 0x4341_4D46; // 'CAMF'
pub const VERSION: u32 = 4;
pub const PAGE: u32 = 4096;
pub const SLOT_COUNT: u32 = 4;
pub const MAX_READERS: u32 = 8;
pub const PAYLOAD_CAPACITY: u32 = 32 << 20;
pub const SLOT_HEADER_BYTES: u32 = PAGE;
pub const SLOT_STRIDE: u32 = SLOT_HEADER_BYTES + PAYLOAD_CAPACITY;
pub const REGION_HEADER_BYTES: u32 = 4 * PAGE;
pub const CONSUME_LOG_SIZE: u32 = 64;
pub const REGION_BYTES: u64 = REGION_HEADER_BYTES as u64 + SLOT_COUNT as u64 * SLOT_STRIDE as u64;

pub const FLAG_IDR: u32 = 1 << 0;
pub const FLAG_FULL_RANGE: u32 = 1 << 1;

/// `RegionHeader::features` bit: DirectShow readers may read the MF section (one DMA for both).
pub const FEATURE_SHARED_SLOT: u32 = 1 << 0;
/// DirectShow readers may hand the slot itself to downstream filters (no consumer copy).
pub const FEATURE_DS_ZERO_COPY: u32 = 1 << 1;
/// MF section only: the receiver writes frames into the source's textures ([`GpuBlock`]).
pub const FEATURE_MF_GPU: u32 = 1 << 2;

pub const KIND_DIRECTSHOW: u32 = 1;
pub const KIND_MEDIA_FOUNDATION: u32 = 2;
pub const KIND_TOOL: u32 = 3;

#[repr(C, align(64))]
pub struct SlotHeader {
    pub seq: AtomicU64, // odd = write in progress
    pub frame_id: AtomicU64,
    pub phone_capture_us: AtomicU64,
    pub phone_encode_out_us: AtomicU64,
    pub win_recv_qpc: AtomicU64,
    pub win_au_complete_qpc: AtomicU64,
    pub win_decoded_qpc: AtomicU64,
    pub win_published_qpc: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub stride_y: AtomicU32,
    pub stride_uv: AtomicU32,
    pub offset_uv: AtomicU32,
    pub payload_bytes: AtomicU32,
    pub flags: AtomicU32,
    pub pad0: u32,
    _pad1: [u8; 32],
    pub readers: AtomicU32, // readers currently copying this slot
    _pad2: [u8; 60],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SlotGeom {
    pub width: u32,
    pub height: u32,
    pub stride_y: u32,
    pub stride_uv: u32,
    pub offset_uv: u32,
}

impl SlotHeader {
    #[inline]
    pub fn geom(&self) -> SlotGeom {
        SlotGeom {
            width: self.width.load(Ordering::Relaxed),
            height: self.height.load(Ordering::Relaxed),
            stride_y: self.stride_y.load(Ordering::Relaxed),
            stride_uv: self.stride_uv.load(Ordering::Relaxed),
            offset_uv: self.offset_uv.load(Ordering::Relaxed),
        }
    }
}

#[repr(C, align(64))]
pub struct ReaderSlot {
    pub in_use: AtomicU32, // 0 free, 1 claimed
    pub pid: AtomicU32,
    pub kind: AtomicU32, // 1 DirectShow, 2 Media Foundation
    /// 1 while the reader is blocked on its event (the writer then signals after a publish).
    pub sleeping: AtomicU32,
    pub heartbeat_qpc: AtomicU64,
    pub last_frame_id: AtomicU64,
    pub last_published_qpc: AtomicU64,
    pub last_consumed_qpc: AtomicU64,
    pub consumed_count: AtomicU64,
    pub retries: AtomicU64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ConsumeEntry {
    pub published_qpc: u64,
    pub consumed_qpc: u64,
}

#[repr(C, align(64))]
pub struct ConsumeLog {
    pub head: AtomicU32,
    pad: [u32; 15],
    /// Written by the reader (one 16-byte store pair per frame), read by the writer's reporter.
    pub e: [[AtomicU64; 2]; CONSUME_LOG_SIZE as usize],
}

#[repr(C, align(64))]
pub struct RegionHeader {
    pub magic: u32,
    pub version: u32,
    pub slot_count: u32,
    pub slot_stride: u32,
    pub slot_header_bytes: u32,
    pub payload_capacity: u32,
    pub creator_pid: AtomicU32,
    pub pad0: u32,
    _pad_a: [u8; 32],

    pub format_seq: AtomicU32,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub fps_num: AtomicU32,
    pub fps_den: AtomicU32,
    pub features: AtomicU32,
    pub pad1: [u32; 2],
    _pad_b: [u8; 32],

    pub latest: AtomicU32, // newest complete slot
    pub writer_alive: AtomicU32,
    pub publish_count: AtomicU64, // readers spin on this
    pub writer_heartbeat_qpc: AtomicU64,
    pub last_publish_qpc: AtomicU64,
    pub frame_interval_qpc: AtomicU64,
    pub reader_spin_us: AtomicU32,
    _pad_c: [u8; 20],

    pub readers: [ReaderSlot; MAX_READERS as usize],
    pub consume: [ConsumeLog; MAX_READERS as usize],
}

// layout pinned to the offsets MSVC produces for ipc.h
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<SlotHeader>() == 192);
    assert!(offset_of!(SlotHeader, frame_id) == 8);
    assert!(offset_of!(SlotHeader, win_published_qpc) == 56);
    assert!(offset_of!(SlotHeader, width) == 64);
    assert!(offset_of!(SlotHeader, offset_uv) == 80);
    assert!(offset_of!(SlotHeader, flags) == 88);
    assert!(offset_of!(SlotHeader, pad0) == 92);
    assert!(offset_of!(SlotHeader, readers) == 128);
    assert!(size_of::<SlotHeader>() <= SLOT_HEADER_BYTES as usize);

    assert!(size_of::<ReaderSlot>() == 64);
    assert!(offset_of!(ReaderSlot, pid) == 4);
    assert!(offset_of!(ReaderSlot, kind) == 8);
    assert!(offset_of!(ReaderSlot, sleeping) == 12);
    assert!(offset_of!(ReaderSlot, heartbeat_qpc) == 16);
    assert!(offset_of!(ReaderSlot, last_frame_id) == 24);
    assert!(offset_of!(ReaderSlot, last_published_qpc) == 32);
    assert!(offset_of!(ReaderSlot, last_consumed_qpc) == 40);
    assert!(offset_of!(ReaderSlot, consumed_count) == 48);
    assert!(offset_of!(ReaderSlot, retries) == 56);

    assert!(size_of::<ConsumeEntry>() == 16);
    assert!(size_of::<ConsumeLog>() == 1088);
    assert!(offset_of!(ConsumeLog, e) == 64);

    assert!(size_of::<RegionHeader>() == 9408);
    assert!(offset_of!(RegionHeader, creator_pid) == 24);
    assert!(offset_of!(RegionHeader, format_seq) == 64);
    assert!(offset_of!(RegionHeader, width) == 68);
    assert!(offset_of!(RegionHeader, fps_den) == 80);
    assert!(offset_of!(RegionHeader, features) == 84);
    assert!(offset_of!(RegionHeader, pad1) == 88);
    assert!(offset_of!(RegionHeader, latest) == 128);
    assert!(offset_of!(RegionHeader, writer_alive) == 132);
    assert!(offset_of!(RegionHeader, publish_count) == 136);
    assert!(offset_of!(RegionHeader, writer_heartbeat_qpc) == 144);
    assert!(offset_of!(RegionHeader, last_publish_qpc) == 152);
    assert!(offset_of!(RegionHeader, frame_interval_qpc) == 160);
    assert!(offset_of!(RegionHeader, reader_spin_us) == 168);
    assert!(offset_of!(RegionHeader, readers) == 192);
    assert!(offset_of!(RegionHeader, consume) == 704);
    assert!(size_of::<RegionHeader>() <= REGION_HEADER_BYTES as usize);
    assert!(REGION_BYTES == 134_250_496);
};

/// # Safety
/// `base` must point at a mapped region of `REGION_BYTES`.
#[inline]
pub unsafe fn slot_header<'a>(base: *mut u8, i: u32) -> &'a SlotHeader {
    unsafe { &*(base.add(REGION_HEADER_BYTES as usize + i as usize * SLOT_STRIDE as usize) as *const SlotHeader) }
}

/// # Safety
/// `base` must point at a mapped region of `REGION_BYTES`.
#[inline]
pub unsafe fn slot_payload(base: *mut u8, i: u32) -> *mut u8 {
    unsafe { base.add(REGION_HEADER_BYTES as usize + i as usize * SLOT_STRIDE as usize + SLOT_HEADER_BYTES as usize) }
}

/// # Safety
/// `base` must point at a mapped, writable region of at least `REGION_HEADER_BYTES`.
#[inline]
pub unsafe fn header<'a>(base: *mut u8) -> &'a RegionHeader {
    unsafe { &*(base as *const RegionHeader) }
}

/// # Safety
/// `base` must point at a writable region of `REGION_BYTES`.
pub unsafe fn init_region(base: *mut u8) {
    unsafe {
        std::ptr::write_bytes(base, 0, REGION_HEADER_BYTES as usize);
        let h = base as *mut RegionHeader;
        (*h).magic = MAGIC;
        (*h).version = VERSION;
        (*h).slot_count = SLOT_COUNT;
        (*h).slot_stride = SLOT_STRIDE;
        (*h).slot_header_bytes = SLOT_HEADER_BYTES;
        (*h).payload_capacity = PAYLOAD_CAPACITY;
        (*h).creator_pid.store(windows::Win32::System::Threading::GetCurrentProcessId(), Ordering::Relaxed);
        (*h).latest.store(u32::MAX, Ordering::Relaxed);
        for i in 0..SLOT_COUNT {
            let s = base.add(REGION_HEADER_BYTES as usize + i as usize * SLOT_STRIDE as usize);
            std::ptr::write_bytes(s, 0, std::mem::size_of::<SlotHeader>());
        }
    }
    fence(Ordering::Release);
}

/// # Safety
/// `base` must point at a mapped region of at least `REGION_HEADER_BYTES`.
pub unsafe fn valid_region(base: *const u8) -> bool {
    let h = unsafe { &*(base as *const RegionHeader) };
    h.magic == MAGIC && h.version == VERSION && h.slot_count == SLOT_COUNT && h.slot_stride == SLOT_STRIDE
}

/// Touches every page so the first frames never take a soft fault.
/// # Safety
/// `base..base+bytes` must be mapped and writable.
pub unsafe fn pretouch(base: *mut u8, bytes: u64) {
    let mut o = 0u64;
    while o < bytes {
        unsafe {
            let p = base.add(o as usize);
            std::ptr::write_volatile(p, std::ptr::read_volatile(p));
        }
        o += PAGE as u64;
    }
}

/// In the header's fourth page (the header ends at 9408), so the layout stays version 4.
pub const GPU_BLOCK_OFFSET: usize = 3 * PAGE as usize;
pub const GPU_MAGIC: u32 = 0x5550_4743; // 'CGPU'
pub const GPU_MAX_TEXTURES: usize = 4;

pub const GPU_NONE: u32 = 0;
pub const GPU_OFFERED: u32 = 1;
pub const GPU_ACCEPTED: u32 = 2;
pub const GPU_DECLINED: u32 = 3;
pub const GPU_SOURCE_DECLINED: u32 = 4;

pub const GPU_REASON_NONE: u32 = 0;
/// The D3D manager is on another adapter (Optimus); a shared texture cannot cross adapters.
pub const GPU_REASON_ADAPTER: u32 = 1;
pub const GPU_REASON_CREATE: u32 = 2;
pub const GPU_REASON_SHARE: u32 = 3;
pub const GPU_REASON_IMPORT: u32 = 4;
pub const GPU_REASON_SIZE: u32 = 5;
pub const GPU_REASON_DEVICE: u32 = 6;

/// Receiver: FREE (or a stale FILLED) to WRITING to FILLED. Source: FILLED (or FREE, to repeat)
/// to READING, back to FREE once its GPU copy is done.
pub const TEX_FREE: u32 = 0;
pub const TEX_FILLED: u32 = 1;
pub const TEX_READING: u32 = 2;
pub const TEX_WRITING: u32 = 3;

#[repr(C)]
pub struct GpuBlock {
    pub writer_magic: AtomicU32,
    pub state: AtomicU32,
    pub writer_luid: [AtomicU32; 2],
    pub source_luid: [AtomicU32; 2],
    pub generation: AtomicU32,
    pub count: AtomicU32,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub reader: AtomicU32,
    pub reason: AtomicU32,
    pub latest: AtomicU32,
    _pad0: u32,
    pub frames: AtomicU64,
    pub tex_state: [AtomicU32; GPU_MAX_TEXTURES],
    pub tex_frame_id: [AtomicU64; GPU_MAX_TEXTURES],
    pub tex_published_qpc: [AtomicU64; GPU_MAX_TEXTURES],
    /// NUL-terminated UTF-16, written before `state` becomes GPU_OFFERED.
    pub name_prefix: [AtomicU16; 128],
}

const _: () = assert!(GPU_BLOCK_OFFSET + std::mem::size_of::<GpuBlock>() <= REGION_HEADER_BYTES as usize);
const _: () = assert!(std::mem::size_of::<RegionHeader>() <= GPU_BLOCK_OFFSET);

/// # Safety
/// `base` must point at a mapped region of at least `REGION_HEADER_BYTES`.
#[inline]
pub unsafe fn gpu_block<'a>(base: *mut u8) -> &'a GpuBlock {
    unsafe { &*(base.add(GPU_BLOCK_OFFSET) as *const GpuBlock) }
}

impl GpuBlock {
    pub fn set_name_prefix(&self, s: &str) {
        let mut n = 0;
        for (d, c) in self.name_prefix.iter().zip(s.encode_utf16().take(self.name_prefix.len() - 1)) {
            d.store(c, Ordering::Relaxed);
            n += 1;
        }
        self.name_prefix[n].store(0, Ordering::Relaxed);
    }

    pub fn name_prefix(&self) -> String {
        let v: Vec<u16> = self.name_prefix.iter().map(|c| c.load(Ordering::Relaxed)).take_while(|&c| c != 0).collect();
        String::from_utf16_lossy(&v)
    }

    pub fn writer_luid(&self) -> u64 {
        self.writer_luid[0].load(Ordering::Relaxed) as u64 | ((self.writer_luid[1].load(Ordering::Relaxed) as u64) << 32)
    }
}

/// MF sample attribute (UINT64): the phone's frame id, or the receiver's sequence number.
pub const SAMPLE_FRAME_ID: windows::core::GUID = windows::core::GUID::from_u128(0x7c1f0e52_3a4b_4c8d_9e2f_5b6a7d8c9e01);

pub const SAMPLE_FROM_GPU: windows::core::GUID = windows::core::GUID::from_u128(0x7c1f0e52_3a4b_4c8d_9e2f_5b6a7d8c9e02);

pub fn gpu_texture_name(prefix: &str, i: u32) -> String {
    format!("{prefix}.{i}")
}

/// Picks a slot that is neither `latest` nor being read. Never blocks.
/// # Safety
/// `base` must point at a mapped region.
pub unsafe fn pick_write_slot(h: &RegionHeader, base: *mut u8) -> u32 {
    let latest = h.latest.load(Ordering::Relaxed);
    let start = if latest == u32::MAX { 0 } else { latest.wrapping_add(1) };
    for k in 0..SLOT_COUNT {
        let c = start.wrapping_add(k) % SLOT_COUNT;
        if c == latest {
            continue;
        }
        if unsafe { slot_header(base, c) }.readers.load(Ordering::Acquire) == 0 {
            return c;
        }
    }
    // every other slot is mid-read (3+ stalled readers): overwrite the oldest, the seqlock
    // makes those readers retry
    start % SLOT_COUNT
}

#[inline]
pub fn begin_write(s: &SlotHeader) {
    let q = s.seq.load(Ordering::Relaxed);
    s.seq.store(q | 1, Ordering::Relaxed);
    fence(Ordering::Release); // odd seq visible before payload writes
}

#[inline]
pub fn end_write(s: &SlotHeader) {
    let q = s.seq.load(Ordering::Relaxed);
    s.seq.store((q | 1) + 1, Ordering::Release);
}

#[inline]
pub fn publish(h: &RegionHeader, slot: u32, now_qpc: u64) {
    h.latest.store(slot, Ordering::Release);
    let last = h.last_publish_qpc.load(Ordering::Relaxed);
    if last != 0 {
        let prev = h.frame_interval_qpc.load(Ordering::Relaxed);
        let d = now_qpc.wrapping_sub(last);
        h.frame_interval_qpc.store(if prev != 0 { (prev * 7 + d) / 8 } else { d }, Ordering::Relaxed);
    }
    h.last_publish_qpc.store(now_qpc, Ordering::Relaxed);
    h.writer_heartbeat_qpc.store(now_qpc, Ordering::Relaxed);
    // SeqCst: pairs with the readers' sleeping mark (Dekker)
    h.publish_count.fetch_add(1, Ordering::SeqCst);
}

pub fn claim_reader(h: &RegionHeader, kind: u32) -> i32 {
    for (i, r) in h.readers.iter().enumerate() {
        if r.in_use.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            r.pid.store(unsafe { windows::Win32::System::Threading::GetCurrentProcessId() }, Ordering::Relaxed);
            r.kind.store(kind, Ordering::Relaxed);
            r.sleeping.store(0, Ordering::Relaxed);
            r.last_frame_id.store(0, Ordering::Relaxed);
            r.consumed_count.store(0, Ordering::Relaxed);
            r.retries.store(0, Ordering::Relaxed);
            r.heartbeat_qpc.store(qpc::now(), Ordering::Release);
            return i as i32;
        }
    }
    -1
}

/// Frees reader slots whose owner process has exited (crashed consumers never release).
pub fn reap_dead_readers(h: &RegionHeader) {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    for r in h.readers.iter() {
        let pid = r.pid.load(Ordering::Relaxed);
        if r.in_use.load(Ordering::Acquire) == 0 || pid == 0 {
            continue;
        }
        let dead = unsafe {
            match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                Ok(p) => {
                    let d = WaitForSingleObject(p, 0) == WAIT_OBJECT_0;
                    let _ = CloseHandle(p);
                    d
                }
                Err(_) => GetLastError() == ERROR_INVALID_PARAMETER,
            }
        };
        if dead {
            r.in_use.store(0, Ordering::Release);
        }
    }
}

pub fn release_reader(h: &RegionHeader, idx: i32) {
    if idx >= 0 {
        h.readers[idx as usize].in_use.store(0, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameInfo {
    pub frame_id: u64,
    pub phone_capture_us: u64,
    pub win_recv_qpc: u64,
    pub win_au_complete_qpc: u64,
    pub win_decoded_qpc: u64,
    pub win_published_qpc: u64,
    pub width: u32,
    pub height: u32,
    pub flags: u32,
}

/// Seqlock read of the newest slot; `copy` must tolerate torn data (discarded on retry).
/// # Safety
/// `base` must point at a mapped region of `REGION_BYTES`.
#[inline]
pub unsafe fn read_latest<F: FnMut(*const u8, &SlotGeom)>(
    h: &RegionHeader,
    base: *mut u8,
    info: &mut FrameInfo,
    mut copy: F,
    mut retries: Option<&mut u64>,
) -> bool {
    for _ in 0..8 {
        let idx = h.latest.load(Ordering::Acquire);
        if idx >= SLOT_COUNT {
            return false;
        }
        let s = unsafe { slot_header(base, idx) };
        s.readers.fetch_add(1, Ordering::AcqRel);
        let q1 = s.seq.load(Ordering::Acquire);
        if q1 & 1 != 0 {
            s.readers.fetch_sub(1, Ordering::Release);
            if let Some(r) = retries.as_deref_mut() {
                *r += 1;
            }
            std::hint::spin_loop();
            continue;
        }
        info.frame_id = s.frame_id.load(Ordering::Relaxed);
        info.phone_capture_us = s.phone_capture_us.load(Ordering::Relaxed);
        info.win_recv_qpc = s.win_recv_qpc.load(Ordering::Relaxed);
        info.win_au_complete_qpc = s.win_au_complete_qpc.load(Ordering::Relaxed);
        info.win_decoded_qpc = s.win_decoded_qpc.load(Ordering::Relaxed);
        info.win_published_qpc = s.win_published_qpc.load(Ordering::Relaxed);
        info.width = s.width.load(Ordering::Relaxed);
        info.height = s.height.load(Ordering::Relaxed);
        info.flags = s.flags.load(Ordering::Relaxed);
        let g = s.geom();
        copy(unsafe { slot_payload(base, idx) }, &g);
        fence(Ordering::Acquire);
        let q2 = s.seq.load(Ordering::Relaxed);
        s.readers.fetch_sub(1, Ordering::Release);
        if q1 == q2 {
            return true;
        }
        if let Some(r) = retries.as_deref_mut() {
            *r += 1;
        }
    }
    false
}

/// MMCSS Pro Audio critical for threads that move frames, else TIME_CRITICAL.
pub fn raise_camera_thread() {
    use windows::Win32::System::Threading::{
        AVRT_PRIORITY_CRITICAL, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority, GetCurrentThread,
        SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };
    use windows::core::w;
    unsafe {
        let mut task = 0u32;
        if let Ok(h) = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) {
            let _ = AvSetMmThreadPriority(h, AVRT_PRIORITY_CRITICAL);
            return;
        }
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitResult {
    Frame,
    Timeout,
    Stopped,
}

/// Waits for `publish_count` to pass `last_seen`; `on_wake` runs at the wake-ahead.
pub fn wait_for_frame<F: FnMut()>(
    h: &RegionHeader,
    reader_idx: i32,
    last_seen: u64,
    evt: windows::Win32::Foundation::HANDLE,
    timeout_ms: u32,
    on_wake: F,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> WaitResult {
    wait_until(h, reader_idx, || h.publish_count.load(Ordering::SeqCst) != last_seen, evt, timeout_ms, on_wake, stop)
}

pub fn wait_until<P: Fn() -> bool, F: FnMut()>(
    h: &RegionHeader,
    reader_idx: i32,
    published: P,
    evt: windows::Win32::Foundation::HANDLE,
    timeout_ms: u32,
    mut on_wake: F,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> WaitResult {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::WaitForSingleObject;
    if published() {
        return WaitResult::Frame;
    }
    let sleeping = if reader_idx >= 0 { Some(&h.readers[reader_idx as usize].sleeping) } else { None };
    let spin_us = h.reader_spin_us.load(Ordering::Relaxed);
    let end_qpc = qpc::now() + qpc::us_to_ticks(timeout_ms as f64 * 1000.0) as u64;
    let stopped = || stop.is_some_and(|s| s.load(Ordering::Relaxed));
    loop {
        if stopped() {
            return WaitResult::Stopped;
        }
        let now = qpc::now();
        if now >= end_qpc {
            return WaitResult::Timeout;
        }
        let ms = ((end_qpc - now) * 1000 / qpc::freq()) as u32 + 1;
        // Dekker pairing with the writer: mark sleeping, then re-check
        if let Some(s) = sleeping {
            s.store(1, Ordering::SeqCst);
        }
        if published() {
            if let Some(s) = sleeping {
                s.store(0, Ordering::Relaxed);
            }
            return WaitResult::Frame;
        }
        let w = unsafe { WaitForSingleObject(evt, ms.min(50)) };
        if let Some(s) = sleeping {
            s.store(0, Ordering::Relaxed);
        }
        if published() {
            return WaitResult::Frame;
        }
        if w != WAIT_OBJECT_0 || spin_us == 0 {
            continue;
        }
        on_wake();
        let deadline = qpc::now() + qpc::us_to_ticks(spin_us as f64) as u64;
        let mut n = 0u32;
        loop {
            if published() {
                return WaitResult::Frame;
            }
            n = n.wrapping_add(1);
            if n & 255 == 0 {
                if stopped() {
                    return WaitResult::Stopped;
                }
                if qpc::now() > deadline {
                    break;
                }
            }
            std::hint::spin_loop();
        }
    }
}

#[inline]
pub fn heartbeat(h: &RegionHeader, reader_idx: i32) {
    if reader_idx >= 0 {
        h.readers[reader_idx as usize].heartbeat_qpc.store(qpc::now(), Ordering::Relaxed);
    }
}

pub fn record_consumed(h: &RegionHeader, reader_idx: i32, f: &FrameInfo, retries: u64) {
    if reader_idx < 0 {
        return;
    }
    let r = &h.readers[reader_idx as usize];
    let now = qpc::now();
    r.last_frame_id.store(f.frame_id, Ordering::Relaxed);
    r.last_published_qpc.store(f.win_published_qpc, Ordering::Relaxed);
    r.last_consumed_qpc.store(now, Ordering::Relaxed);
    r.heartbeat_qpc.store(now, Ordering::Relaxed);
    r.retries.store(retries, Ordering::Relaxed);
    r.consumed_count.fetch_add(1, Ordering::Release);
    let log = &h.consume[reader_idx as usize];
    let i = log.head.load(Ordering::Relaxed);
    let e = &log.e[(i & (CONSUME_LOG_SIZE - 1)) as usize];
    e[0].store(f.win_published_qpc, Ordering::Relaxed);
    e[1].store(now, Ordering::Relaxed);
    log.head.store(i.wrapping_add(1), Ordering::Release);
}

impl ConsumeLog {
    #[inline]
    pub fn entry(&self, k: u32) -> ConsumeEntry {
        let e = &self.e[(k & (CONSUME_LOG_SIZE - 1)) as usize];
        ConsumeEntry { published_qpc: e[0].load(Ordering::Relaxed), consumed_qpc: e[1].load(Ordering::Relaxed) }
    }
}
