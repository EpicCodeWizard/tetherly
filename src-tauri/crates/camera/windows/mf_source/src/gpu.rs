//! Opt-in GPU texture samples (`--mf-gpu`); any failure leaves system-memory samples.

use crate::shared::Sa;
use crate::trace;
use camera_ipc::{self as ipc, GpuBlock, names};
use std::sync::atomic::Ordering::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::*;

// one texture: with several NV12 imports in one CUDA context, all but the last lost their chroma
pub(crate) const SLOTS: u32 = 3;

pub(crate) struct Gpu {
    manager: IMFDXGIDeviceManager,
    handle: HANDLE,
    tex: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    nt: HANDLE,
    alloc: IMFVideoSampleAllocatorEx,
    pub generation: u32,
    width: u32,
    height: u32,
    stride: u32,
    blk: *const GpuBlock,
}

unsafe impl Send for Gpu {}

pub(crate) fn adapter_luid(dev: &ID3D11Device) -> Option<u64> {
    let d = unsafe { dev.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.GetDesc().ok()? };
    Some(d.AdapterLuid.LowPart as u64 | ((d.AdapterLuid.HighPart as u32 as u64) << 32))
}

/// Keyed mutex key 0, at most `ms`; WAIT_TIMEOUT is a success code, so S_OK is compared.
unsafe fn lock(km: &IDXGIKeyedMutex, ms: u32) -> bool {
    unsafe { (Interface::vtable(km).AcquireSync)(Interface::as_raw(km), 0, ms) == S_OK }
}

impl Gpu {
    /// Creates and offers the texture. `Err(reason)` (a `GPU_REASON_*`) when it cannot.
    pub fn offer(manager: &IMFDXGIDeviceManager, blk: &GpuBlock, w: u32, h: u32, ty: &IMFMediaType, reader: i32) -> std::result::Result<Gpu, u32> {
        unsafe {
            let handle = manager.OpenDeviceHandle().map_err(|_| ipc::GPU_REASON_DEVICE)?;
            let close = |r: u32| {
                let _ = manager.CloseDeviceHandle(handle);
                r
            };
            let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
            manager.GetVideoService(handle, &ID3D11Device::IID, &mut p).map_err(|_| close(ipc::GPU_REASON_DEVICE))?;
            let dev = ID3D11Device::from_raw(p);
            let luid = adapter_luid(&dev).ok_or_else(|| close(ipc::GPU_REASON_DEVICE))?;
            blk.source_luid[0].store(luid as u32, Relaxed);
            blk.source_luid[1].store((luid >> 32) as u32, Relaxed);
            let want = blk.writer_luid();
            if luid != want {
                trace(&format!("gpu: D3D manager is on adapter {luid:016X}, the receiver's GPU is {want:016X}: system memory samples"));
                return Err(close(ipc::GPU_REASON_ADAPTER));
            }
            if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) || h > 4096 {
                return Err(close(ipc::GPU_REASON_SIZE));
            }
            let stride = (h + 63) & !63;
            let generation = blk.generation.load(Relaxed).wrapping_add(1);
            let prefix = names::mf_texture_prefix(windows::Win32::System::Threading::GetCurrentProcessId(), generation);
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: stride * SLOTS,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
            };
            let mut t = None;
            if dev.CreateTexture2D(&td, None, Some(&mut t)).is_err() || t.is_none() {
                trace("gpu: CreateTexture2D(NV12, shared, keyed mutex) failed");
                return Err(close(ipc::GPU_REASON_CREATE));
            }
            let tex = t.unwrap();
            let sa = Sa::new();
            let name = names::wide(&ipc::gpu_texture_name(&prefix, 0));
            let nt = match tex.cast::<IDXGIResource1>().and_then(|r| {
                r.CreateSharedHandle(sa.as_ref().map(|s| &s.sa as *const _), DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, PCWSTR(name.as_ptr()))
            }) {
                Ok(h) => h,
                Err(e) => {
                    trace(&format!("gpu: CreateSharedHandle failed {:?}", e.code()));
                    return Err(close(ipc::GPU_REASON_SHARE));
                }
            };
            let fail = |r: u32| {
                let _ = CloseHandle(nt);
                close(r)
            };
            let Ok(mutex) = tex.cast::<IDXGIKeyedMutex>() else { return Err(fail(ipc::GPU_REASON_SHARE)) };
            if init_texture(&dev, &tex, &mutex, w, stride * SLOTS).is_none() {
                trace("gpu: initialising the shared texture failed");
                return Err(fail(ipc::GPU_REASON_CREATE));
            }
            let alloc = (|| -> Result<IMFVideoSampleAllocatorEx> {
                let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
                MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut p)?;
                let a = IMFVideoSampleAllocatorEx::from_raw(p);
                a.SetDirectXManager(manager)?;
                let mut at = None;
                MFCreateAttributes(&mut at, 2)?;
                let at = at.ok_or_else(|| Error::from(E_FAIL))?;
                at.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_SHADER_RESOURCE.0 as u32)?;
                // the Frame Server shares samples with the client processes
                at.SetUINT32(&MF_SA_D3D11_SHARED_WITHOUT_MUTEX, 1)?;
                a.InitializeSampleAllocatorEx(4, 8, &at, ty)?;
                Ok(a)
            })()
            .map_err(|e| {
                trace(&format!("gpu: DXGI sample allocator failed {:?}", e.code()));
                fail(ipc::GPU_REASON_CREATE)
            })?;
            blk.set_name_prefix(&prefix);
            blk.count.store(SLOTS, Relaxed);
            blk.width.store(w, Relaxed);
            blk.height.store(stride, Relaxed);
            blk.reader.store(reader as u32, Relaxed);
            blk.reason.store(ipc::GPU_REASON_NONE, Relaxed);
            blk.latest.store(u32::MAX, Relaxed);
            for s in &blk.tex_state {
                s.store(ipc::TEX_FREE, Relaxed);
            }
            blk.generation.store(generation, Relaxed);
            blk.state.store(ipc::GPU_OFFERED, SeqCst);
            trace(&format!("gpu: offered an NV12 texture {w}x{} ({SLOTS} slots of {w}x{h}) as {prefix}.0", stride * SLOTS));
            Ok(Gpu { manager: manager.clone(), handle, tex, mutex, nt, alloc, generation, width: w, height: h, stride, blk })
        }
    }

    fn blk(&self) -> &GpuBlock {
        unsafe { &*self.blk }
    }

    pub fn accepted(&self) -> bool {
        let b = self.blk();
        b.generation.load(Acquire) == self.generation && b.state.load(Acquire) == ipc::GPU_ACCEPTED
    }

    pub fn refused(&self) -> bool {
        let b = self.blk();
        b.generation.load(Acquire) != self.generation || b.state.load(Acquire) == ipc::GPU_DECLINED
    }

    /// A DXGI sample of the newest slot; `repeat` re-delivers that frame id while it lasts.
    pub fn sample(&self, repeat: Option<u64>) -> Option<(IMFSample, u64, u64)> {
        let b = self.blk();
        let i = b.latest.load(Acquire);
        if i >= SLOTS {
            return None;
        }
        let st = &b.tex_state[i as usize];
        let taken_from = if st.compare_exchange(ipc::TEX_FILLED, ipc::TEX_READING, AcqRel, Relaxed).is_ok() {
            ipc::TEX_FILLED
        } else if repeat.is_some_and(|id| b.tex_frame_id[i as usize].load(Acquire) == id)
            && st.compare_exchange(ipc::TEX_FREE, ipc::TEX_READING, AcqRel, Relaxed).is_ok()
        {
            ipc::TEX_FREE
        } else {
            return None;
        };
        let id = b.tex_frame_id[i as usize].load(Relaxed);
        let pq = b.tex_published_qpc[i as usize].load(Relaxed);
        let r = unsafe { self.copy_out(i) };
        // queued behind the keyed mutex, so the receiver's next write of this slot waits for it
        // on the GPU; a failed copy leaves the frame
        st.store(if r.is_some() { ipc::TEX_FREE } else { taken_from }, Release);
        r.map(|s| (s, id, pq))
    }

    unsafe fn copy_out(&self, slot: u32) -> Option<IMFSample> {
        unsafe {
            let sample = self.alloc.AllocateSample().ok()?;
            let buf: IMFDXGIBuffer = sample.GetBufferByIndex(0).ok()?.cast().ok()?;
            let mut dst: Option<ID3D11Texture2D> = None;
            buf.GetResource(&ID3D11Texture2D::IID, &mut dst as *mut _ as *mut *mut core::ffi::c_void).ok()?;
            let dst = dst?;
            let sub = buf.GetSubresourceIndex().ok()?;
            let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
            self.manager.LockDevice(self.handle, &ID3D11Device::IID, &mut p, true).ok()?;
            let dev = ID3D11Device::from_raw(p);
            let ok = if !lock(&self.mutex, 100) {
                trace("gpu: keyed mutex not released within 100 ms");
                None
            } else {
                let r = dev.GetImmediateContext().ok().map(|ctx| {
                    let top = slot * self.stride;
                    let bx = D3D11_BOX { left: 0, top, front: 0, right: self.width, bottom: top + self.height, back: 1 };
                    ctx.CopySubresourceRegion(&dst, sub, 0, 0, 0, &self.tex, 0, Some(&bx));
                });
                let _ = self.mutex.ReleaseSync(0);
                r
            };
            let _ = self.manager.UnlockDevice(self.handle, false);
            ok?;
            if let Ok(mb) = sample.GetBufferByIndex(0) {
                let _ = mb.SetCurrentLength(self.width * self.height * 3 / 2);
            }
            Some(sample)
        }
    }
}

/// Black NV12 through D3D11, finished on the GPU before CUDA sees it.
unsafe fn init_texture(dev: &ID3D11Device, tex: &ID3D11Texture2D, km: &IDXGIKeyedMutex, w: u32, h: u32) -> Option<()> {
    unsafe {
        let black: Vec<u8> = (0..(w * h * 3 / 2) as usize).map(|k| if k < (w * h) as usize { 16 } else { 128 }).collect();
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: black.as_ptr() as *const _, SysMemPitch: w, SysMemSlicePitch: 0 };
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src = None;
        dev.CreateTexture2D(&td, Some(&init), Some(&mut src)).ok()?;
        let src = src?;
        let ctx = dev.GetImmediateContext().ok()?;
        if !lock(km, 1000) {
            return None;
        }
        ctx.CopyResource(tex, &src);
        let _ = km.ReleaseSync(0);
        let mut q = None;
        dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q)).ok()?;
        let q = q?;
        ctx.End(&q);
        ctx.Flush();
        let end = std::time::Instant::now() + std::time::Duration::from_millis(1000);
        loop {
            // S_FALSE (not done) is a success code too: the BOOL tells them apart
            let mut done = BOOL(0);
            let r = ctx.GetData(&q, Some(&mut done as *mut BOOL as *mut core::ffi::c_void), 4, 0);
            if r.is_ok() && done.as_bool() {
                return Some(());
            }
            if std::time::Instant::now() > end {
                return None;
            }
            std::thread::yield_now();
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        let b = self.blk();
        if b.generation.load(Acquire) == self.generation {
            b.state.store(ipc::GPU_NONE, SeqCst);
        }
        unsafe {
            let _ = self.alloc.UninitializeSampleAllocator();
            let _ = CloseHandle(self.nt);
            let _ = self.manager.CloseDeviceHandle(self.handle);
        }
        trace("gpu: texture released");
    }
}
