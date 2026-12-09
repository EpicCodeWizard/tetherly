//! GPU, GPU-memory and PCIe load generators for the camera's contention test (tetherly-tests),
//! on a context of their own: they stand in for another application using the GPU.

use crate::cuda::{self, *};
use crate::ptx;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};
use std::time::Duration;

pub const GPU: u32 = 4;
pub const GPUMEM: u32 = 8;
pub const PCIE: u32 = 16;

/// Which loads run (bits), the stop test and the error line sink, shared with the test.
pub struct Control {
    pub loads: &'static AtomicU32,
    pub quit: fn() -> bool,
    pub report: fn(&str),
}

pub static GPU_KERNELS: AtomicU64 = AtomicU64::new(0);
pub static GPU_MEM_BYTES: AtomicU64 = AtomicU64::new(0);
pub static PCIE_BYTES: AtomicU64 = AtomicU64::new(0);

/// A context on device 0, popped; the loads make it current on their own threads.
pub fn create_context() -> Result<CUcontext, String> {
    let mut ctx: CUcontext = std::ptr::null_mut();
    let cu = cuda::load()?;
    unsafe {
        if (cu.cuInit)(0) != CUDA_SUCCESS {
            return Err("cuInit failed".into());
        }
        let mut dev = 0;
        if (cu.cuDeviceGet)(&mut dev, 0) != CUDA_SUCCESS
            || (cu.cuCtxCreate)(&mut ctx, CU_CTX_SCHED_BLOCKING_SYNC, dev) != CUDA_SUCCESS
        {
            return Err("no CUDA context".into());
        }
        let mut d = std::ptr::null_mut();
        (cu.cuCtxPopCurrent)(&mut d);
    }
    Ok(ctx)
}

/// # Safety
/// `ctx` came from [`create_context`] and no load uses it any more.
pub unsafe fn destroy_context(ctx: CUcontext) {
    unsafe { (cuda::api().cuCtxDestroy)(ctx) };
}


pub struct Ctx(pub CUcontext);
unsafe impl Send for Ctx {}

pub fn gpu_compute_load(ctx: Ctx, c: &Control) {
    let cu = cuda::api();
    unsafe {
        (cu.cuCtxSetCurrent)(ctx.0);
        let mut dev = 0;
        (cu.cuDeviceGet)(&mut dev, 0);
        let mut sms = 0;
        (cu.cuDeviceGetAttribute)(&mut sms, CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT, dev);
        if sms <= 0 {
            sms = 40;
        }
        let (mut m, mut f) = (std::ptr::null_mut(), std::ptr::null_mut());
        if (cu.cuModuleLoadData)(&mut m, ptx::BURN_KERNEL.as_ptr() as *const c_void) != CUDA_SUCCESS
            || (cu.cuModuleGetFunction)(&mut f, m, c"cf_burn".as_ptr()) != CUDA_SUCCESS
        {
            (c.report)("GPU compute load: PTX JIT failed");
            return;
        }
        let (blocks, threads) = (sms as u32 * 8, 256u32);
        let mut out = 0u64;
        (cu.cuMemAlloc)(&mut out, blocks as usize * threads as usize * 4);
        let mut s = std::ptr::null_mut();
        (cu.cuStreamCreate)(&mut s, CU_STREAM_NON_BLOCKING);
        let mut ns: u64 = 8_000_000;
        let mut args: [*mut c_void; 2] = [
            &mut out as *mut u64 as *mut c_void,
            &mut ns as *mut u64 as *mut c_void,
        ];
        while !(c.quit)() {
            if c.loads.load(Relaxed) & GPU == 0 {
                (cu.cuStreamSynchronize)(s);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            for _ in 0..2 {
                (cu.cuLaunchKernel)(
                    f,
                    blocks,
                    1,
                    1,
                    threads,
                    1,
                    1,
                    0,
                    s,
                    args.as_mut_ptr(),
                    std::ptr::null_mut(),
                );
            }
            (cu.cuStreamSynchronize)(s);
            GPU_KERNELS.fetch_add(2, Relaxed);
        }
        (cu.cuStreamSynchronize)(s);
        (cu.cuMemFree)(out);
        (cu.cuStreamDestroy)(s);
        (cu.cuModuleUnload)(m);
    }
}

pub fn gpu_mem_load(ctx: Ctx, c: &Control) {
    let cu = cuda::api();
    let bytes = 512usize << 20;
    unsafe {
        (cu.cuCtxSetCurrent)(ctx.0);
        let (mut a, mut b) = (0u64, 0u64);
        if (cu.cuMemAlloc)(&mut a, bytes) != CUDA_SUCCESS
            || (cu.cuMemAlloc)(&mut b, bytes) != CUDA_SUCCESS
        {
            (c.report)("GPU memory load: cannot allocate 1 GB of VRAM");
            return;
        }
        let mut s = std::ptr::null_mut();
        (cu.cuStreamCreate)(&mut s, CU_STREAM_NON_BLOCKING);
        let mut v = 0u8;
        while !(c.quit)() {
            if c.loads.load(Relaxed) & GPUMEM == 0 {
                (cu.cuStreamSynchronize)(s);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            (cu.cuMemsetD8Async)(a, v, bytes, s);
            v = v.wrapping_add(1);
            (cu.cuMemcpyDtoDAsync)(b, a, bytes, s);
            (cu.cuStreamSynchronize)(s);
            GPU_MEM_BYTES.fetch_add(3 * bytes as u64, Relaxed);
        }
        (cu.cuStreamSynchronize)(s);
        (cu.cuMemFree)(a);
        (cu.cuMemFree)(b);
        (cu.cuStreamDestroy)(s);
    }
}

pub fn pcie_load(ctx: Ctx, c: &Control) {
    let cu = cuda::api();
    let bytes = 64usize << 20;
    unsafe {
        (cu.cuCtxSetCurrent)(ctx.0);
        let (mut d1, mut d2) = (0u64, 0u64);
        let (mut h1, mut h2) = (std::ptr::null_mut(), std::ptr::null_mut());
        if (cu.cuMemAlloc)(&mut d1, bytes) != CUDA_SUCCESS
            || (cu.cuMemAlloc)(&mut d2, bytes) != CUDA_SUCCESS
            || (cu.cuMemHostAlloc)(&mut h1, bytes, 0) != CUDA_SUCCESS
            || (cu.cuMemHostAlloc)(&mut h2, bytes, 0) != CUDA_SUCCESS
        {
            (c.report)("PCIe load: allocation failed");
            return;
        }
        let (mut up, mut down) = (std::ptr::null_mut(), std::ptr::null_mut());
        (cu.cuStreamCreate)(&mut up, CU_STREAM_NON_BLOCKING);
        (cu.cuStreamCreate)(&mut down, CU_STREAM_NON_BLOCKING);
        while !(c.quit)() {
            if c.loads.load(Relaxed) & PCIE == 0 {
                (cu.cuStreamSynchronize)(up);
                (cu.cuStreamSynchronize)(down);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            (cu.cuMemcpyDtoHAsync)(h1, d1, bytes, down);
            (cu.cuMemcpyHtoDAsync)(d2, h2, bytes, up);
            (cu.cuStreamSynchronize)(down);
            (cu.cuStreamSynchronize)(up);
            PCIE_BYTES.fetch_add(2 * bytes as u64, Relaxed);
        }
        (cu.cuStreamSynchronize)(up);
        (cu.cuStreamSynchronize)(down);
        (cu.cuMemFree)(d1);
        (cu.cuMemFree)(d2);
        (cu.cuMemFreeHost)(h1);
        (cu.cuMemFreeHost)(h2);
        (cu.cuStreamDestroy)(up);
        (cu.cuStreamDestroy)(down);
    }
}

