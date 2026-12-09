//! CUDA and Direct3D 11 sharing memory: the media source's keyed-mutex NV12 texture the camera
//! copies into ([`Imported`]), and the screen mirror's presenter side ([`CopyStream`],
//! [`Planes`]): plane textures imported (or registered, legacy), fences imported as semaphores,
//! the per-picture copies and their timing.

use crate::context::{Gpu, Stream, StreamPriority};
use crate::cuda::{self, *};
use std::ffi::{c_uint, c_void};
use std::sync::OnceLock;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::core::Interface;

type PlaneFn = unsafe extern "system" fn(*mut CUarray, CUarray, c_uint) -> CUresult;

/// The table, and cuArrayGetPlane (newer drivers only); None without them.
fn interop() -> Option<(&'static Api, PlaneFn)> {
    static PLANE: OnceLock<Option<PlaneFn>> = OnceLock::new();
    let a = cuda::load().ok()?;
    let p = (*PLANE.get_or_init(|| {
        cuda::optional(b"cuArrayGetPlane\0")
            .map(|f| unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, PlaneFn>(f) })
    }))?;
    Some((a, p))
}

/// LUID (low | high << 32) of CUDA device `dev`; 0 when CUDA cannot tell.
pub fn luid_of(dev: CUdevice) -> u64 {
    let mut l = [0u8; 8];
    let mut mask = 0u32;
    let r = unsafe { (cuda::api().cuDeviceGetLuid)(l.as_mut_ptr() as *mut _, &mut mask, dev) };
    if r == CUDA_SUCCESS { u64::from_le_bytes(l) } else { 0 }
}

/// LUID of CUDA device `ordinal` as DXGI reports it (low | high << 32); None without interop.
pub fn device_luid(ordinal: u32) -> Option<u64> {
    let (a, _) = interop()?;
    let mut dev = 0;
    let mut l = [0u8; 8];
    let mut mask = 0u32;
    unsafe {
        if (a.cuInit)(0) != CUDA_SUCCESS
            || (a.cuDeviceGet)(&mut dev, ordinal as i32) != CUDA_SUCCESS
        {
            return None;
        }
        if (a.cuDeviceGetLuid)(l.as_mut_ptr() as *mut _, &mut mask, dev) != CUDA_SUCCESS {
            return None;
        }
    }
    Some(u64::from_le_bytes(l))
}

/// The media source's shared NV12 texture, imported with its keyed mutex.
pub struct Imported {
    mem: CUexternalMemory,
    mip: CUmipmappedArray,
    arr: CUarray,
    sem: CUexternalSemaphore,
}

impl Imported {
    /// Imports the shared NV12 texture `name`; the current context must be on its adapter.
    pub fn open(name: &str, w: u32, h: u32) -> Result<Imported, String> {
        let (a, plane) = interop().ok_or("the driver has no CUDA external memory interop")?;
        let wn: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // the allocation size is not queryable: try tight (64 KB rounded), pitch-padded, generous
        let tight = w as u64 * h as u64 * 3 / 2;
        let padded = ((w as u64 + 255) & !255) * (((h as u64 + 15) & !15) * 3 / 2);
        let sizes = [
            (tight + 0xFFFF) & !0xFFFF,
            (padded + 0xFFFF) & !0xFFFF,
            (tight * 2 + 0x1F_FFFF) & !0x1F_FFFF,
        ];
        let named = HandleUnion {
            win32: Win32Handle {
                handle: std::ptr::null_mut(),
                name: wn.as_ptr() as *const c_void,
            },
        };
        let mut last: CUresult = 0;
        for sz in sizes {
            let mut d: CUDA_EXTERNAL_MEMORY_HANDLE_DESC = zeroed();
            d.type_ = CU_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_RESOURCE;
            d.handle = named;
            d.size = sz;
            d.flags = CUDA_EXTERNAL_MEMORY_DEDICATED;
            let mut mem = std::ptr::null_mut();
            last = unsafe { (a.cuImportExternalMemory)(&mut mem, &d) };
            if last != CUDA_SUCCESS {
                continue;
            }
            let mut ad: CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC = zeroed();
            ad.arrayDesc.Width = w as usize;
            ad.arrayDesc.Height = h as usize;
            ad.arrayDesc.Format = CU_AD_FORMAT_NV12;
            ad.arrayDesc.NumChannels = 3;
            ad.numLevels = 1;
            let mut mip = std::ptr::null_mut();
            last = unsafe { (a.cuExternalMemoryGetMappedMipmappedArray)(&mut mip, mem, &ad) };
            if last == CUDA_SUCCESS {
                let (mut arr, mut y, mut uv) = (
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                last = unsafe { (a.cuMipmappedArrayGetLevel)(&mut arr, mip, 0) };
                if last == CUDA_SUCCESS {
                    last = unsafe { plane(&mut y, arr, 0) };
                }
                if last == CUDA_SUCCESS {
                    last = unsafe { plane(&mut uv, arr, 1) };
                }
                let mut sem = std::ptr::null_mut();
                if last == CUDA_SUCCESS {
                    let mut sd: CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC = zeroed();
                    sd.type_ = CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_KEYED_MUTEX;
                    sd.handle = named;
                    last = unsafe { (a.cuImportExternalSemaphore)(&mut sem, &sd) };
                }
                if last == CUDA_SUCCESS {
                    let _ = (y, uv);
                    return Ok(Imported { mem, mip, arr, sem });
                }
                unsafe { (a.cuMipmappedArrayDestroy)(mip) };
            }
            unsafe { (a.cuDestroyExternalMemory)(mem) };
        }
        Err(format!(
            "cuImportExternalMemory({name}): {}",
            cuda::error_text(last)
        ))
    }

    /// # Safety
    /// `stream` is a live stream of the current context.
    pub unsafe fn lock(&self, stream: CUstream) -> CUresult {
        let Some((a, _)) = interop() else { return 1 };
        let mut p: CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS = zeroed();
        p.params.keyed_mutex_key = 0;
        p.params.keyed_mutex_timeout_ms = 100;
        unsafe { (a.cuWaitExternalSemaphoresAsync)(&self.sem, &p, 1, stream) }
    }

    /// # Safety
    /// `stream` is a live stream of the current context.
    pub unsafe fn unlock(&self, stream: CUstream) -> CUresult {
        let Some((a, _)) = interop() else { return 1 };
        let mut p: CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS = zeroed();
        p.params.keyed_mutex_key = 0;
        unsafe { (a.cuSignalExternalSemaphoresAsync)(&self.sem, &p, 1, stream) }
    }

    /// Queues the copy of a mapped NVDEC surface: luma from row `row`, chroma from `row / 2`.
    ///
    /// # Safety
    /// `src` (`pitch * h * 3 / 2` bytes) and `stream` belong to the current context.
    pub unsafe fn copy_from(
        &self,
        src: CUdeviceptr,
        pitch: u32,
        w: u32,
        h: u32,
        row: u32,
        stream: CUstream,
    ) -> CUresult {
        let Some((a, plane)) = interop() else { return 1 };
        let (mut y, mut uv) = (std::ptr::null_mut(), std::ptr::null_mut());
        let r = unsafe { plane(&mut y, self.arr, 0) };
        if r != CUDA_SUCCESS {
            return r;
        }
        let r = unsafe { plane(&mut uv, self.arr, 1) };
        if r != CUDA_SUCCESS {
            return r;
        }
        let mut m: CUDA_MEMCPY2D = zeroed();
        m.srcMemoryType = CU_MEMORYTYPE_DEVICE;
        m.srcDevice = src;
        m.srcPitch = pitch as usize;
        m.dstMemoryType = CU_MEMORYTYPE_ARRAY;
        m.dstArray = y;
        m.dstY = row as usize;
        m.WidthInBytes = w as usize;
        m.Height = h as usize;
        let r = unsafe { (a.cuMemcpy2DAsync)(&m, stream) };
        if r != CUDA_SUCCESS {
            return r;
        }
        m.srcDevice = src + pitch as u64 * h as u64;
        m.dstArray = uv;
        m.dstY = (row / 2) as usize;
        m.Height = (h / 2) as usize;
        unsafe { (a.cuMemcpy2DAsync)(&m, stream) }
    }
}

impl Drop for Imported {
    fn drop(&mut self) {
        if let Some((a, _)) = interop() {
            unsafe {
                (a.cuDestroyExternalSemaphore)(self.sem);
                (a.cuMipmappedArrayDestroy)(self.mip);
                (a.cuDestroyExternalMemory)(self.mem);
            }
        }
    }
}

/// Device memory filled from the host, for tests of the texture imports. Context current.
pub struct DeviceBuffer {
    ptr: CUdeviceptr,
}

impl DeviceBuffer {
    pub fn new(len: usize) -> Result<DeviceBuffer, String> {
        let mut ptr = 0;
        cuda::ok(unsafe { (cuda::api().cuMemAlloc)(&mut ptr, len) }, "cuMemAlloc")?;
        Ok(DeviceBuffer { ptr })
    }

    pub fn ptr(&self) -> CUdeviceptr {
        self.ptr
    }

    /// Queues the upload of `src` on `stream`; `src` must live until the stream is synchronized.
    pub fn upload(&self, src: &[u8], stream: &Stream) -> CUresult {
        unsafe {
            (cuda::api().cuMemcpyHtoDAsync)(
                self.ptr,
                src.as_ptr() as *const c_void,
                src.len(),
                stream.raw(),
            )
        }
    }
}

impl Drop for DeviceBuffer {
    fn drop(&mut self) {
        unsafe { (cuda::api().cuMemFree)(self.ptr) };
    }
}

/// cuStreamSynchronize on a stream kept as [`CopyStream::bits`]; nothing for 0.
#[inline]
pub fn synchronize_bits(bits: u64) {
    let s = bits as CUstream;
    if !s.is_null() {
        unsafe { (cuda::api().cuStreamSynchronize)(s) };
    }
}

/// The presenter's CUDA side: its stream in the shared context, the copy-done event and the
/// semaphores imported from its two shared D3D11 fences (write: CUDA signals after a copy;
/// read: D3D11 signals when a texture set may be overwritten).
pub struct CopyStream {
    stream: Stream,
    raw: CUstream,
    sem_write: CUexternalSemaphore,
    sem_read: CUexternalSemaphore,
    ev_copy_done: CUevent,
}

unsafe impl Send for CopyStream {}

impl CopyStream {
    /// The stream (highest or lowest priority) and the copy-done event (`block_wait`: blocking
    /// sync). `g` is current. Err ends in "(stream)".
    pub fn new(g: &Gpu, high_priority: bool, block_wait: bool) -> Result<CopyStream, String> {
        let st = g
            .stream(if high_priority {
                StreamPriority::Highest
            } else {
                StreamPriority::Lowest
            })
            .map_err(|e| format!("{e} (stream)"))?;
        let raw = st.raw();
        let mut ev_copy_done = std::ptr::null_mut();
        unsafe {
            (cuda::api().cuEventCreate)(
                &mut ev_copy_done,
                CU_EVENT_DISABLE_TIMING
                    | if block_wait {
                        CU_EVENT_BLOCKING_SYNC
                    } else {
                        0
                    },
            )
        };
        Ok(CopyStream {
            stream: st,
            raw,
            sem_write: std::ptr::null_mut(),
            sem_read: std::ptr::null_mut(),
            ev_copy_done,
        })
    }

    pub fn priority(&self) -> i32 {
        self.stream.priority()
    }

    /// The stream as an integer, for a thread that only synchronizes it ([`synchronize_bits`]).
    pub fn bits(&self) -> u64 {
        self.raw as u64
    }

    /// The stream pictures are mapped on.
    #[inline]
    pub fn raw(&self) -> *mut c_void {
        self.raw
    }

    /// Imports the shared fences' NT handles as the write and read semaphores.
    pub fn import_fences(&mut self, write: *mut c_void, read: *mut c_void) -> Result<(), String> {
        let a = cuda::api();
        let mut d: CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC = zeroed();
        d.type_ = CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_FENCE;
        d.handle.win32 = Win32Handle {
            handle: write,
            name: std::ptr::null(),
        };
        unsafe {
            let mut r = (a.cuImportExternalSemaphore)(&mut self.sem_write, &d);
            if r == CUDA_SUCCESS {
                d.handle.win32 = Win32Handle {
                    handle: read,
                    name: std::ptr::null(),
                };
                r = (a.cuImportExternalSemaphore)(&mut self.sem_read, &d);
            }
            if r != CUDA_SUCCESS {
                return Err(format!(
                    "cuImportExternalSemaphore(D3D11 fence): {} (use --sync cpuwait or legacy)",
                    cuda::error_text(r)
                ));
            }
        }
        Ok(())
    }

    #[inline]
    pub fn synchronize(&self) -> CUresult {
        unsafe { (cuda::api().cuStreamSynchronize)(self.raw) }
    }

    /// The stream waits until D3D11 signals `value` on the read fence.
    #[inline]
    pub fn wait_read(&self, value: u64) -> CUresult {
        let mut wp: CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS = zeroed();
        wp.params.fence.value = value;
        unsafe { (cuda::api().cuWaitExternalSemaphoresAsync)(&self.sem_read, &wp, 1, self.raw) }
    }

    /// The write fence reaches `value` once the stream's work so far is done.
    #[inline]
    pub fn signal_write(&self, value: u64) -> CUresult {
        let mut sp: CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS = zeroed();
        sp.params.fence.value = value;
        unsafe { (cuda::api().cuSignalExternalSemaphoresAsync)(&self.sem_write, &sp, 1, self.raw) }
    }

    /// Queues the copy of a mapped NV12 picture (`src`, `pitch`) of `w`x`h` into `p`'s planes,
    /// bracketed by `p`'s timing events; `legacy` maps the registered textures around it. Each
    /// step runs only while the result so far (`res`) is success; returns the result.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn copy(
        &self,
        p: &mut Planes,
        mut res: CUresult,
        src: CUdeviceptr,
        pitch: u32,
        w: u32,
        h: u32,
        legacy: bool,
    ) -> CUresult {
        let a = cuda::api();
        let (mut ay, mut auv) = (p.arr_y, p.arr_uv);
        unsafe {
            if legacy {
                let mut gr = [p.gr_y, p.gr_uv];
                if res == CUDA_SUCCESS {
                    res = (a.cuGraphicsMapResources)(2, gr.as_mut_ptr(), self.raw);
                }
                if res == CUDA_SUCCESS {
                    res = (a.cuGraphicsSubResourceGetMappedArray)(&mut ay, p.gr_y, 0, 0);
                }
                if res == CUDA_SUCCESS {
                    res = (a.cuGraphicsSubResourceGetMappedArray)(&mut auv, p.gr_uv, 0, 0);
                }
            }
            (a.cuEventRecord)(p.ev0, self.raw);
            let mut m: CUDA_MEMCPY2D = zeroed();
            m.srcMemoryType = CU_MEMORYTYPE_DEVICE;
            m.srcDevice = src;
            m.srcPitch = pitch as usize;
            m.dstMemoryType = CU_MEMORYTYPE_ARRAY;
            m.dstArray = ay;
            m.WidthInBytes = w as usize;
            m.Height = h as usize;
            if res == CUDA_SUCCESS {
                res = (a.cuMemcpy2DAsync)(&m, self.raw);
            }
            m.srcDevice = src + pitch as u64 * h as u64;
            m.dstArray = auv;
            m.WidthInBytes = ((w + 1) & !1) as usize;
            m.Height = h.div_ceil(2) as usize;
            if res == CUDA_SUCCESS {
                res = (a.cuMemcpy2DAsync)(&m, self.raw);
            }
            (a.cuEventRecord)(p.ev1, self.raw);
            p.timing_pending = true;
            if legacy {
                let mut gr = [p.gr_y, p.gr_uv];
                if res == CUDA_SUCCESS {
                    res = (a.cuGraphicsUnmapResources)(2, gr.as_mut_ptr(), self.raw);
                }
            }
        }
        res
    }

    /// Records the copy-done event after the queued copies.
    #[inline]
    pub fn record_copy_done(&self) {
        unsafe { (cuda::api().cuEventRecord)(self.ev_copy_done, self.raw) };
    }

    /// Waits for the copy-done event in the driver.
    #[inline]
    pub fn sync_copy_done(&self) {
        unsafe { (cuda::api().cuEventSynchronize)(self.ev_copy_done) };
    }

    /// Spins until the copy-done event has fired.
    #[inline]
    pub fn spin_copy_done(&self) {
        let a = cuda::api();
        while unsafe { (a.cuEventQuery)(self.ev_copy_done) } == CUDA_ERROR_NOT_READY {
            std::hint::spin_loop();
        }
    }

    /// Copies `p`'s planes (`w`x`h`) into `nv12` (Y then UV, tightly packed) and waits.
    pub fn read_back(&self, p: &Planes, w: u32, h: u32, legacy: bool, nv12: &mut [u8]) -> bool {
        let a = cuda::api();
        unsafe {
            (a.cuStreamSynchronize)(self.raw);
            let (mut ay, mut auv) = (p.arr_y, p.arr_uv);
            let mut gr = [p.gr_y, p.gr_uv];
            if legacy {
                (a.cuGraphicsMapResources)(2, gr.as_mut_ptr(), self.raw);
                (a.cuGraphicsSubResourceGetMappedArray)(&mut ay, p.gr_y, 0, 0);
                (a.cuGraphicsSubResourceGetMappedArray)(&mut auv, p.gr_uv, 0, 0);
            }
            let mut m: CUDA_MEMCPY2D = zeroed();
            m.srcMemoryType = CU_MEMORYTYPE_ARRAY;
            m.srcArray = ay;
            m.dstMemoryType = CU_MEMORYTYPE_HOST;
            m.dstHost = nv12.as_mut_ptr() as *mut c_void;
            m.dstPitch = w as usize;
            m.WidthInBytes = w as usize;
            m.Height = h as usize;
            let mut r = (a.cuMemcpy2DAsync)(&m, self.raw);
            m.srcArray = auv;
            m.dstHost = nv12.as_mut_ptr().add((w * h) as usize) as *mut c_void;
            m.Height = (h / 2) as usize;
            if r == CUDA_SUCCESS {
                r = (a.cuMemcpy2DAsync)(&m, self.raw);
            }
            if legacy {
                (a.cuGraphicsUnmapResources)(2, gr.as_mut_ptr(), self.raw);
            }
            r == CUDA_SUCCESS && (a.cuStreamSynchronize)(self.raw) == CUDA_SUCCESS
        }
    }

    /// Destroys the semaphores and the event (context current); the stream goes with `self`.
    pub fn release(&mut self) {
        let a = cuda::api();
        unsafe {
            if !self.sem_write.is_null() {
                (a.cuDestroyExternalSemaphore)(self.sem_write);
            }
            if !self.sem_read.is_null() {
                (a.cuDestroyExternalSemaphore)(self.sem_read);
            }
            if !self.ev_copy_done.is_null() {
                (a.cuEventDestroy)(self.ev_copy_done);
            }
        }
        self.sem_write = std::ptr::null_mut();
        self.sem_read = std::ptr::null_mut();
        self.ev_copy_done = std::ptr::null_mut();
    }
}

/// One texture set's CUDA side: the Y and UV plane textures, imported as external memory (or
/// registered, legacy), and the copy's timing events.
pub struct Planes {
    mem_y: CUexternalMemory,
    mem_uv: CUexternalMemory,
    mip_y: CUmipmappedArray,
    mip_uv: CUmipmappedArray,
    gr_y: CUgraphicsResource,
    gr_uv: CUgraphicsResource,
    arr_y: CUarray,
    arr_uv: CUarray,
    ev0: CUevent,
    ev1: CUevent,
    timing_pending: bool,
}

impl Default for Planes {
    fn default() -> Self {
        let n = std::ptr::null_mut();
        Planes {
            mem_y: n,
            mem_uv: n,
            mip_y: n,
            mip_uv: n,
            gr_y: n,
            gr_uv: n,
            arr_y: n,
            arr_uv: n,
            ev0: n,
            ev1: n,
            timing_pending: false,
        }
    }
}

/// Which plane of a set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plane {
    Y,
    Uv,
}

impl Planes {
    pub fn create_events(&mut self) {
        let a = cuda::api();
        unsafe {
            (a.cuEventCreate)(&mut self.ev0, CU_EVENT_DEFAULT);
            (a.cuEventCreate)(&mut self.ev1, CU_EVENT_DEFAULT);
        }
    }

    /// Legacy: registers both plane textures for a map around each copy.
    pub fn register(&mut self, y: &ID3D11Texture2D, uv: &ID3D11Texture2D) -> Result<(), String> {
        let a = cuda::api();
        let (y, uv) = (y.as_raw(), uv.as_raw());
        unsafe {
            let mut r = (a.cuGraphicsD3D11RegisterResource)(&mut self.gr_y, y, CU_GRAPHICS_REGISTER_FLAGS_NONE);
            if r == CUDA_SUCCESS {
                r = (a.cuGraphicsD3D11RegisterResource)(&mut self.gr_uv, uv, CU_GRAPHICS_REGISTER_FLAGS_NONE);
            }
            if r != CUDA_SUCCESS {
                return Err(format!(
                    "cuGraphicsD3D11RegisterResource: {}",
                    cuda::error_text(r)
                ));
            }
        }
        Ok(())
    }

    /// Imports one plane texture through its shared NT handle (`tw`x`th`, `channels` bytes per
    /// texel); the allocation size is not queryable, so a few sizes are tried.
    pub fn import(
        &mut self,
        plane: Plane,
        handle: *mut c_void,
        tw: u32,
        th: u32,
        channels: u32,
    ) -> Result<(), String> {
        let a = cuda::api();
        let (mem, mip, arr) = match plane {
            Plane::Y => (&mut self.mem_y, &mut self.mip_y, &mut self.arr_y),
            Plane::Uv => (&mut self.mem_uv, &mut self.mip_uv, &mut self.arr_uv),
        };
        // tight rounded to 64 KB, then generous paddings
        let tight = tw as u64 * th as u64 * channels as u64;
        let sizes = [
            (tight + 0xFFFF) & !0xFFFF,
            ((((tw * channels + 255) & !255) as u64) * th as u64 + 0xFFFF) & !0xFFFF,
            (tight * 2 + 0x1F_FFFF) & !0x1F_FFFF,
        ];
        let mut r = CUDA_ERROR_UNKNOWN;
        unsafe {
            for sz in sizes {
                let mut md: CUDA_EXTERNAL_MEMORY_HANDLE_DESC = zeroed();
                md.type_ = CU_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_RESOURCE;
                md.handle.win32 = Win32Handle {
                    handle,
                    name: std::ptr::null(),
                };
                md.size = sz;
                md.flags = CUDA_EXTERNAL_MEMORY_DEDICATED;
                r = (a.cuImportExternalMemory)(mem, &md);
                if r != CUDA_SUCCESS {
                    continue;
                }
                let mut ad: CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC = zeroed();
                ad.arrayDesc.Width = tw as usize;
                ad.arrayDesc.Height = th as usize;
                ad.arrayDesc.Format = CU_AD_FORMAT_UNSIGNED_INT8;
                ad.arrayDesc.NumChannels = channels;
                ad.numLevels = 1;
                r = (a.cuExternalMemoryGetMappedMipmappedArray)(mip, *mem, &ad);
                if r == CUDA_SUCCESS {
                    r = (a.cuMipmappedArrayGetLevel)(arr, *mip, 0);
                    if r == CUDA_SUCCESS {
                        return Ok(());
                    }
                }
                if !mip.is_null() {
                    (a.cuMipmappedArrayDestroy)(*mip);
                    *mip = std::ptr::null_mut();
                }
                (a.cuDestroyExternalMemory)(*mem);
                *mem = std::ptr::null_mut();
            }
        }
        Err(format!(
            "cuImportExternalMemory(D3D11 texture): {} (try --sync legacy)",
            cuda::error_text(r)
        ))
    }

    /// GPU time of the last copy into this set in ms, once it is done (then cleared).
    #[inline]
    pub fn take_copy_ms(&mut self) -> Option<f32> {
        let a = cuda::api();
        if !self.timing_pending || unsafe { (a.cuEventQuery)(self.ev1) } != CUDA_SUCCESS {
            return None;
        }
        let mut ms = 0f32;
        let r = unsafe { (a.cuEventElapsedTime)(&mut ms, self.ev0, self.ev1) };
        self.timing_pending = false;
        (r == CUDA_SUCCESS).then_some(ms)
    }

    /// Destroys the imports, registrations and events (context current).
    pub fn release(self) {
        let a = cuda::api();
        unsafe {
            if !self.mip_y.is_null() {
                (a.cuMipmappedArrayDestroy)(self.mip_y);
            }
            if !self.mip_uv.is_null() {
                (a.cuMipmappedArrayDestroy)(self.mip_uv);
            }
            if !self.mem_y.is_null() {
                (a.cuDestroyExternalMemory)(self.mem_y);
            }
            if !self.mem_uv.is_null() {
                (a.cuDestroyExternalMemory)(self.mem_uv);
            }
            if !self.gr_y.is_null() {
                (a.cuGraphicsUnregisterResource)(self.gr_y);
            }
            if !self.gr_uv.is_null() {
                (a.cuGraphicsUnregisterResource)(self.gr_uv);
            }
            if !self.ev0.is_null() {
                (a.cuEventDestroy)(self.ev0);
            }
            if !self.ev1.is_null() {
                (a.cuEventDestroy)(self.ev1);
            }
        }
    }
}
