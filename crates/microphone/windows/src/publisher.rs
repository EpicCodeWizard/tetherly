//! Writer side of the shared-memory audio ring (ipc.rs).

use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId, SetEvent};
use windows::core::PCWSTR;

use crate::console::wide;
use crate::ipc::{self, PacketEntry, RegionHeader};
use crate::qpc::qpc_per_ms;

pub struct Publisher {
    section: HANDLE,
    base: *mut u8,
    ring: *mut f32,
    events: [HANDLE; ipc::MAX_READERS as usize],
    /// faults the ring's pages in beside the start (joined before the view is unmapped)
    prefault: Option<std::thread::JoinHandle<()>>,
}

// one thread calls write(); the rest touches atomics only
unsafe impl Send for Publisher {}
unsafe impl Sync for Publisher {}

impl Publisher {
    pub fn create() -> Result<Self, String> {
        // a test copy (TETHERLY_INSTANCE) gets its own section: it registers no device
        let name = wide(&tetherly_windows::instance::name(ipc::SECTION_NAME));
        let section = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                (ipc::SECTION_BYTES as u64 >> 32) as u32,
                ipc::SECTION_BYTES as u32,
                PCWSTR(name.as_ptr()),
            )
        };
        let section = match section {
            Ok(h) => h,
            Err(e) => {
                return Err(format!(
                    "CreateFileMapping(Local\\ContinuityMicrophone.DS.v1) failed: {}",
                    e.code().0 as u32 & 0xFFFF
                ));
            }
        };
        let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let view = unsafe { MapViewOfFile(section, FILE_MAP_ALL_ACCESS, 0, 0, 0) };
        if view.Value.is_null() {
            let e = unsafe { GetLastError() };
            unsafe {
                let _ = CloseHandle(section);
            }
            return Err(format!("MapViewOfFile failed: {}", e.0));
        }
        let base = view.Value as *mut u8;
        let mut p = Publisher {
            section,
            base,
            ring: unsafe { base.add(ipc::HEADER_BYTES) as *mut f32 },
            events: [HANDLE::default(); 8],
            prefault: None,
        };
        // keep the reader slots of a section an app held open, so it re-attaches unnoticed
        if !existed || !unsafe { ipc::valid_region(base) } {
            unsafe { std::ptr::write_bytes(base, 0, ipc::HEADER_BYTES) };
            let h = p.header();
            h.magic.store(ipc::MAGIC, Ordering::Relaxed);
            h.version.store(ipc::VERSION, Ordering::Relaxed);
            h.header_bytes
                .store(ipc::HEADER_BYTES as u32, Ordering::Relaxed);
            h.ring_frames.store(ipc::RING_FRAMES, Ordering::Relaxed);
        }
        // so the first packets never fault pages in: touched on another thread, because zeroing
        // the 2 MB inline cost the start about 1.5 ms. Reads only, so a packet the receive thread
        // writes meanwhile is never overwritten; a read maps the section's page for good.
        let ring = p.ring as usize;
        p.prefault = std::thread::Builder::new()
            .name("microphone ring prefault".into())
            .spawn(move || {
                for off in (0..ipc::RING_BYTES).step_by(4096) {
                    unsafe { std::ptr::read_volatile((ring + off) as *const u8) };
                }
            })
            .ok();
        p.header()
            .writer_pid
            .store(unsafe { GetCurrentProcessId() }, Ordering::SeqCst);
        for i in 0..ipc::MAX_READERS {
            let n = wide(&tetherly_windows::instance::name(&ipc::event_name(i)));
            p.events[i as usize] =
                unsafe { CreateEventW(None, false, false, PCWSTR(n.as_ptr())).unwrap_or_default() };
        }
        p.heartbeat();
        Ok(p)
    }

    pub fn header(&self) -> &RegionHeader {
        unsafe { &*(self.base as *const RegionHeader) }
    }

    pub fn ring_ptr(&self) -> *const f32 {
        self.ring
    }

    pub fn close(&mut self) {
        if self.base.is_null() {
            return;
        }
        if let Some(t) = self.prefault.take() {
            let _ = t.join();
        }
        let h = self.header();
        h.streaming.store(0, Ordering::SeqCst);
        h.writer_pid.store(0, Ordering::SeqCst);
        h.writer_heartbeat_qpc.store(0, Ordering::SeqCst);
        unsafe {
            for e in &mut self.events {
                if !e.is_invalid() {
                    let _ = CloseHandle(*e);
                }
                *e = HANDLE::default();
            }
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.base as *mut _,
            });
            let _ = CloseHandle(self.section);
        }
        self.base = std::ptr::null_mut();
    }

    /// Readers re-sync to the write position when format_seq changes.
    pub fn set_format(&self, sample_rate: u32, channels: u32) {
        let h = self.header();
        if h.sample_rate.load(Ordering::Relaxed) == sample_rate
            && h.channels.load(Ordering::Relaxed) == channels
            && h.format_seq.load(Ordering::SeqCst) != 0
        {
            return;
        }
        h.sample_rate.store(sample_rate, Ordering::Relaxed);
        h.channels.store(channels, Ordering::Relaxed);
        h.format_start_frame
            .store(h.write_frame.load(Ordering::Relaxed), Ordering::Relaxed);
        h.format_seq.fetch_add(1, Ordering::Release);
    }

    pub fn set_name(&self, utf8: &str) {
        let h = self.header();
        let b = utf8.as_bytes();
        let n = b.len().min(255);
        let mut buf = [0u8; 256];
        buf[..n].copy_from_slice(&b[..n]);
        unsafe { std::ptr::write_volatile(h.device_name.get(), buf) };
    }

    pub fn set_reader_policy(&self, catch_up_frames: u32, deliver_frames: u32) {
        let h = self.header();
        h.catch_up_frames.store(catch_up_frames, Ordering::Relaxed);
        h.deliver_frames.store(
            if deliver_frames != 0 {
                deliver_frames
            } else {
                1
            },
            Ordering::Relaxed,
        );
    }

    pub fn set_streaming(&self, on: bool) {
        self.header().streaming.store(on as u32, Ordering::Release);
    }

    pub fn heartbeat(&self) {
        self.header()
            .writer_heartbeat_qpc
            .store(ipc::now_qpc(), Ordering::Release);
    }

    /// Returns the publish QPC. Only one thread may call this.
    pub fn write(&self, frames: &[f32], n: u32, seq: u32, recv_qpc: u64, capture_qpc: i64) -> u64 {
        let h = self.header();
        let ch = h.channels.load(Ordering::Relaxed) as usize;
        let mut w = h.write_frame.load(Ordering::Relaxed);
        let mut done = 0u32;
        while done < n {
            let at = (w & (ipc::RING_FRAMES as u64 - 1)) as u32;
            let chunk = (n - done).min(ipc::RING_FRAMES - at);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    frames.as_ptr().add(done as usize * ch),
                    self.ring.add(at as usize * ch),
                    chunk as usize * ch,
                );
            }
            done += chunk;
            w += chunk as u64;
        }
        h.write_frame.store(w, Ordering::SeqCst);
        let published = ipc::now_qpc();
        let ph = h.packet_head.load(Ordering::Relaxed);
        h.set_packet(
            ph,
            PacketEntry {
                end_frame: w,
                published_qpc: published,
                recv_qpc,
                capture_qpc,
                frames: n,
                seq,
            },
        );
        h.packet_head.store(ph.wrapping_add(1), Ordering::Release);
        // the SeqCst store above pairs with the reader's sleeping flag: no missed wake-up
        for i in 0..ipc::MAX_READERS as usize {
            let r = &h.readers[i];
            if r.claimed.load(Ordering::Relaxed) != 0
                && r.sleeping.load(Ordering::SeqCst) != 0
                && !self.events[i].is_invalid()
            {
                unsafe {
                    let _ = SetEvent(self.events[i]);
                }
            }
        }
        published
    }

    pub fn channels(&self) -> u32 {
        self.header().channels.load(Ordering::Relaxed)
    }

    pub fn sample_rate(&self) -> u32 {
        self.header().sample_rate.load(Ordering::Relaxed)
    }

    /// Apps that have the microphone open.
    pub fn live_readers(&self) -> i32 {
        let now = ipc::now_qpc();
        let stale = ipc::READER_TIMEOUT_MS * qpc_per_ms();
        self.header()
            .readers
            .iter()
            .filter(|r| {
                r.claimed.load(Ordering::SeqCst) != 0
                    && now.wrapping_sub(r.heartbeat_qpc.load(Ordering::SeqCst)) < stale
            })
            .count() as i32
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.close();
    }
}

impl microphone_ios::ingest::Sink for Publisher {
    #[inline]
    fn set_format(&self, sample_rate: u32, channels: u32) {
        Publisher::set_format(self, sample_rate, channels)
    }
    #[inline]
    fn set_streaming(&self, on: bool) {
        Publisher::set_streaming(self, on)
    }
    #[inline]
    fn write(&self, frames: &[f32], n: u32, seq: u32, recv_qpc: u64, capture_qpc: i64) -> u64 {
        Publisher::write(self, frames, n, seq, recv_qpc, capture_qpc)
    }
}
