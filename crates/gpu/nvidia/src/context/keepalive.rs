//! The one GPU keepalive. Runs on the owner thread in steps of at most about 5 ms, so a change
//! of users or the last reference going away is seen promptly.

use crate::cuda::{self, *};
use super::{KeepaliveMode, Slot, UserShared};
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CreateEventW, WaitForSingleObject, WaitOnAddress, WakeByAddressSingle,
};

pub const IDLE_PTX: &str = concat!(include_str!("../../kernels/cf_idle.ptx"), "\0");
pub const IDLE_YIELD_PTX: &str = concat!(include_str!("../../kernels/cf_idle_yield.ptx"), "\0");

const KERNEL_NS: u64 = 50_000_000;
const KERNEL_SLEEP_NS: u32 = 100_000;
const YIELD_SLEEP_NS: u32 = 8_000;
const MEMSET_BYTES: usize = 32 << 20;

pub(crate) fn wake(flag: *mut u32) {
    unsafe { WakeByAddressSingle(flag as *const c_void) };
}

pub(crate) fn lower_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn load_kernel(ptx: &str, name: &std::ffi::CStr) -> Result<(CUmodule, CUfunction), String> {
    let a = cuda::api();
    let mut m: CUmodule = std::ptr::null_mut();
    let mut f: CUfunction = std::ptr::null_mut();
    unsafe {
        let r = (a.cuModuleLoadData)(&mut m, ptx.as_ptr() as *const c_void);
        if r != CUDA_SUCCESS {
            return Err(error_name(r));
        }
        let r = (a.cuModuleGetFunction)(&mut f, m, name.as_ptr());
        if r != CUDA_SUCCESS {
            (a.cuModuleUnload)(m);
            return Err(error_name(r));
        }
    }
    Ok((m, f))
}

pub(crate) struct Ka {
    m_idle: CUmodule,
    f_idle: CUfunction,
    m_yield: CUmodule,
    f_yield: CUfunction,
    flag: *mut u32,
    flag_dev: CUdeviceptr,
    /// Same pinned page as `flag`, 64 bytes on; set only while a user quiesces.
    abort: *mut u32,
    abort_dev: CUdeviceptr,
    stream: CUstream,
    /// Kernel mode: two launches kept queued.
    ev: [CUevent; 2],
    queued: [bool; 2],
    next: usize,
    ev_y: CUevent,
    y_running: bool,
    ev_m: CUevent,
    m_running: bool,
    dbuf: CUdeviceptr,
    dbuf2: CUdeviceptr,
    hbuf: *mut c_void,
    memset_failed: bool,
    mv: u8,
    done_event: HANDLE,
    running: Option<KeepaliveMode>,
    report: String,
}

impl Ka {
    pub(crate) fn setup(slot: &Slot) -> Ka {
        let a = cuda::api();
        let n = std::ptr::null_mut();
        let mut k = Ka {
            m_idle: n,
            f_idle: n,
            m_yield: n,
            f_yield: n,
            flag: n as *mut u32,
            flag_dev: 0,
            abort: n as *mut u32,
            abort_dev: 0,
            stream: n,
            ev: [n; 2],
            queued: [false; 2],
            next: 0,
            ev_y: n,
            y_running: false,
            ev_m: n,
            m_running: false,
            dbuf: 0,
            dbuf2: 0,
            hbuf: n,
            memset_failed: false,
            mv: 0,
            done_event: HANDLE::default(),
            running: None,
            report: String::new(),
        };
        let mut notes = Vec::new();
        match load_kernel(IDLE_PTX, c"cf_idle") {
            Ok((m, f)) => (k.m_idle, k.f_idle) = (m, f),
            Err(e) => notes.push(format!(
                "kernel unavailable ({e}; needs a Volta or newer GPU)"
            )),
        }
        match load_kernel(IDLE_YIELD_PTX, c"cf_idle_yield") {
            Ok((m, f)) => (k.m_yield, k.f_yield) = (m, f),
            Err(e) => notes.push(format!("yield kernel unavailable ({e})")),
        }
        unsafe {
            let (mut least, mut greatest) = (0, 0);
            (a.cuCtxGetStreamPriorityRange)(&mut least, &mut greatest);
            if (a.cuStreamCreateWithPriority)(&mut k.stream, CU_STREAM_NON_BLOCKING, least)
                != CUDA_SUCCESS
            {
                k.stream = n;
                notes.push("no keepalive stream".into());
            }
            for e in k.ev.iter_mut().chain([&mut k.ev_y, &mut k.ev_m]) {
                if (a.cuEventCreate)(e, CU_EVENT_DISABLE_TIMING) != CUDA_SUCCESS {
                    *e = n;
                }
            }
            if !k.f_yield.is_null() {
                let mut h: *mut c_void = n;
                if (a.cuMemHostAlloc)(
                    &mut h,
                    4096,
                    CU_MEMHOSTALLOC_DEVICEMAP | CU_MEMHOSTALLOC_PORTABLE,
                ) == CUDA_SUCCESS
                    && (a.cuMemHostGetDevicePointer)(&mut k.flag_dev, h, 0) == CUDA_SUCCESS
                {
                    k.flag = h as *mut u32;
                    k.abort = (h as *mut u8).add(64) as *mut u32;
                    k.abort_dev = k.flag_dev + 64;
                    k.abort
                        .write_volatile((slot.quiet.load(Ordering::Acquire) != 0) as u32);
                    slot.abort.store(k.abort, Ordering::Release);
                    if slot.quiet.load(Ordering::Acquire) != 0 {
                        k.abort.write_volatile(1);
                    }
                    let busy = slot.inflight.load(Ordering::Acquire) != 0;
                    k.flag.write_volatile(busy as u32);
                    slot.flag.store(k.flag, Ordering::Release);
                    // frame_begin may have run between the load and the store
                    if slot.inflight.load(Ordering::Acquire) != 0 {
                        k.flag.write_volatile(1);
                    }
                } else {
                    if !h.is_null() {
                        (a.cuMemFreeHost)(h);
                    }
                    notes.push(
                        "yield flag unavailable: the yield mode runs as the kernel mode".into(),
                    );
                }
            }
        }
        let modes: Vec<&str> = [
            (!k.f_yield.is_null() && !k.flag.is_null()).then_some("yield"),
            (!k.f_idle.is_null()).then_some("kernel"),
            Some("copy"),
            Some("memset"),
        ]
        .into_iter()
        .flatten()
        .collect();
        k.report = format!(
            "modes {}{}{}",
            modes.join(", "),
            if notes.is_empty() { "" } else { "; " },
            notes.join("; ")
        );
        k
    }

    pub(crate) fn report(&self) -> &str {
        &self.report
    }

    fn yield_ok(&self) -> bool {
        !self.f_yield.is_null()
            && !self.flag.is_null()
            && !self.ev_y.is_null()
            && !self.stream.is_null()
    }

    fn kernel_ok(&self) -> bool {
        (!self.f_idle.is_null() || (!self.f_yield.is_null() && !self.abort.is_null()))
            && !self.ev[0].is_null()
            && !self.ev[1].is_null()
            && !self.stream.is_null()
    }

    fn effective(&self, want: KeepaliveMode) -> Option<KeepaliveMode> {
        let memset = (!self.memset_failed && !self.stream.is_null() && !self.ev_m.is_null())
            .then_some(KeepaliveMode::Memset);
        match want {
            KeepaliveMode::Yield if self.yield_ok() => Some(KeepaliveMode::Yield),
            KeepaliveMode::Yield | KeepaliveMode::Kernel if self.kernel_ok() => {
                Some(KeepaliveMode::Kernel)
            }
            KeepaliveMode::Copy if memset.is_some() => Some(KeepaliveMode::Copy),
            _ => memset,
        }
    }

    fn poll(&mut self) {
        let a = cuda::api();
        unsafe {
            for i in 0..2 {
                if self.queued[i] && (a.cuEventQuery)(self.ev[i]) != CUDA_ERROR_NOT_READY {
                    self.queued[i] = false;
                }
            }
            if self.y_running && (a.cuEventQuery)(self.ev_y) != CUDA_ERROR_NOT_READY {
                self.y_running = false;
            }
            if self.m_running && (a.cuEventQuery)(self.ev_m) != CUDA_ERROR_NOT_READY {
                self.m_running = false;
            }
        }
    }

    fn busy(&self) -> bool {
        self.queued[0] || self.queued[1] || self.y_running || self.m_running
    }

    /// One step. Some(d): nothing to do for up to `d` (the caller waits on the slot's condvar).
    pub(crate) fn step(&mut self, slot: &Slot, users: &[Arc<UserShared>]) -> Option<Duration> {
        self.poll();
        if slot.quiet.load(Ordering::Acquire) != 0 {
            return Some(Duration::from_millis(1)); // a user is tearing down: stay off the GPU
        }
        let now = super::now_ns();
        let want = users.iter().filter(|u| u.active(now)).map(|u| u.mode).min();
        let Some(mode) = want.and_then(|w| self.effective(w)) else {
            // nobody needs the clocks; what is queued ends on its own
            return Some(Duration::from_millis(5));
        };
        if self.running != Some(mode) {
            if self.busy() {
                return Some(Duration::from_millis(1));
            }
            self.running = Some(mode);
        }
        match mode {
            KeepaliveMode::Yield => self.step_yield(slot, users, now),
            KeepaliveMode::Kernel => self.step_kernel(),
            KeepaliveMode::Copy | KeepaliveMode::Memset => {
                self.step_memset(mode == KeepaliveMode::Copy)
            }
        }
    }

    fn step_yield(&mut self, slot: &Slot, users: &[Arc<UserShared>], now: u64) -> Option<Duration> {
        let a = cuda::api();
        // frame in flight: frame_end wakes this address
        let fl = unsafe { self.flag.read_volatile() };
        if fl != 0 || slot.inflight.load(Ordering::Acquire) != 0 {
            unsafe {
                let _ = WaitOnAddress(
                    self.flag as *const c_void,
                    &fl as *const u32 as *const c_void,
                    4,
                    Some(5),
                );
            }
            return None;
        }
        if self.y_running {
            // until it yields or times out; never blocks in the driver
            let z = 0u32;
            unsafe {
                let _ = WaitOnAddress(
                    self.flag as *const c_void,
                    &z as *const u32 as *const c_void,
                    4,
                    Some(2),
                );
            }
            return None;
        }
        // stay behind each user's draw and present (done 0.1 to 1 ms after Present returns)
        for u in users.iter().filter(|u| u.active(now)) {
            if let Some(f) = u.done_fence.get() {
                let v = u.done_value.load(Ordering::Acquire);
                if v != 0 && unsafe { f.0.GetCompletedValue() } < v {
                    if self.done_event.is_invalid() || self.done_event.0.is_null() {
                        self.done_event =
                            unsafe { CreateEventW(None, false, false, None).unwrap_or_default() };
                    }
                    unsafe {
                        let _ = f.0.SetEventOnCompletion(v, self.done_event);
                        WaitForSingleObject(self.done_event, 5);
                    }
                    return None;
                }
            }
        }
        let mut dur = KERNEL_NS;
        let mut sleep = YIELD_SLEEP_NS;
        let mut flag = self.flag_dev;
        let mut args: [*mut c_void; 3] = [
            &mut dur as *mut u64 as *mut c_void,
            &mut sleep as *mut u32 as *mut c_void,
            &mut flag as *mut u64 as *mut c_void,
        ];
        let ok = unsafe {
            (a.cuLaunchKernel)(
                self.f_yield,
                1,
                1,
                1,
                32,
                1,
                1,
                0,
                self.stream,
                args.as_mut_ptr(),
                std::ptr::null_mut(),
            ) == CUDA_SUCCESS
                && (a.cuEventRecord)(self.ev_y, self.stream) == CUDA_SUCCESS
        };
        if ok {
            self.y_running = true;
        } else {
            self.f_yield = std::ptr::null_mut();
            self.running = None;
        }
        None
    }

    fn step_kernel(&mut self) -> Option<Duration> {
        let a = cuda::api();
        let i = self.next;
        if self.queued[i] {
            return Some(Duration::from_millis(5));
        }
        let mut dur = KERNEL_NS;
        let mut sleep = KERNEL_SLEEP_NS;
        let mut flag = self.abort_dev;
        // yield kernel on the abort flag: ignores frames, but quiesce stops it within 100 us
        let f = if !self.f_yield.is_null() && !self.abort.is_null() {
            self.f_yield
        } else {
            self.f_idle
        };
        // cf_idle reads the first two parameters only
        let mut args: [*mut c_void; 3] = [
            &mut dur as *mut u64 as *mut c_void,
            &mut sleep as *mut u32 as *mut c_void,
            &mut flag as *mut u64 as *mut c_void,
        ];
        let ok = unsafe {
            (a.cuLaunchKernel)(
                f,
                1,
                1,
                1,
                32,
                1,
                1,
                0,
                self.stream,
                args.as_mut_ptr(),
                std::ptr::null_mut(),
            ) == CUDA_SUCCESS
                && (a.cuEventRecord)(self.ev[i], self.stream) == CUDA_SUCCESS
        };
        if ok {
            self.queued[i] = true;
            self.next ^= 1;
        } else {
            self.f_idle = std::ptr::null_mut();
            self.running = None;
        }
        None
    }

    fn step_memset(&mut self, copy: bool) -> Option<Duration> {
        let a = cuda::api();
        if self.m_running {
            return Some(Duration::from_millis(1));
        }
        unsafe {
            if self.dbuf == 0
                && ((a.cuMemAlloc)(&mut self.dbuf, MEMSET_BYTES) != CUDA_SUCCESS
                    || (a.cuMemHostAlloc)(&mut self.hbuf, 4096, 0) != CUDA_SUCCESS)
            {
                self.memset_failed = true;
                self.running = None;
                return Some(Duration::from_millis(5));
            }
            if copy
                && self.dbuf2 == 0
                && (a.cuMemAlloc)(&mut self.dbuf2, MEMSET_BYTES) != CUDA_SUCCESS
            {
                self.dbuf2 = 0;
            }
            if copy && self.dbuf2 != 0 {
                (a.cuMemcpyDtoDAsync)(self.dbuf2, self.dbuf, MEMSET_BYTES, self.stream);
            } else {
                (a.cuMemsetD8Async)(self.dbuf, self.mv, MEMSET_BYTES, self.stream);
                self.mv = self.mv.wrapping_add(1);
            }
            (a.cuMemcpyDtoHAsync)(self.hbuf, self.dbuf, 4096, self.stream);
            self.m_running = (a.cuEventRecord)(self.ev_m, self.stream) == CUDA_SUCCESS;
        }
        None
    }

    /// Gives queued work up to 1 s, then frees everything (or leaves it to the context destroy).
    pub(crate) fn teardown(&mut self, slot: &Slot) {
        let a = cuda::api();
        slot.flag.store(std::ptr::null_mut(), Ordering::Release);
        slot.abort.store(std::ptr::null_mut(), Ordering::Release);
        if !self.flag.is_null() {
            unsafe {
                self.flag.write_volatile(1);
                self.abort.write_volatile(1);
            }
        }
        let mut idle = true;
        if !self.stream.is_null() {
            let end = Instant::now() + Duration::from_secs(1);
            while unsafe { (a.cuStreamQuery)(self.stream) } == CUDA_ERROR_NOT_READY {
                if Instant::now() >= end {
                    idle = false;
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        unsafe {
            if !self.done_event.is_invalid() && !self.done_event.0.is_null() {
                let _ = CloseHandle(self.done_event);
            }
            if !idle {
                return;
            }
            for e in self.ev.into_iter().chain([self.ev_y, self.ev_m]) {
                if !e.is_null() {
                    (a.cuEventDestroy)(e);
                }
            }
            if !self.stream.is_null() {
                (a.cuStreamDestroy)(self.stream);
            }
            for m in [self.m_idle, self.m_yield] {
                if !m.is_null() {
                    (a.cuModuleUnload)(m);
                }
            }
            for d in [self.dbuf, self.dbuf2] {
                if d != 0 {
                    (a.cuMemFree)(d);
                }
            }
            if !self.hbuf.is_null() {
                (a.cuMemFreeHost)(self.hbuf);
            }
            if !self.flag.is_null() {
                (a.cuMemFreeHost)(self.flag as *mut c_void);
            }
        }
    }
}
