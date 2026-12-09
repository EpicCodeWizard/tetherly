//! Shared-memory audio ring: the receiver writes, the DirectShow filter in each app reads. Same
//! layout as `native/ds_filter/src/common/ipc.h`; any change bumps `VERSION` on both sides.

use std::cell::UnsafeCell;
use std::mem::{align_of, offset_of, size_of};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{GetCurrentProcessId, WaitForSingleObject};

use crate::qpc::{qpc, qpc_per_ms};

pub const MAGIC: u32 = 0x4349_4D43; // "CMIC"
pub const VERSION: u32 = 1;
pub const SECTION_NAME: &str = "Local\\ContinuityMicrophone.DS.v1";
pub const MAX_READERS: u32 = 8;
pub const MAX_CHANNELS: u32 = 8;
pub const RING_FRAMES: u32 = 1 << 16;
pub const PACKET_LOG_SIZE: u32 = 1024;
pub const CONSUME_LOG_SIZE: u32 = 1024;
pub const READER_TIMEOUT_MS: u64 = 2000;

pub fn event_name(i: u32) -> String {
    format!("Local\\ContinuityMicrophone.DS.v1.evt.{i}")
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct PacketEntry {
    pub end_frame: u64,
    pub published_qpc: u64,
    pub recv_qpc: u64,
    pub capture_qpc: i64,
    pub frames: u32,
    pub seq: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct ConsumeEntry {
    pub published_qpc: u64,
    pub consumed_qpc: u64,
    pub capture_qpc: i64,
    pub frames: u32,
    pub backlog_frames: u32,
}

#[repr(C, align(64))]
pub struct ReaderSlot {
    pub claimed: AtomicU32,
    pub sleeping: AtomicU32,
    pub heartbeat_qpc: AtomicU64,
    pub overruns: AtomicU64,
    pub catch_ups: AtomicU64,
    pub delivered: AtomicU64,
    pub pad: [u8; 24],
}

#[repr(C, align(64))]
pub struct ConsumeLog {
    pub head: AtomicU32,
    pub pad: [u32; 15],
    pub e: UnsafeCell<[ConsumeEntry; CONSUME_LOG_SIZE as usize]>,
}

#[repr(C, align(64))]
pub struct PacketLog(pub UnsafeCell<[PacketEntry; PACKET_LOG_SIZE as usize]>);

#[repr(C, align(64))]
pub struct RegionHeader {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub header_bytes: AtomicU32,
    pub ring_frames: AtomicU32,
    pub format_seq: AtomicU32,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    pub catch_up_frames: AtomicU32,
    pub deliver_frames: AtomicU32,
    pub streaming: AtomicU32,
    pub writer_pid: AtomicU32,
    pub pad0: u32,
    pub write_frame: AtomicU64,
    pub writer_heartbeat_qpc: AtomicU64,
    pub format_start_frame: AtomicU64,
    pub packet_head: AtomicU32,
    pub pad1: u32,
    pub device_name: UnsafeCell<[u8; 256]>,
    pub packets: PacketLog,
    pub readers: [ReaderSlot; MAX_READERS as usize],
    pub consume: [ConsumeLog; MAX_READERS as usize],
}

// every cross-process field is atomic or written by exactly one side
unsafe impl Sync for RegionHeader {}
unsafe impl Send for RegionHeader {}

pub const HEADER_BYTES: usize = (size_of::<RegionHeader>() + 4095) & !4095;
pub const RING_BYTES: usize = RING_FRAMES as usize * MAX_CHANNELS as usize * size_of::<f32>();
pub const SECTION_BYTES: usize = HEADER_BYTES + RING_BYTES;

// what MSVC prints for ipc.h in x64 and x86 (ipc_layout.exe, rechecked by tests/layout.rs)
const _: () = {
    assert!(size_of::<PacketEntry>() == 40);
    assert!(align_of::<PacketEntry>() == 8);
    assert!(offset_of!(PacketEntry, end_frame) == 0);
    assert!(offset_of!(PacketEntry, published_qpc) == 8);
    assert!(offset_of!(PacketEntry, recv_qpc) == 16);
    assert!(offset_of!(PacketEntry, capture_qpc) == 24);
    assert!(offset_of!(PacketEntry, frames) == 32);
    assert!(offset_of!(PacketEntry, seq) == 36);

    assert!(size_of::<ConsumeEntry>() == 32);
    assert!(offset_of!(ConsumeEntry, published_qpc) == 0);
    assert!(offset_of!(ConsumeEntry, consumed_qpc) == 8);
    assert!(offset_of!(ConsumeEntry, capture_qpc) == 16);
    assert!(offset_of!(ConsumeEntry, frames) == 24);
    assert!(offset_of!(ConsumeEntry, backlog_frames) == 28);

    assert!(size_of::<ReaderSlot>() == 64);
    assert!(align_of::<ReaderSlot>() == 64);
    assert!(offset_of!(ReaderSlot, claimed) == 0);
    assert!(offset_of!(ReaderSlot, sleeping) == 4);
    assert!(offset_of!(ReaderSlot, heartbeat_qpc) == 8);
    assert!(offset_of!(ReaderSlot, overruns) == 16);
    assert!(offset_of!(ReaderSlot, catch_ups) == 24);
    assert!(offset_of!(ReaderSlot, delivered) == 32);

    assert!(size_of::<ConsumeLog>() == 32832);
    assert!(offset_of!(ConsumeLog, head) == 0);
    assert!(offset_of!(ConsumeLog, e) == 64);

    assert!(size_of::<RegionHeader>() == 304512);
    assert!(align_of::<RegionHeader>() == 64);
    assert!(offset_of!(RegionHeader, magic) == 0);
    assert!(offset_of!(RegionHeader, version) == 4);
    assert!(offset_of!(RegionHeader, header_bytes) == 8);
    assert!(offset_of!(RegionHeader, ring_frames) == 12);
    assert!(offset_of!(RegionHeader, format_seq) == 16);
    assert!(offset_of!(RegionHeader, sample_rate) == 20);
    assert!(offset_of!(RegionHeader, channels) == 24);
    assert!(offset_of!(RegionHeader, catch_up_frames) == 28);
    assert!(offset_of!(RegionHeader, deliver_frames) == 32);
    assert!(offset_of!(RegionHeader, streaming) == 36);
    assert!(offset_of!(RegionHeader, writer_pid) == 40);
    assert!(offset_of!(RegionHeader, write_frame) == 48);
    assert!(offset_of!(RegionHeader, writer_heartbeat_qpc) == 56);
    assert!(offset_of!(RegionHeader, format_start_frame) == 64);
    assert!(offset_of!(RegionHeader, packet_head) == 72);
    assert!(offset_of!(RegionHeader, device_name) == 80);
    assert!(offset_of!(RegionHeader, packets) == 384);
    assert!(offset_of!(RegionHeader, readers) == 41344);
    assert!(offset_of!(RegionHeader, consume) == 41856);

    assert!(HEADER_BYTES == 307200);
    assert!(RING_BYTES == 2097152);
    assert!(SECTION_BYTES == 2404352);
};

/// # Safety
/// `base` must point at a mapped section of at least `HEADER_BYTES`.
pub unsafe fn valid_region(base: *const u8) -> bool {
    let h = unsafe { &*(base as *const RegionHeader) };
    h.magic.load(Ordering::Relaxed) == MAGIC
        && h.version.load(Ordering::Relaxed) == VERSION
        && h.header_bytes.load(Ordering::Relaxed) as usize == HEADER_BYTES
        && h.ring_frames.load(Ordering::Relaxed) == RING_FRAMES
}

pub fn now_qpc() -> u64 {
    qpc()
}

impl RegionHeader {
    pub fn packet(&self, i: u32) -> PacketEntry {
        unsafe {
            std::ptr::read_volatile(
                (self.packets.0.get() as *const PacketEntry)
                    .add((i & (PACKET_LOG_SIZE - 1)) as usize),
            )
        }
    }

    pub fn set_packet(&self, i: u32, e: PacketEntry) {
        unsafe {
            std::ptr::write_volatile(
                (self.packets.0.get() as *mut PacketEntry)
                    .add((i & (PACKET_LOG_SIZE - 1)) as usize),
                e,
            )
        }
    }

    pub fn consume_entry(&self, reader: usize, i: u32) -> ConsumeEntry {
        let log = &self.consume[reader];
        unsafe {
            std::ptr::read_volatile(
                (log.e.get() as *const ConsumeEntry).add((i & (CONSUME_LOG_SIZE - 1)) as usize),
            )
        }
    }

    pub fn device_name(&self) -> String {
        let b = unsafe { std::ptr::read_volatile(self.device_name.get()) };
        let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..n]).into_owned()
    }
}

// reader side as the filter does it; only the self-test and tests use it

pub fn claim_reader(h: &RegionHeader) -> i32 {
    let pid = unsafe { GetCurrentProcessId() };
    let now = now_qpc();
    let stale = READER_TIMEOUT_MS * qpc_per_ms();
    for i in 0..MAX_READERS as usize {
        let r = &h.readers[i];
        let mut got = r
            .claimed
            .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst);
        if let Err(owner) = got
            && now.wrapping_sub(r.heartbeat_qpc.load(Ordering::Acquire)) > stale
        {
            got = r
                .claimed
                .compare_exchange(owner, pid, Ordering::SeqCst, Ordering::SeqCst);
        }
        if got.is_ok() {
            r.sleeping.store(0, Ordering::SeqCst);
            r.heartbeat_qpc.store(now, Ordering::Release);
            return i as i32;
        }
    }
    -1
}

pub fn release_reader(h: &RegionHeader, idx: i32) {
    if idx < 0 || idx >= MAX_READERS as i32 {
        return;
    }
    let r = &h.readers[idx as usize];
    r.sleeping.store(0, Ordering::SeqCst);
    r.heartbeat_qpc.store(0, Ordering::SeqCst);
    r.claimed.store(0, Ordering::Release);
}

pub fn heartbeat(h: &RegionHeader, idx: i32) {
    h.readers[idx as usize]
        .heartbeat_qpc
        .store(now_qpc(), Ordering::Release);
}

/// The sleeping flag plus re-check close the race with a writer publishing before the wait.
pub fn wait_for_data(
    h: &RegionHeader,
    idx: i32,
    seen_frame: u64,
    ev: HANDLE,
    timeout_ms: u32,
) -> bool {
    let r = &h.readers[idx as usize];
    if h.write_frame.load(Ordering::Acquire) > seen_frame {
        return true;
    }
    r.sleeping.store(1, Ordering::SeqCst);
    if h.write_frame.load(Ordering::SeqCst) > seen_frame {
        r.sleeping.store(0, Ordering::SeqCst);
        return true;
    }
    unsafe {
        WaitForSingleObject(ev, timeout_ms);
    }
    r.sleeping.store(0, Ordering::SeqCst);
    h.write_frame.load(Ordering::Acquire) > seen_frame
}

/// The newest packet whose samples end at or before `frame`.
pub fn packet_at(h: &RegionHeader, frame: u64) -> Option<PacketEntry> {
    let head = h.packet_head.load(Ordering::Acquire);
    let mut k = 0u32;
    while k < 64 && k < head {
        let e = h.packet(head - 1 - k);
        if e.end_frame <= frame {
            return Some(e);
        }
        k += 1;
    }
    None
}

pub fn record_consumed(h: &RegionHeader, idx: i32, e: ConsumeEntry) {
    let log = &h.consume[idx as usize];
    let head = log.head.load(Ordering::Relaxed);
    unsafe {
        std::ptr::write_volatile(
            (log.e.get() as *mut ConsumeEntry).add((head & (CONSUME_LOG_SIZE - 1)) as usize),
            e,
        );
    }
    log.head.store(head.wrapping_add(1), Ordering::Release);
}
