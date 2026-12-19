//! Reader-side frame copies and the parallel copier that splits them across helper threads.

use crate::{SlotGeom, qpc};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;

fn have_avx2() -> bool {
    static F: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::arch::is_x86_feature_detected!("avx2"))
}

/// NV12 slot to the caller's strides, luma rows [r0, r1) (even); rows past the slot are black.
///
/// # Safety
/// `src` holds the payload described by `s`; the destinations hold `dst_h` rows.
#[allow(clippy::too_many_arguments)]
pub unsafe fn copy_nv12_rows(
    src: *const u8,
    s: &SlotGeom,
    dst_y: *mut u8,
    dst_stride_y: u32,
    dst_uv: *mut u8,
    dst_stride_uv: u32,
    dst_w: u32,
    dst_h: u32,
    r0: u32,
    r1: u32,
) {
    use std::ptr::{copy_nonoverlapping as cp, write_bytes};
    let w = s.width.min(dst_w) as usize;
    let hgt = s.height.min(dst_h);
    let sy = src;
    let suv = unsafe { src.add(s.offset_uv as usize) };
    let same = s.stride_y == dst_stride_y && s.stride_uv == dst_stride_uv && w as u32 == dst_w && hgt == dst_h;
    let y_end = r1.min(hgt);
    let (dsy, ssy) = (dst_stride_y as usize, s.stride_y as usize);
    let (dsuv, ssuv) = (dst_stride_uv as usize, s.stride_uv as usize);
    unsafe {
        if same {
            if y_end > r0 {
                cp(sy.add(r0 as usize * ssy), dst_y.add(r0 as usize * dsy), dsy * (y_end - r0) as usize);
            }
        } else {
            for y in r0..y_end {
                cp(sy.add(y as usize * ssy), dst_y.add(y as usize * dsy), w);
            }
        }
        for y in y_end.max(r0)..r1 {
            write_bytes(dst_y.add(y as usize * dsy), 16, dst_w as usize);
        }
        let c0 = r0 / 2;
        let c1 = r1 / 2;
        let c_end = (y_end / 2).max(c0);
        if same {
            if c_end > c0 {
                cp(suv.add(c0 as usize * ssuv), dst_uv.add(c0 as usize * dsuv), dsuv * (c_end - c0) as usize);
            }
        } else {
            for y in c0..c_end {
                cp(suv.add(y as usize * ssuv), dst_uv.add(y as usize * dsuv), w);
            }
        }
        for y in c_end..c1 {
            write_bytes(dst_uv.add(y as usize * dsuv), 128, dst_w as usize);
        }
    }
}

/// # Safety
/// See [`copy_nv12_rows`].
#[allow(clippy::too_many_arguments)]
pub unsafe fn copy_nv12(
    src: *const u8,
    s: &SlotGeom,
    dst_y: *mut u8,
    dst_stride_y: u32,
    dst_uv: *mut u8,
    dst_stride_uv: u32,
    dst_w: u32,
    dst_h: u32,
) {
    unsafe { copy_nv12_rows(src, s, dst_y, dst_stride_y, dst_uv, dst_stride_uv, dst_w, dst_h, 0, dst_h) }
}

#[target_feature(enable = "avx2")]
unsafe fn yuy2_row_avx2(yr: *const u8, uvr: *const u8, d: *mut u8, w: usize) -> usize {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    let mut x = 0usize;
    unsafe {
        while x + 32 <= w {
            let yy = _mm256_loadu_si256(yr.add(x) as *const __m256i);
            let uv = _mm256_loadu_si256(uvr.add(x) as *const __m256i);
            let lo = _mm256_unpacklo_epi8(yy, uv);
            let hi = _mm256_unpackhi_epi8(yy, uv);
            _mm256_storeu_si256(d.add(x * 2) as *mut __m256i, _mm256_permute2x128_si256::<0x20>(lo, hi));
            _mm256_storeu_si256(d.add(x * 2 + 32) as *mut __m256i, _mm256_permute2x128_si256::<0x31>(lo, hi));
            x += 32;
        }
    }
    x
}

/// NV12 to YUY2 (Y0 U Y1 V), chroma line-doubled, rows [r0, r1).
///
/// # Safety
/// `src` must hold the slot payload; `dst` must hold `dst_h` rows of `dst_stride` bytes.
#[allow(clippy::too_many_arguments)]
pub unsafe fn nv12_to_yuy2_rows(
    src: *const u8,
    s: &SlotGeom,
    dst: *mut u8,
    dst_stride: u32,
    dst_w: u32,
    dst_h: u32,
    r0: u32,
    r1: u32,
) {
    let w = (s.width.min(dst_w) & !1) as usize;
    let hgt = s.height.min(dst_h);
    let avx2 = have_avx2();
    unsafe {
        let suv = src.add(s.offset_uv as usize);
        for y in r0..r1 {
            let d = dst.add(y as usize * dst_stride as usize);
            let mut x = 0usize;
            if y < hgt {
                let yr = src.add(y as usize * s.stride_y as usize);
                let uvr = suv.add((y / 2) as usize * s.stride_uv as usize);
                if avx2 {
                    x = yuy2_row_avx2(yr, uvr, d, w);
                }
                while x < w {
                    *d.add(x * 2) = *yr.add(x);
                    *d.add(x * 2 + 1) = *uvr.add(x);
                    *d.add(x * 2 + 2) = *yr.add(x + 1);
                    *d.add(x * 2 + 3) = *uvr.add(x + 1);
                    x += 2;
                }
            }
            while x < dst_w as usize {
                *d.add(x * 2) = 16;
                *d.add(x * 2 + 1) = 128;
                *d.add(x * 2 + 2) = 16;
                *d.add(x * 2 + 3) = 128;
                x += 2;
            }
        }
    }
}

/// # Safety
/// See [`nv12_to_yuy2_rows`].
pub unsafe fn nv12_to_yuy2(src: *const u8, s: &SlotGeom, dst: *mut u8, dst_stride: u32, dst_w: u32, dst_h: u32) {
    unsafe { nv12_to_yuy2_rows(src, s, dst, dst_stride, dst_w, dst_h, 0, dst_h) }
}

/// Black NV12 frame, for "no signal" output before the first publish.
///
/// # Safety
/// The planes must hold `h` (luma) and `h / 2` (chroma) rows of their strides.
pub unsafe fn fill_black_nv12(y: *mut u8, stride_y: u32, uv: *mut u8, stride_uv: u32, w: u32, h: u32) {
    unsafe {
        for r in 0..h {
            std::ptr::write_bytes(y.add(r as usize * stride_y as usize), 16, w as usize);
        }
        for r in 0..h / 2 {
            std::ptr::write_bytes(uv.add(r as usize * stride_uv as usize), 128, w as usize);
        }
    }
}

const MAX_THREADS: u32 = 8;
const CHUNK_ROWS: u32 = 64; // even, so chroma rows split cleanly
const HELPER_SPIN_US: f64 = 3000.0; // awake window after a wake with no job yet

#[derive(Clone, Copy)]
struct Job {
    yuy2: bool,
    src: *const u8,
    s: SlotGeom,
    d0: *mut u8,
    stride0: u32,
    d1: *mut u8,
    stride1: u32,
    w: u32,
    h: u32,
}

impl Job {
    const EMPTY: Job = Job {
        yuy2: false,
        src: std::ptr::null(),
        s: SlotGeom { width: 0, height: 0, stride_y: 0, stride_uv: 0, offset_uv: 0 },
        d0: std::ptr::null_mut(),
        stride0: 0,
        d1: std::ptr::null_mut(),
        stride1: 0,
        w: 0,
        h: 0,
    };

    unsafe fn rows(&self, r0: u32, r1: u32) {
        unsafe {
            if self.yuy2 {
                nv12_to_yuy2_rows(self.src, &self.s, self.d0, self.stride0, self.w, self.h, r0, r1);
            } else {
                copy_nv12_rows(self.src, &self.s, self.d0, self.stride0, self.d1, self.stride1, self.w, self.h, r0, r1);
            }
        }
    }
}

#[repr(align(64))]
struct Padded<T>(T);

struct Shared {
    claim: Padded<AtomicU64>, // (generation << 32) | next chunk
    done: Padded<AtomicU32>,
    wake_seq: Padded<AtomicU64>,
    quit: AtomicBool,
    total: AtomicU32,
    job: UnsafeCell<Job>,
}

// the job is written before `claim` is released and read after an acquire of it; a claimed
// chunk always finishes before `run` returns
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn wake(&self) {
        self.wake_seq.0.fetch_add(1, Ordering::Release);
        unsafe { windows::Win32::System::Threading::WakeByAddressAll(&self.wake_seq.0 as *const _ as *const c_void) };
    }

    fn work(&self, g: u32) {
        loop {
            let s = self.claim.0.load(Ordering::Acquire);
            if (s >> 32) as u32 != g || (s as u32) >= self.total.load(Ordering::Relaxed) {
                return;
            }
            if self.claim.0.compare_exchange_weak(s, s + 1, Ordering::AcqRel, Ordering::Relaxed).is_err() {
                continue;
            }
            let job = unsafe { &*self.job.get() };
            let r0 = s as u32 * CHUNK_ROWS;
            let r1 = (r0 + CHUNK_ROWS).min(job.h);
            unsafe { job.rows(r0, r1) };
            self.done.0.fetch_add(1, Ordering::Release);
        }
    }

    fn helper(&self) {
        let mut last_g = (self.claim.0.load(Ordering::Acquire) >> 32) as u32;
        while !self.quit.load(Ordering::Relaxed) {
            let deadline = qpc::now() + qpc::us_to_ticks(HELPER_SPIN_US) as u64;
            let mut n = 0u32;
            while !self.quit.load(Ordering::Relaxed) {
                let g = (self.claim.0.load(Ordering::Acquire) >> 32) as u32;
                if g != last_g {
                    self.work(g);
                    last_g = g;
                    break; // the next frame is ~16 ms away: sleep
                }
                n = n.wrapping_add(1);
                if n & 255 == 0 && qpc::now() > deadline {
                    break;
                }
                std::hint::spin_loop();
            }
            let w = self.wake_seq.0.load(Ordering::Acquire);
            if (self.claim.0.load(Ordering::Acquire) >> 32) as u32 != last_g {
                continue;
            }
            if self.quit.load(Ordering::Relaxed) {
                break;
            }
            let expect = w;
            unsafe {
                let _ = windows::Win32::System::Threading::WaitOnAddress(
                    &self.wake_seq.0 as *const _ as *const c_void,
                    &expect as *const u64 as *const c_void,
                    8,
                    Some(u32::MAX),
                );
            }
        }
    }
}

/// Splits frame copies across helper threads; `CAMERAFY_COPY_THREADS` overrides the count.
pub struct ParallelCopier {
    n: u32,
    gen_: u32,
    sh: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Default for ParallelCopier {
    fn default() -> Self {
        Self::new()
    }
}

impl ParallelCopier {
    pub fn new() -> Self {
        ParallelCopier {
            n: 1,
            gen_: 0,
            sh: Arc::new(Shared {
                claim: Padded(AtomicU64::new(0)),
                done: Padded(AtomicU32::new(0)),
                wake_seq: Padded(AtomicU64::new(0)),
                quit: AtomicBool::new(false),
                total: AtomicU32::new(0),
                job: UnsafeCell::new(Job::EMPTY),
            }),
            threads: Vec::new(),
        }
    }

    /// `threads == 0`: automatic, min(6, logical processors / 3).
    pub fn start(&mut self, mut threads: u32) {
        self.stop();
        if threads == 0 {
            let mut si = Default::default();
            unsafe { windows::Win32::System::SystemInformation::GetSystemInfo(&mut si) };
            threads = (si.dwNumberOfProcessors / 3).min(6);
        }
        if let Ok(v) = std::env::var("CAMERAFY_COPY_THREADS")
            && v.len() < 16
        {
            threads = v.trim().parse::<i64>().unwrap_or(0).clamp(0, u32::MAX as i64) as u32;
        }
        let threads = threads.clamp(1, MAX_THREADS);
        // a fresh shared block, so a stopped helper never sees the new generation
        self.sh = Arc::new(Shared {
            claim: Padded(AtomicU64::new(0)),
            done: Padded(AtomicU32::new(0)),
            wake_seq: Padded(AtomicU64::new(0)),
            quit: AtomicBool::new(false),
            total: AtomicU32::new(0),
            job: UnsafeCell::new(Job::EMPTY),
        });
        self.gen_ = 0;
        self.n = 1;
        for _ in 1..threads {
            let sh = self.sh.clone();
            match std::thread::Builder::new().name("cf-copy".into()).spawn(move || {
                crate::raise_camera_thread();
                sh.helper();
            }) {
                Ok(t) => {
                    self.threads.push(t);
                    self.n += 1;
                }
                Err(_) => break,
            }
        }
    }

    pub fn stop(&mut self) {
        self.sh.quit.store(true, Ordering::Relaxed);
        self.sh.wake();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.n = 1;
    }

    pub fn threads(&self) -> u32 {
        self.n
    }

    #[inline]
    pub fn prepare(&self) {
        if self.n > 1 {
            self.sh.wake();
        }
    }

    /// # Safety
    /// See [`copy_nv12_rows`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn copy_nv12(
        &mut self,
        src: *const u8,
        s: &SlotGeom,
        dst_y: *mut u8,
        dst_stride_y: u32,
        dst_uv: *mut u8,
        dst_stride_uv: u32,
        dst_w: u32,
        dst_h: u32,
    ) {
        let j = Job { yuy2: false, src, s: *s, d0: dst_y, stride0: dst_stride_y, d1: dst_uv, stride1: dst_stride_uv, w: dst_w, h: dst_h };
        unsafe { self.run(j) }
    }

    /// # Safety
    /// See [`nv12_to_yuy2_rows`].
    pub unsafe fn nv12_to_yuy2(&mut self, src: *const u8, s: &SlotGeom, dst: *mut u8, dst_stride: u32, dst_w: u32, dst_h: u32) {
        let j = Job { yuy2: true, src, s: *s, d0: dst, stride0: dst_stride, d1: std::ptr::null_mut(), stride1: 0, w: dst_w, h: dst_h };
        unsafe { self.run(j) }
    }

    unsafe fn run(&mut self, j: Job) {
        if self.n == 1 {
            unsafe { j.rows(0, j.h) };
            return;
        }
        let sh = &*self.sh;
        let total = j.h.div_ceil(CHUNK_ROWS);
        unsafe { *sh.job.get() = j };
        sh.total.store(total, Ordering::Relaxed);
        sh.done.0.store(0, Ordering::Relaxed);
        self.gen_ = self.gen_.wrapping_add(1);
        let g = self.gen_;
        sh.claim.0.store((g as u64) << 32, Ordering::Release);
        sh.wake();
        sh.work(g);
        while sh.done.0.load(Ordering::Acquire) < total {
            std::hint::spin_loop();
        }
    }
}

impl Drop for ParallelCopier {
    fn drop(&mut self) {
        self.stop();
    }
}
