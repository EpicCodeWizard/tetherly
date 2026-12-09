//! The one video stream: NV12 (preferred) and YUY2, samples from the shared-memory section.

use crate::gpu::Gpu;
use crate::shared::{SharedFrames, StreamFormat};
use crate::{Agile, OBJECTS, trace};
use camera_ipc::{self as ipc, ParallelCopier, qpc};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering::*};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Foundation::*;
use windows::Win32::Media::KernelStreaming::PINNAME_VIDEO_CAPTURE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_I8;
use windows::core::*;

pub(crate) fn time_pv(t: i64) -> PROPVARIANT {
    let mut p = PROPVARIANT::default();
    unsafe {
        (*p.Anonymous.Anonymous).vt = VT_I8;
        (*p.Anonymous.Anonymous).Anonymous.hVal = t;
    }
    p
}

fn make_type(f: &StreamFormat, yuy2: bool) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        // the Frame Server rejects incomplete types without saying which field is missing
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, if yuy2 { &MFVideoFormat_YUY2 } else { &MFVideoFormat_NV12 })?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((f.width as u64) << 32) | f.height as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((f.fps_num as u64) << 32) | f.fps_den as u64)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, if yuy2 { f.width * 2 } else { f.width })?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, if yuy2 { f.width * f.height * 2 } else { f.width * f.height * 3 / 2 })?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        Ok(t)
    }
}

fn set_stream_attrs(a: &IMFAttributes) -> Result<()> {
    unsafe {
        a.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        a.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
        a.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        a.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)
    }
}

const MAX_TOKENS: usize = 64;

pub(crate) struct Inner {
    source: AtomicPtr<c_void>, // weak; the source owns us
    queue: Agile<IMFMediaEventQueue>,
    pub sd: Agile<IMFStreamDescriptor>,
    pub attrs: Agile<IMFAttributes>,
    allocator: Mutex<Option<Agile<IMFVideoSampleAllocatorEx>>>,
    fmt: StreamFormat,
    duration_hns: i64,
    active: AtomicBool,
    shutdown: AtomicBool,
    thread_stop: AtomicBool,
    state: AtomicI32,
    thread: Mutex<Option<JoinHandle<()>>>,
    request_event: Agile<HANDLE>,
    tokens: Mutex<VecDeque<Option<Agile<IUnknown>>>>,
    pub shm: SharedFrames,
    copier: Mutex<ParallelCopier>,
    yuy2: AtomicBool,
    first_sample: AtomicBool,
    /// From `IMFMediaSourceEx::SetD3DManager`; used only when the receiver offers `FEATURE_MF_GPU`.
    d3d: Mutex<Option<Agile<IMFDXGIDeviceManager>>>,
    gpu: Mutex<Option<Gpu>>,
    /// Offering failed or the receiver refused: no new attempt until a new D3D manager.
    gpu_given_up: AtomicBool,
    current_type: Mutex<Option<Agile<IMFMediaType>>>,
}

#[implement(IMFMediaStream2)]
pub(crate) struct MediaStream {
    pub inner: Arc<Inner>,
}

impl MediaStream {
    pub fn new(fmt: StreamFormat, shm: SharedFrames) -> Result<ComObject<MediaStream>> {
        unsafe {
            let queue = MFCreateEventQueue()?;
            let mut a = None;
            MFCreateAttributes(&mut a, 8)?;
            let attrs = a.ok_or_else(|| Error::from(E_FAIL))?;
            set_stream_attrs(&attrs)?;
            // NV12 first; YUY2 too, so the Frame Server does not add a CPU conversion pass
            let nv12 = make_type(&fmt, false)?;
            let yuy2 = make_type(&fmt, true)?;
            let sd = MFCreateStreamDescriptor(0, &[Some(nv12.clone()), Some(yuy2)])?;
            sd.GetMediaTypeHandler()?.SetCurrentMediaType(&nv12)?;
            set_stream_attrs(&sd.cast::<IMFAttributes>()?)?;
            let ev = CreateEventW(None, false, false, None)?;
            OBJECTS.fetch_add(1, SeqCst);
            Ok(ComObject::new(MediaStream {
                inner: Arc::new(Inner {
                    source: AtomicPtr::new(std::ptr::null_mut()),
                    queue: Agile(queue),
                    sd: Agile(sd),
                    attrs: Agile(attrs),
                    allocator: Mutex::new(None),
                    fmt,
                    duration_hns: (10_000_000u64 * fmt.fps_den as u64 / fmt.fps_num.max(1) as u64) as i64,
                    active: AtomicBool::new(false),
                    shutdown: AtomicBool::new(false),
                    thread_stop: AtomicBool::new(false),
                    state: AtomicI32::new(MF_STREAM_STATE_STOPPED.0),
                    thread: Mutex::new(None),
                    request_event: Agile(ev),
                    tokens: Mutex::new(VecDeque::with_capacity(MAX_TOKENS)),
                    shm,
                    copier: Mutex::new(ParallelCopier::new()),
                    yuy2: AtomicBool::new(false),
                    first_sample: AtomicBool::new(true),
                    d3d: Mutex::new(None),
                    gpu: Mutex::new(None),
                    gpu_given_up: AtomicBool::new(false),
                    current_type: Mutex::new(None),
                }),
            }))
        }
    }
}

impl Drop for MediaStream {
    fn drop(&mut self) {
        self.inner.shutdown();
        unsafe {
            let _ = CloseHandle(self.inner.request_event.0);
        }
        OBJECTS.fetch_sub(1, SeqCst);
    }
}

enum Delivered {
    Ok,
    Retry,
    Shutdown,
}

impl Inner {
    pub fn set_source(&self, raw: *mut c_void) {
        self.source.store(raw, SeqCst);
    }

    pub fn active(&self) -> bool {
        self.active.load(Acquire)
    }

    pub fn queue_event(&self, met: MF_EVENT_TYPE, pv: &PROPVARIANT) -> Result<()> {
        unsafe { self.queue.0.QueueEventParamVar(met.0 as u32, &GUID::zeroed(), S_OK, pv) }
    }

    pub fn set_d3d_manager(&self, m: Option<IMFDXGIDeviceManager>) {
        *self.gpu.lock().unwrap() = None;
        *self.d3d.lock().unwrap() = m.map(Agile);
        self.gpu_given_up.store(false, SeqCst);
    }

    fn gpu_poll(&self, h: &ipc::RegionHeader) -> bool {
        let mut g = self.gpu.lock().unwrap();
        let blk = unsafe { ipc::gpu_block(self.shm.base()) };
        let offered = h.features.load(Acquire) & ipc::FEATURE_MF_GPU != 0
            && blk.writer_magic.load(Acquire) == ipc::GPU_MAGIC
            && h.writer_alive.load(Relaxed) != 0
            && !self.yuy2.load(Relaxed);
        let mgr = self.d3d.lock().unwrap().as_ref().map(|m| m.0.clone());
        let Some(mgr) = mgr.filter(|_| offered) else {
            *g = None;
            return false;
        };
        if let Some(x) = g.as_ref() {
            if x.refused() {
                trace(&format!("gpu: the receiver declined the textures (reason {}); system memory samples", blk.reason.load(Relaxed)));
                *g = None;
                self.gpu_given_up.store(true, SeqCst);
                return false;
            }
            return x.accepted();
        }
        if self.gpu_given_up.load(SeqCst) {
            return false;
        }
        let ty = self.current_type.lock().unwrap().as_ref().map(|t| t.0.clone());
        let Some(ty) = ty else { return false };
        match Gpu::offer(&mgr, blk, self.fmt.width, self.fmt.height, &ty, self.shm.reader_index()) {
            Ok(x) => *g = Some(x),
            Err(reason) => {
                blk.reason.store(reason, Relaxed);
                blk.state.store(ipc::GPU_SOURCE_DECLINED, SeqCst);
                self.gpu_given_up.store(true, SeqCst);
            }
        }
        false
    }

    pub fn set_allocator(&self, a: Option<&IUnknown>) -> Result<()> {
        let mut g = self.allocator.lock().unwrap();
        *g = None;
        if let Some(a) = a {
            *g = Some(Agile(a.cast::<IMFVideoSampleAllocatorEx>()?));
        }
        Ok(())
    }

    pub fn start(self: &Arc<Self>, ty: Option<&IMFMediaType>) -> Result<()> {
        trace("MediaStream::start");
        if self.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe {
            let alloc = {
                let mut g = self.allocator.lock().unwrap();
                if g.is_none() {
                    let mut p: *mut c_void = std::ptr::null_mut();
                    let r = MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut p);
                    trace(&format!("own allocator: {r:?}"));
                    r?;
                    *g = Some(Agile(IMFVideoSampleAllocatorEx::from_raw(p)));
                }
                g.as_ref().unwrap().0.clone()
            };
            let yuy2 = ty.and_then(|t| t.GetGUID(&MF_MT_SUBTYPE).ok()).is_some_and(|g| g == MFVideoFormat_YUY2);
            self.yuy2.store(yuy2, SeqCst);
            *self.current_type.lock().unwrap() = ty.cloned().map(Agile);
            trace(if yuy2 { "output YUY2" } else { "output NV12" });
            // enough samples that a downstream holding a few never starves us
            if let Err(e) = alloc.InitializeSampleAllocator(8, ty) {
                trace(&format!("InitializeSampleAllocator failed {:?}", e.code()));
                return Err(e);
            }
        }
        let _ = self.shm.open();
        let mut th = self.thread.lock().unwrap();
        if th.is_none() {
            self.copier.lock().unwrap().start(0);
            self.thread_stop.store(false, SeqCst);
            self.first_sample.store(true, SeqCst);
            let me = self.clone();
            *th = Some(
                std::thread::Builder::new()
                    .name("cf-mf-delivery".into())
                    .spawn(move || {
                        // sleeps between frames, spins only briefly: MMCSS critical is safe
                        ipc::raise_camera_thread();
                        me.delivery_loop();
                    })
                    .map_err(|_| Error::from(E_FAIL))?,
            );
        }
        drop(th);
        self.active.store(true, SeqCst);
        self.state.store(MF_STREAM_STATE_RUNNING.0, SeqCst);
        self.queue_event(MEStreamStarted, &time_pv(unsafe { MFGetSystemTime() }))
    }

    pub fn stop(&self) -> Result<()> {
        trace("MediaStream::stop");
        self.active.store(false, SeqCst);
        self.thread_stop.store(true, SeqCst);
        unsafe {
            let _ = SetEvent(self.request_event.0);
        }
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
        self.copier.lock().unwrap().stop();
        *self.gpu.lock().unwrap() = None;
        let was = self.state.load(SeqCst);
        // start() initializes it again; a live allocator must not be re-initialized
        if was != MF_STREAM_STATE_STOPPED.0
            && let Some(a) = self.allocator.lock().unwrap().as_ref()
        {
            unsafe {
                let _ = a.0.UninitializeSampleAllocator();
            }
        }
        self.tokens.lock().unwrap().clear();
        if was == MF_STREAM_STATE_STOPPED.0 {
            return Ok(());
        }
        self.state.store(MF_STREAM_STATE_STOPPED.0, SeqCst);
        if self.shutdown.load(SeqCst) {
            return Ok(());
        }
        self.queue_event(MEStreamStopped, &time_pv(unsafe { MFGetSystemTime() }))
    }

    pub fn shutdown(&self) {
        if self.shutdown.swap(true, SeqCst) {
            return;
        }
        trace("MediaStream::shutdown");
        let _ = self.stop();
        unsafe {
            let _ = self.queue.0.Shutdown();
        }
        if let Some(a) = self.allocator.lock().unwrap().take() {
            unsafe {
                let _ = a.0.UninitializeSampleAllocator();
            }
        }
        self.shm.close();
        self.source.store(std::ptr::null_mut(), SeqCst);
    }

    /// Delivers the newest frame per outstanding request; the phone's cadence drives delivery.
    fn delivery_loop(&self) {
        let mut copier = self.copier.lock().unwrap();
        let mut last_open_try = 0u64;
        let mut last_deliver = qpc::now();
        let mut last_delivered_publish = 0u64;
        let mut retries = 0u64;
        let mut last_gpu_frames = 0u64;
        let mut last_gpu_id: Option<u64> = None;
        while !self.thread_stop.load(Acquire) {
            if self.tokens.lock().unwrap().is_empty() {
                unsafe { WaitForSingleObject(self.request_event.0, 50) };
                continue;
            }
            let Some(h) = self.shm.header() else {
                let now = qpc::now();
                if now - last_open_try > qpc::us_to_ticks(250_000.0) as u64 {
                    last_open_try = now;
                    let _ = self.shm.open();
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            };
            if self.gpu_poll(h) {
                let blk = unsafe { ipc::gpu_block(self.shm.base()) };
                let gf = blk.frames.load(Acquire);
                let mut repeat = None;
                if gf == last_gpu_frames {
                    let r = ipc::wait_until(h, self.shm.reader_index(), || blk.frames.load(SeqCst) != last_gpu_frames, self.shm.event(), 50, || {}, None);
                    if r == ipc::WaitResult::Frame {
                        continue;
                    }
                    ipc::heartbeat(h, self.shm.reader_index());
                    // stalled: repeat the last frame (it stays intact while no frames come)
                    if qpc::ticks_to_us((qpc::now() - last_deliver) as i64) <= 500_000.0 || last_gpu_id.is_none() {
                        continue;
                    }
                    repeat = last_gpu_id;
                }
                let token = self.tokens.lock().unwrap().pop_front();
                let Some(token) = token else { continue };
                match self.deliver_gpu(token.as_ref().map(|t| &t.0), repeat, retries) {
                    Delivered::Ok => {
                        last_deliver = qpc::now();
                        last_gpu_frames = gf;
                        last_gpu_id = Some(blk.tex_frame_id[blk.latest.load(Relaxed).min(ipc::GPU_MAX_TEXTURES as u32 - 1) as usize].load(Relaxed));
                    }
                    Delivered::Retry => {
                        self.tokens.lock().unwrap().push_front(token);
                        last_gpu_frames = gf;
                        unsafe {
                            let _ = SwitchToThread();
                        }
                    }
                    Delivered::Shutdown => {}
                }
                continue;
            }
            last_gpu_id = None;
            let pc = h.publish_count.load(Acquire);
            if pc == last_delivered_publish {
                let r = ipc::wait_for_frame(h, self.shm.reader_index(), last_delivered_publish, self.shm.event(), 50, || copier.prepare(), None);
                if r != ipc::WaitResult::Frame {
                    // no signal for 500 ms: repeat the last frame so consumers keep the device
                    if qpc::ticks_to_us((qpc::now() - last_deliver) as i64) > 500_000.0 && h.latest.load(Acquire) < ipc::SLOT_COUNT {
                        last_delivered_publish = pc.wrapping_sub(1);
                    }
                    ipc::heartbeat(h, self.shm.reader_index());
                }
                continue;
            }
            let token = self.tokens.lock().unwrap().pop_front();
            let Some(token) = token else { continue };
            last_delivered_publish = pc;
            match self.deliver_one(&mut copier, token.as_ref().map(|t| &t.0), &mut retries) {
                Delivered::Ok => last_deliver = qpc::now(),
                Delivered::Retry => {
                    // every RequestSample needs exactly one sample or the Frame Server waits
                    // forever: give the token back and retry with the newest frame
                    self.tokens.lock().unwrap().push_front(token);
                    last_delivered_publish = pc.wrapping_sub(1);
                    unsafe {
                        let _ = SwitchToThread();
                    }
                }
                Delivered::Shutdown => {}
            }
        }
    }

    fn deliver_gpu(&self, token: Option<&IUnknown>, repeat: Option<u64>, retries: u64) -> Delivered {
        if self.shutdown.load(SeqCst) {
            return Delivered::Shutdown;
        }
        let got = self.gpu.lock().unwrap().as_ref().and_then(|g| g.sample(repeat));
        let Some((sample, id, pub_qpc)) = got else { return Delivered::Retry };
        unsafe {
            let _ = sample.SetSampleTime(MFGetSystemTime());
            let _ = sample.SetSampleDuration(self.duration_hns);
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            let _ = sample.SetUINT64(&ipc::SAMPLE_FRAME_ID, id);
            let _ = sample.SetUINT32(&ipc::SAMPLE_FROM_GPU, 1);
            if self.first_sample.swap(false, Relaxed) {
                let _ = sample.SetUINT32(&MFSampleExtension_Discontinuity, 1);
            }
            if let Some(t) = token {
                let _ = sample.SetUnknown(&MFSampleExtension_Token, t);
            }
            match self.queue.0.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), S_OK, &sample) {
                Ok(()) => {
                    if let Some(h) = self.shm.header() {
                        let fi = ipc::FrameInfo { frame_id: id, win_published_qpc: pub_qpc, ..Default::default() };
                        ipc::record_consumed(h, self.shm.reader_index(), &fi, retries);
                    }
                    Delivered::Ok
                }
                Err(e) if e.code() == MF_E_SHUTDOWN => Delivered::Shutdown,
                Err(_) => Delivered::Retry,
            }
        }
    }

    fn deliver_one(&self, copier: &mut ParallelCopier, token: Option<&IUnknown>, retries: &mut u64) -> Delivered {
        let alloc = match self.allocator.lock().unwrap().as_ref() {
            Some(a) if !self.shutdown.load(SeqCst) => a.0.clone(),
            _ => return Delivered::Shutdown,
        };
        unsafe {
            let Ok(sample) = alloc.AllocateSample() else { return Delivered::Retry }; // all downstream
            let Ok(buf) = sample.GetBufferByIndex(0) else { return Delivered::Retry };
            let yuy2 = self.yuy2.load(Relaxed);
            let (w, hgt) = (self.fmt.width, self.fmt.height);
            let mut scan0: *mut u8 = std::ptr::null_mut();
            let mut pitch = 0i32;
            let mut start: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            let b2 = buf.cast::<IMF2DBuffer2>().ok();
            let locked2d = b2
                .as_ref()
                .is_some_and(|b| b.Lock2DSize(MF2DBuffer_LockFlags_Write, &mut scan0, &mut pitch, &mut start, &mut len).is_ok());
            if !locked2d {
                let mut max_len = 0u32;
                if buf.Lock(&mut scan0, Some(&mut max_len), None).is_err() {
                    return Delivered::Retry;
                }
                pitch = if yuy2 { (w * 2) as i32 } else { w as i32 };
            }
            let stride = pitch.unsigned_abs();
            let mut fi = ipc::FrameInfo::default();
            let base = self.shm.base();
            let h = self.shm.header();
            let ok = h.is_some_and(|h| {
                ipc::read_latest(
                    h,
                    base,
                    &mut fi,
                    |src, s| {
                        if yuy2 {
                            copier.nv12_to_yuy2(src, s, scan0, stride, w, hgt);
                        } else {
                            copier.copy_nv12(src, s, scan0, stride, scan0.add(stride as usize * hgt as usize), stride, w, hgt);
                        }
                    },
                    Some(retries),
                )
            });
            // Lock2DSize does not set the current length; without this every sample reads empty
            if locked2d {
                let _ = b2.as_ref().unwrap().Unlock2D();
                let _ = buf.SetCurrentLength(if yuy2 { stride * hgt } else { stride * hgt * 3 / 2 });
            } else {
                let _ = buf.SetCurrentLength(if yuy2 { w * 2 * hgt } else { w * hgt * 3 / 2 });
                let _ = buf.Unlock();
            }
            if !ok {
                return Delivered::Retry;
            }
            let _ = sample.SetSampleTime(MFGetSystemTime());
            let _ = sample.SetSampleDuration(self.duration_hns);
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            let _ = sample.SetUINT64(&ipc::SAMPLE_FRAME_ID, fi.frame_id);
            if self.first_sample.swap(false, Relaxed) {
                let _ = sample.SetUINT32(&MFSampleExtension_Discontinuity, 1);
            }
            if let Some(t) = token {
                let _ = sample.SetUnknown(&MFSampleExtension_Token, t);
            }
            match self.queue.0.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), S_OK, &sample) {
                Ok(()) => {
                    if let Some(h) = h {
                        ipc::record_consumed(h, self.shm.reader_index(), &fi, *retries);
                    }
                    Delivered::Ok
                }
                Err(e) if e.code() == MF_E_SHUTDOWN => Delivered::Shutdown,
                Err(_) => Delivered::Retry,
            }
        }
    }
}

impl IMFMediaEventGenerator_Impl for MediaStream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        if self.inner.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { self.inner.queue.0.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        if self.inner.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { self.inner.queue.0.BeginGetEvent(cb.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, r: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        if self.inner.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { self.inner.queue.0.EndGetEvent(r.as_ref()) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: HRESULT, v: *const PROPVARIANT) -> Result<()> {
        if self.inner.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { self.inner.queue.0.QueueEventParamVar(met, ext, hr, v) }
    }
}

impl IMFMediaStream_Impl for MediaStream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        let p = self.inner.source.load(SeqCst);
        if self.inner.shutdown.load(SeqCst) || p.is_null() {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { IMFMediaSource::from_raw_borrowed(&p).cloned().ok_or_else(|| MF_E_SHUTDOWN.into()) }
    }
    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        if self.inner.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(self.inner.sd.0.clone())
    }
    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        let i = &self.inner;
        if i.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        if !i.active() {
            return Err(MF_E_MEDIA_SOURCE_WRONGSTATE.into());
        }
        let r = {
            let mut q = i.tokens.lock().unwrap();
            if q.len() >= MAX_TOKENS - 1 {
                Err(MF_E_SAMPLEALLOCATOR_EMPTY.into()) // one slot of headroom for a re-queued token
            } else {
                q.push_back(token.as_ref().cloned().map(Agile));
                Ok(())
            }
        };
        unsafe {
            let _ = SetEvent(i.request_event.0);
        }
        r
    }
}

impl IMFMediaStream2_Impl for MediaStream_Impl {
    fn SetStreamState(&self, s: MF_STREAM_STATE) -> Result<()> {
        trace(&format!("SetStreamState({})", s.0));
        let i = &self.inner;
        if i.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        if s.0 == i.state.load(SeqCst) {
            return Ok(());
        }
        match s {
            MF_STREAM_STATE_RUNNING => {
                let t = unsafe { i.sd.0.GetMediaTypeHandler()?.GetCurrentMediaType()? };
                i.start(Some(&t))
            }
            MF_STREAM_STATE_STOPPED => i.stop(),
            MF_STREAM_STATE_PAUSED => {
                i.state.store(s.0, SeqCst);
                Ok(())
            }
            _ => Err(E_INVALIDARG.into()),
        }
    }
    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        if self.inner.shutdown.load(SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(MF_STREAM_STATE(self.inner.state.load(SeqCst)))
    }
}
