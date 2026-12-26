//! Mapped NVDEC pictures to host memory (the camera's mapper): a stream, the readback events,
//! pinned staging, the DMA itself, and page-locking the publisher's shared-memory slots so the
//! DMA can write them directly. Also the copy into an imported media-source texture.

use crate::context::{Gpu, Stream, StreamPriority};
use crate::cuda::{self, *};
use crate::interop::Imported;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering::Relaxed};

/// One mapping thread's readback state. Every field is atomic or set once.
#[derive(Default)]
pub struct Readback {
    cu_stream: OnceLock<Stream>,
    stream: AtomicPtr<c_void>,
    ev0: AtomicPtr<c_void>,
    ev1: AtomicPtr<c_void>,
    ev_done: AtomicPtr<c_void>,
    /// Pinned staging for the readback when the slots are not registered (mapper thread only).
    staging: AtomicPtr<u8>,
}

unsafe impl Send for Readback {}
unsafe impl Sync for Readback {}

impl Readback {
    /// The stream (default priority) and the timing and done events; `g` is current.
    pub fn init(&self, g: &Gpu) -> Result<(), String> {
        let a = cuda::api();
        let st = g.stream(StreamPriority::Default)?;
        self.stream.store(st.raw(), Relaxed);
        let _ = self.cu_stream.set(st);
        let mut e = std::ptr::null_mut();
        unsafe {
            cuda::ok((a.cuEventCreate)(&mut e, CU_EVENT_DEFAULT), "cuEventCreate")?;
            self.ev0.store(e, Relaxed);
            cuda::ok((a.cuEventCreate)(&mut e, CU_EVENT_DEFAULT), "cuEventCreate")?;
            self.ev1.store(e, Relaxed);
            cuda::ok(
                (a.cuEventCreate)(&mut e, CU_EVENT_DISABLE_TIMING | CU_EVENT_BLOCKING_SYNC),
                "cuEventCreate",
            )?;
        }
        self.ev_done.store(e, Relaxed);
        Ok(())
    }

    /// The stream pictures are mapped and read back on.
    #[inline]
    pub fn stream(&self) -> *mut c_void {
        self.stream.load(Relaxed)
    }

    /// Waits for the readback's done event: cuEventSynchronize when `block`, else spins on it.
    #[inline]
    pub fn wait_dma_event(&self, block: bool) -> CUresult {
        let a = cuda::api();
        let ev = self.ev_done.load(Relaxed);
        unsafe {
            if block {
                (a.cuEventSynchronize)(ev)
            } else {
                let mut r;
                loop {
                    r = (a.cuEventQuery)(ev);
                    if r != CUDA_ERROR_NOT_READY {
                        break;
                    }
                    std::hint::spin_loop();
                }
                r
            }
        }
    }

    #[inline]
    pub fn staging(&self) -> *mut u8 {
        self.staging.load(Relaxed)
    }

    /// Pinned staging of `bytes`; false when cuMemHostAlloc failed.
    pub fn alloc_staging(&self, bytes: usize) -> bool {
        let mut p = std::ptr::null_mut();
        if unsafe { (cuda::api().cuMemHostAlloc)(&mut p, bytes, CU_MEMHOSTALLOC_PORTABLE) }
            != CUDA_SUCCESS
        {
            return false;
        }
        self.staging.store(p as *mut u8, Relaxed);
        true
    }

    /// Queues the readback of a mapped NV12 surface to `dst` (one linear copy, or Y and UV as
    /// 2D copies) and the done event; `first` brackets it with the timing events.
    ///
    /// # Safety
    /// `dst` holds `bytes` writable bytes (pinned or registered) until the done event fires.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub unsafe fn queue_readback(
        &self,
        dst: *mut u8,
        src: CUdeviceptr,
        pitch: u32,
        w: u32,
        hh: u32,
        dst_stride: u32,
        uv_offset: u32,
        bytes: u32,
        linear: bool,
        first: bool,
    ) -> CUresult {
        let a = cuda::api();
        let stream = self.stream.load(Relaxed);
        let (ev0, ev1) = (self.ev0.load(Relaxed), self.ev1.load(Relaxed));
        let mut res;
        unsafe {
            if first {
                (a.cuEventRecord)(ev0, stream);
            }
            if linear {
                res = (a.cuMemcpyDtoHAsync)(dst as *mut c_void, src, bytes as usize, stream);
            } else {
                let mut m: CUDA_MEMCPY2D = zeroed();
                m.srcMemoryType = CU_MEMORYTYPE_DEVICE;
                m.srcDevice = src;
                m.srcPitch = pitch as usize;
                m.dstMemoryType = CU_MEMORYTYPE_HOST;
                m.dstHost = dst as *mut c_void;
                m.dstPitch = dst_stride as usize;
                m.WidthInBytes = w as usize;
                m.Height = hh as usize;
                res = (a.cuMemcpy2DAsync)(&m, stream);
                if res == CUDA_SUCCESS {
                    m.srcDevice = src + pitch as u64 * hh as u64;
                    m.dstHost = dst.add(uv_offset as usize) as *mut c_void;
                    m.Height = (hh / 2) as usize;
                    res = (a.cuMemcpy2DAsync)(&m, stream);
                }
            }
            if first {
                (a.cuEventRecord)(ev1, stream);
            }
            if res == CUDA_SUCCESS {
                res = (a.cuEventRecord)(self.ev_done.load(Relaxed), stream);
            }
        }
        res
    }

    /// GPU time between the timing events of the last `first` readback, in milliseconds.
    pub fn readback_gpu_ms(&self) -> Option<f32> {
        let mut ms = 0f32;
        let r = unsafe {
            (cuda::api().cuEventElapsedTime)(&mut ms, self.ev0.load(Relaxed), self.ev1.load(Relaxed))
        };
        (r == CUDA_SUCCESS).then_some(ms)
    }

    /// Copies a mapped surface into slot row `row` of the media source's texture under its
    /// keyed mutex, then spins on the done event while `before_deadline`.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_to_texture(
        &self,
        tex: &Imported,
        src: CUdeviceptr,
        pitch: u32,
        w: u32,
        hh: u32,
        row: u32,
        before_deadline: impl Fn() -> bool,
    ) -> CUresult {
        let a = cuda::api();
        let stream = self.stream.load(Relaxed);
        let ev = self.ev_done.load(Relaxed);
        let mut res = unsafe { tex.lock(stream) };
        if res == CUDA_SUCCESS {
            let c = unsafe { tex.copy_from(src, pitch, w, hh, row, stream) };
            res = unsafe { tex.unlock(stream) };
            if c != CUDA_SUCCESS {
                res = c;
            }
        }
        if res == CUDA_SUCCESS {
            res = unsafe { (a.cuEventRecord)(ev, stream) };
        }
        if res == CUDA_SUCCESS {
            // a device-to-device copy of one frame takes tens of microseconds: spin
            loop {
                res = unsafe { (a.cuEventQuery)(ev) };
                if res != CUDA_ERROR_NOT_READY || !before_deadline() {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        res
    }

    /// Destroys the events (context current; part of the session teardown).
    pub fn destroy_events(&self) {
        let a = cuda::api();
        for e in [&self.ev0, &self.ev1, &self.ev_done] {
            let e = e.load(Relaxed);
            if !e.is_null() {
                unsafe { (a.cuEventDestroy)(e) };
            }
        }
    }

    /// Frees the pinned staging (context current; part of the session teardown).
    pub fn free_staging(&self) {
        let st = self.staging.load(Relaxed);
        if !st.is_null() {
            unsafe { (cuda::api().cuMemFreeHost)(st as *mut c_void) };
        }
    }
}

/// Registers `len` bytes at each slot in order, stopping at the first failure; on failure the
/// slots registered before it are unregistered again. Mapper thread, context current.
pub fn register_slots(slots: &[*mut u8], len: usize) -> CUresult {
    let a = cuda::api();
    let mut res = CUDA_SUCCESS;
    let mut done = 0usize;
    while done < slots.len() && res == CUDA_SUCCESS {
        res = unsafe {
            (a.cuMemHostRegister)(slots[done] as *mut c_void, len, CU_MEMHOSTREGISTER_PORTABLE)
        };
        done += 1;
    }
    if res != CUDA_SUCCESS {
        for s in &slots[..done.saturating_sub(1)] {
            unsafe { (a.cuMemHostUnregister)(*s as *mut c_void) };
        }
    }
    res
}

/// Unregisters every slot with `ctx` pushed for the call.
///
/// # Safety
/// `ctx` is a live context and every slot was registered in it.
pub unsafe fn unregister_slots(ctx: CUcontext, slots: &[*mut u8]) {
    let a = cuda::api();
    unsafe {
        (a.cuCtxPushCurrent)(ctx);
        for s in slots {
            (a.cuMemHostUnregister)(*s as *mut c_void);
        }
        let mut d = std::ptr::null_mut();
        (a.cuCtxPopCurrent)(&mut d);
    }
}
