//! Writer side of the shared-memory sections: DS created here, MF opened once the source made it.

use gpu::hw::Device;
use camera_ipc::{self as ipc, names, qpc};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::*;
use windows::core::PCWSTR;

pub static LIVE_VIEWS: AtomicU64 = AtomicU64::new(0);

pub struct Region {
    pub label: &'static str,
    pub is_mf: bool,
    section: AtomicIsize,
    base: AtomicPtr<u8>,
    pub ready: AtomicBool,
    pub registered: AtomicBool,
    register_tried: AtomicBool,
    /// Held while pinning the slots (mapper, run loop or management thread).
    reg_lock: Mutex<()>,
    pub registered_bytes: AtomicUsize,
    events: [AtomicIsize; ipc::MAX_READERS as usize],
    pub any_reader: AtomicBool,
}

impl Region {
    fn new(label: &'static str, is_mf: bool) -> Self {
        Region {
            label,
            is_mf,
            section: AtomicIsize::new(0),
            base: AtomicPtr::new(std::ptr::null_mut()),
            ready: AtomicBool::new(false),
            registered: AtomicBool::new(false),
            register_tried: AtomicBool::new(false),
            reg_lock: Mutex::new(()),
            registered_bytes: AtomicUsize::new(0),
            events: Default::default(),
            any_reader: AtomicBool::new(false),
        }
    }

    #[inline]
    pub fn base(&self) -> *mut u8 {
        self.base.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn hdr(&self) -> Option<&ipc::RegionHeader> {
        let b = self.base();
        if b.is_null() {
            None
        } else {
            Some(unsafe { ipc::header(b) })
        }
    }

    /// Before the DMA is queued, so readers and their copy helpers are running when it lands.
    #[inline]
    pub fn wake_ahead(&self) {
        let Some(h) = self.hdr() else { return };
        for (i, r) in h.readers.iter().enumerate() {
            if r.in_use.load(Ordering::Relaxed) != 0 {
                let e = self.events[i].load(Ordering::Relaxed);
                if e != 0 {
                    unsafe {
                        let _ = SetEvent(HANDLE(e as *mut c_void));
                    }
                }
            }
        }
    }

    /// A reader that claimed a slot and beat within 2 s, read live: the management loop's
    /// `any_reader` lags up to 100 ms, which a consumer opening the camera would wait out.
    #[inline]
    pub fn has_live_reader(&self) -> bool {
        let Some(h) = self.hdr() else { return false };
        let now = qpc::now();
        let max = qpc::us_to_ticks(2e6) as u64;
        h.readers.iter().any(|rd| {
            rd.in_use.load(Ordering::Acquire) != 0
                && now.wrapping_sub(rd.heartbeat_qpc.load(Ordering::Relaxed)) < max
        })
    }

    /// Opens reader `i`'s wake event unless one is open; the handle, 0 if it does not exist yet.
    fn open_event(&self, i: usize, kind: u32) -> isize {
        let cur = self.events[i].load(Ordering::Relaxed);
        if cur != 0 {
            return cur;
        }
        // a DirectShow reader in the MF section has a Local\ event
        let n = if self.is_mf && kind == ipc::KIND_DIRECTSHOW {
            names::ds_shared_event(i as u32)
        } else if self.is_mf {
            names::mf_event(i as u32)
        } else {
            names::ds_event(i as u32)
        };
        let wn = wide(&n);
        let Ok(e) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wn.as_ptr())) }) else {
            return 0;
        };
        // the mapper and the management loop may both open it: one handle stays
        match self.events[i].compare_exchange(0, e.0 as isize, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => e.0 as isize,
            Err(won) => {
                unsafe {
                    let _ = CloseHandle(e);
                }
                won
            }
        }
    }

    /// After the publish: only readers still blocked (they missed the wake-ahead). A reader that
    /// joined since the management loop last ran gets its event opened here, so its first frame
    /// is not left to its 50 ms wait timeout.
    #[inline]
    pub fn signal_sleepers(&self) {
        let Some(h) = self.hdr() else { return };
        for (i, r) in h.readers.iter().enumerate() {
            if r.in_use.load(Ordering::Relaxed) != 0 && r.sleeping.load(Ordering::SeqCst) != 0 {
                let mut e = self.events[i].load(Ordering::Relaxed);
                if e == 0 {
                    e = self.open_event(i, r.kind.load(Ordering::Relaxed));
                }
                if e != 0 {
                    unsafe {
                        let _ = SetEvent(HANDLE(e as *mut c_void));
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Format {
    w: u32,
    h: u32,
    fps_num: u32,
    fps_den: u32,
}

pub struct Publisher {
    ds: Region,
    mf: Region,
    want_ds: bool,
    want_mf: bool,
    shared_slot: bool,
    ds_zero_copy: bool,
    reader_spin_us: u32,
    thread: Mutex<Option<JoinHandle<()>>>,
    stop: AtomicBool,
    stopped: AtomicBool,
    /// The decode device the slots are page-locked in.
    dev: std::sync::OnceLock<std::sync::Arc<dyn Device>>,
    try_register: AtomicBool,
    host_register_works: AtomicBool,
    register_report: Mutex<String>,
    fmt: Mutex<Format>,
    have_format: AtomicBool,
    pub last_mgmt_qpc: AtomicU64,
    panicked: AtomicBool,
    /// Event handles of reader slots that were freed, closed at stop.
    retired: Mutex<Vec<isize>>,
    mf_gpu_luid: AtomicU64,
}

fn wide(s: &str) -> Vec<u16> {
    names::wide(s)
}

impl Publisher {
    pub fn new(ds: bool, mf: bool, reader_spin_us: u32) -> Self {
        Self::with_features(ds, mf, reader_spin_us, false, false)
    }

    pub fn with_features(
        ds: bool,
        mf: bool,
        reader_spin_us: u32,
        shared_slot: bool,
        ds_zero_copy: bool,
    ) -> Self {
        Publisher {
            ds: Region::new("DirectShow", false),
            mf: Region::new("MediaFoundation", true),
            want_ds: ds,
            want_mf: mf,
            shared_slot,
            ds_zero_copy,
            reader_spin_us,
            thread: Mutex::new(None),
            stop: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            dev: std::sync::OnceLock::new(),
            try_register: AtomicBool::new(true),
            host_register_works: AtomicBool::new(false),
            register_report: Mutex::new(String::new()),
            fmt: Mutex::new(Format::default()),
            have_format: AtomicBool::new(false),
            last_mgmt_qpc: AtomicU64::new(0),
            panicked: AtomicBool::new(false),
            retired: Mutex::new(Vec::new()),
            mf_gpu_luid: AtomicU64::new(0),
        }
    }

    pub fn set_mf_gpu(&self, luid: u64) {
        self.mf_gpu_luid.store(luid, Ordering::SeqCst);
    }

    pub fn ds(&self) -> &Region {
        &self.ds
    }
    pub fn mf(&self) -> &Region {
        &self.mf
    }
    pub fn panicked(&self) -> bool {
        self.panicked.load(Ordering::SeqCst)
    }

    pub fn host_register_works(&self) -> bool {
        self.host_register_works.load(Ordering::Relaxed)
    }

    fn features(&self) -> u32 {
        let mut f = 0;
        if self.shared_slot && self.want_mf && self.mf.ready.load(Ordering::Acquire) {
            f |= ipc::FEATURE_SHARED_SLOT;
        }
        if self.ds_zero_copy {
            f |= ipc::FEATURE_DS_ZERO_COPY;
        }
        if self.mf_gpu_luid.load(Ordering::Relaxed) != 0 && self.mf.ready.load(Ordering::Acquire) {
            f |= ipc::FEATURE_MF_GPU;
        }
        f
    }

    fn write_features(&self) {
        let f = self.features();
        if let Some(h) = self.ds.hdr() {
            h.features
                .store(f & !ipc::FEATURE_MF_GPU, Ordering::Release);
        }
        if let Some(h) = self.mf.hdr() {
            h.features.store(f, Ordering::Release);
        }
    }

    pub fn init(&self) -> Result<String, String> {
        if !self.want_ds {
            return Ok(String::new());
        }
        let name = names::ds_section();
        let wname = wide(&name);
        unsafe {
            let s = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE | SEC_COMMIT,
                (ipc::REGION_BYTES >> 32) as u32,
                ipc::REGION_BYTES as u32,
                PCWSTR(wname.as_ptr()),
            );
            let err = GetLastError();
            let s = s.map_err(|_| format!("CreateFileMapping({name}) failed: {}", err.0))?;
            let v = MapViewOfFile(s, FILE_MAP_ALL_ACCESS, 0, 0, 0);
            if v.Value.is_null() {
                let e = GetLastError().0;
                let _ = CloseHandle(s);
                return Err(format!("MapViewOfFile(DS) failed: {e}"));
            }
            let b = v.Value as *mut u8;
            if err == ERROR_ALREADY_EXISTS && ipc::valid_region(b) {
                // a consumer kept the section alive across a restart: keep its reader claims
                let h = ipc::header(b);
                h.latest.store(u32::MAX, Ordering::SeqCst);
                h.creator_pid
                    .store(GetCurrentProcessId(), Ordering::Relaxed);
            } else {
                ipc::init_region(b);
            }
            ipc::pretouch(b, ipc::REGION_HEADER_BYTES as u64); // payload pages: pinned on first use
            self.ds.section.store(s.0 as isize, Ordering::Relaxed);
            self.ds.base.store(b, Ordering::Release);
            LIVE_VIEWS.fetch_add(1, Ordering::SeqCst);
            let h = ipc::header(b);
            h.reader_spin_us
                .store(self.reader_spin_us, Ordering::Relaxed);
            h.features
                .store(self.features() & !ipc::FEATURE_MF_GPU, Ordering::Release);
            h.writer_alive.store(1, Ordering::Relaxed);
            for i in 0..ipc::MAX_READERS {
                let en = wide(&names::ds_event(i));
                if let Ok(e) = CreateEventW(None, false, false, PCWSTR(en.as_ptr())) {
                    self.ds.events[i as usize].store(e.0 as isize, Ordering::Relaxed);
                }
            }
        }
        Ok(format!(
            "DS section {name} {} MB reserved (only the bytes a frame uses are ever resident)",
            ipc::REGION_BYTES >> 20
        ))
    }

    pub fn start(self: &std::sync::Arc<Self>) {
        self.stop.store(false, Ordering::SeqCst);
        let me = self.clone();
        let t = std::thread::Builder::new()
            .name("cf-publisher".into())
            .spawn(move || {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.mgmt_loop()))
                    .is_err()
                {
                    me.panicked.store(true, Ordering::SeqCst);
                }
            })
            .ok();
        *self.thread.lock().unwrap() = t;
    }

    pub fn attach_device(&self, dev: Option<std::sync::Arc<dyn Device>>, try_register: bool) {
        if let Some(d) = dev {
            let _ = self.dev.set(d);
        }
        self.try_register.store(try_register, Ordering::Relaxed);
        if !self.ds.base().is_null() {
            self.ds.ready.store(true, Ordering::Release);
        }
    }

    /// Context current: pins the first `bytes` of each slot, tried once per region; a later
    /// frame larger than what was pinned pins again with its size. The mapper calls it per frame
    /// (atomics only once done); `preregister` calls it ahead of the first frame.
    pub fn ensure_registered(&self, r: &Region, bytes: usize) {
        let len = (bytes + ipc::PAGE as usize - 1) & !(ipc::PAGE as usize - 1);
        let settled = |r: &Region| {
            r.register_tried.load(Ordering::Acquire)
                && (!r.registered.load(Ordering::Acquire) || len <= r.registered_bytes.load(Ordering::Relaxed))
        };
        if settled(r) || r.base().is_null() {
            return;
        }
        // the mapper waits here while another thread is pinning this region
        let _g = r.reg_lock.lock().unwrap_or_else(|e| e.into_inner());
        if settled(r) {
            return;
        }
        let Some(dev) = self.dev.get() else { return };
        if !self.try_register.load(Ordering::Relaxed) {
            r.register_tried.store(true, Ordering::Release);
            self.register_report.lock().unwrap().push_str(&format!(
                "{}: host registration disabled (--no-host-register); staging path. ",
                r.label
            ));
            return;
        }
        let t0 = qpc::now();
        let slots: Vec<*mut u8> = (0..ipc::SLOT_COUNT)
            .map(|i| unsafe { ipc::slot_payload(r.base(), i) })
            .collect();
        if r.registered.load(Ordering::Acquire) {
            // too small for this frame: the mapper is the only DMA writer and holds no slot now
            r.registered.store(false, Ordering::Release);
            unsafe { dev.unregister_host(&slots) };
        }
        let res = dev.register_host(&slots, len);
        let ms = qpc::ticks_to_us((qpc::now() - t0) as i64) / 1000.0;
        let b = if res.ok() {
            r.registered_bytes.store(len, Ordering::Relaxed);
            r.registered.store(true, Ordering::Release);
            self.host_register_works.store(true, Ordering::Relaxed);
            format!(
                "{}: page-locking the file-mapping view OK ({} slots x {:.1} MB, {:.1} ms): DMA lands directly in the IPC slot. ",
                r.label,
                ipc::SLOT_COUNT,
                len as f64 / 1048576.0,
                ms
            )
        } else {
            format!(
                "{}: page-locking the file-mapping view FAILED: {}; using pinned staging + memcpy. ",
                r.label,
                dev.error_text(res)
            )
        };
        r.register_tried.store(true, Ordering::Release);
        self.register_report.lock().unwrap().push_str(&b);
        info!("  {b}");
    }

    /// Pins a region's slots for a `w` x `h` stream before its first frame (5 to 18 ms that would
    /// otherwise delay that frame). The decoder's pitch is not known yet: rounded up to 1 KB,
    /// which covers NVDEC's; a larger one pins again on the first frame.
    pub fn preregister(&self, r: &Region, w: u32, h: u32) {
        if w == 0 || h == 0 || r.base().is_null() {
            return;
        }
        let Some(dev) = self.dev.get() else { return };
        let pitch = (w as usize + 1023) & !1023;
        let bytes = pitch * h as usize * 3 / 2;
        if bytes > ipc::PAYLOAD_CAPACITY as usize {
            return;
        }
        let _cur = dev.enter();
        self.ensure_registered(r, bytes);
    }

    fn write_format(&self, r: &Region) {
        let Some(h) = r.hdr() else { return };
        if !self.have_format.load(Ordering::SeqCst) {
            return;
        }
        let f = *self.fmt.lock().unwrap();
        h.width.store(f.w, Ordering::Relaxed);
        h.height.store(f.h, Ordering::Relaxed);
        h.fps_num.store(f.fps_num, Ordering::Relaxed);
        h.fps_den.store(f.fps_den, Ordering::Relaxed);
        h.format_seq.fetch_add(1, Ordering::Release);
    }

    pub fn set_format(&self, w: u32, h: u32, fps_num: u32, fps_den: u32) {
        *self.fmt.lock().unwrap() = Format {
            w,
            h,
            fps_num,
            fps_den,
        };
        self.have_format.store(true, Ordering::SeqCst);
        self.write_format(&self.ds);
        if !self.mf.base().is_null() {
            self.write_format(&self.mf);
        }
    }

    fn open_mf(&self) -> bool {
        let name = names::mf_section();
        let wname = wide(&name);
        unsafe {
            let Ok(s) = OpenFileMappingW(
                (FILE_MAP_READ | FILE_MAP_WRITE).0,
                false,
                PCWSTR(wname.as_ptr()),
            ) else {
                return false;
            };
            let v = MapViewOfFile(s, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0);
            if v.Value.is_null() || !ipc::valid_region(v.Value as *const u8) {
                if !v.Value.is_null() {
                    let _ = UnmapViewOfFile(v);
                }
                let _ = CloseHandle(s);
                warn!(
                    "Global MF section exists but has an unexpected layout (stale camerafy_mf.dll in the Frame Server?)"
                );
                return false;
            }
            let b = v.Value as *mut u8;
            ipc::pretouch(b, ipc::REGION_HEADER_BYTES as u64);
            self.mf.section.store(s.0 as isize, Ordering::Relaxed);
            self.mf.base.store(b, Ordering::Release);
            LIVE_VIEWS.fetch_add(1, Ordering::SeqCst);
            let h = ipc::header(b);
            h.reader_spin_us
                .store(self.reader_spin_us, Ordering::Relaxed);
            h.writer_alive.store(1, Ordering::Relaxed);
            let luid = self.mf_gpu_luid.load(Ordering::Relaxed);
            if luid == 0 {
                ipc::gpu_block(b).writer_magic.store(0, Ordering::Release);
            } else {
                let g = ipc::gpu_block(b);
                g.writer_luid[0].store(luid as u32, Ordering::Relaxed);
                g.writer_luid[1].store((luid >> 32) as u32, Ordering::Relaxed);
                g.writer_magic.store(ipc::GPU_MAGIC, Ordering::Release);
            }
            self.write_format(&self.mf);
            let fname = wide(&names::mf_format_ready());
            if let Ok(fmt) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(fname.as_ptr())) {
                let _ = SetEvent(fmt);
                let _ = CloseHandle(fmt);
            }
            // pinned before the mapper may write here, so the first frame is not held up by it
            if self.have_format.load(Ordering::SeqCst) {
                let f = *self.fmt.lock().unwrap();
                self.preregister(&self.mf, f.w, f.h);
            }
            self.mf.ready.store(true, Ordering::Release);
            self.write_features();
            info!(
                "Opened the media source's {name} (created by pid {})",
                h.creator_pid.load(Ordering::Relaxed)
            );
        }
        true
    }

    fn mgmt_loop(&self) {
        while !self.stop.load(Ordering::SeqCst) {
            if self.want_mf && self.mf.base().is_null() && self.have_format.load(Ordering::SeqCst) {
                self.open_mf();
            }
            for r in [&self.ds, &self.mf] {
                let Some(h) = r.hdr() else { continue };
                ipc::reap_dead_readers(h);
                let now = qpc::now();
                let mut any = false;
                for (i, rd) in h.readers.iter().enumerate() {
                    if rd.in_use.load(Ordering::Acquire) == 0 {
                        if r.is_mf {
                            // the next reader may be of the other kind (other event) and the
                            // mapper may still hold this handle: close it at stop
                            let e = r.events[i].swap(0, Ordering::Relaxed);
                            if e != 0 {
                                self.retired.lock().unwrap().push(e);
                            }
                        }
                        continue;
                    }
                    if now.wrapping_sub(rd.heartbeat_qpc.load(Ordering::Relaxed))
                        < qpc::us_to_ticks(2e6) as u64
                    {
                        any = true;
                    }
                    r.open_event(i, rd.kind.load(Ordering::Relaxed));
                }
                r.any_reader.store(any, Ordering::Relaxed);
                h.writer_heartbeat_qpc.store(now, Ordering::Relaxed);
            }
            self.last_mgmt_qpc.store(qpc::now(), Ordering::Relaxed);
            let ms = if self.want_mf && self.mf.base().is_null() {
                1
            } else {
                100
            };
            // parked, not asleep: `stop` ends the wait at once
            std::thread::park_timeout(std::time::Duration::from_millis(ms));
        }
    }

    /// `release_device` false: a thread is stuck in the device, so the slots stay page-locked.
    pub fn stop(&self, release_device: bool) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.lock().unwrap().take() {
            t.thread().unpark();
            let _ = t.join();
        }
        let dev = self.dev.get();
        for e in self.retired.lock().unwrap().drain(..) {
            unsafe {
                let _ = CloseHandle(HANDLE(e as *mut c_void));
            }
        }
        for r in [&self.ds, &self.mf] {
            r.ready.store(false, Ordering::SeqCst);
            if let Some(h) = r.hdr() {
                h.writer_alive.store(0, Ordering::Relaxed);
                h.features.store(0, Ordering::Release);
                if r.is_mf && self.mf_gpu_luid.load(Ordering::Relaxed) != 0 {
                    unsafe { ipc::gpu_block(r.base()) }
                        .writer_magic
                        .store(0, Ordering::Release);
                }
            }
            if r.registered.load(Ordering::Relaxed)
                && let Some(dev) = dev
                && release_device
            {
                let slots: Vec<*mut u8> = (0..ipc::SLOT_COUNT)
                    .map(|i| unsafe { ipc::slot_payload(r.base(), i) })
                    .collect();
                unsafe { dev.unregister_host(&slots) };
            }
            for e in &r.events {
                let h = e.swap(0, Ordering::Relaxed);
                if h != 0 {
                    unsafe {
                        let _ = CloseHandle(HANDLE(h as *mut c_void));
                    }
                }
            }
            let b = r.base.swap(std::ptr::null_mut(), Ordering::SeqCst);
            if !b.is_null() {
                unsafe {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: b as *mut c_void,
                    });
                }
                LIVE_VIEWS.fetch_sub(1, Ordering::SeqCst);
            }
            let s = r.section.swap(0, Ordering::Relaxed);
            if s != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(s as *mut c_void));
                }
            }
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop(true);
    }
}
