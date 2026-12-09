//! The media source: IMFMediaSourceEx plus IKsControl, IMFGetService, IMFSampleAllocatorControl.

use crate::shared::{SharedFrames, StreamFormat};
use crate::stream::{MediaStream, time_pv};
use crate::{Agile, OBJECTS, trace};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::*};
use windows::Win32::Foundation::*;
use windows::Win32::Media::KernelStreaming::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::*;

#[implement(IMFMediaSourceEx, IKsControl, IMFGetService, IMFSampleAllocatorControl)]
pub(crate) struct MediaSource {
    queue: Agile<IMFMediaEventQueue>,
    attrs: Agile<IMFAttributes>,
    pd: Agile<IMFPresentationDescriptor>,
    stream: ComObject<MediaStream>,
    lock: Mutex<()>,
    shutdown: AtomicBool,
}

impl MediaSource {
    /// Light work only (enumeration creates sources never started), except the short format wait.
    pub fn create() -> Result<IMFMediaSource> {
        trace("MediaSource::initialize");
        unsafe {
            let queue = MFCreateEventQueue()?;
            let mut a = None;
            MFCreateAttributes(&mut a, 4)?;
            let attrs = a.ok_or_else(|| Error::from(E_FAIL))?;
            attrs.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)?;
            let shm = SharedFrames::new();
            let mut fmt = StreamFormat::default();
            if shm.open().is_ok() {
                match shm.wait_for_format(3000) {
                    Some(f) => fmt = f,
                    None => trace(&format!("no format from the receiver within 3 s; using {}x{}", fmt.width, fmt.height)),
                }
            }
            trace(&format!("format {}x{} @ {}/{}", fmt.width, fmt.height, fmt.fps_num, fmt.fps_den));
            let stream = MediaStream::new(fmt, shm)?;
            let pd = MFCreatePresentationDescriptor(Some(&[Some(stream.inner.sd.0.clone())]))?;
            pd.SelectStream(0)?;
            OBJECTS.fetch_add(1, SeqCst);
            let obj = ComObject::new(MediaSource {
                queue: Agile(queue),
                attrs: Agile(attrs),
                pd: Agile(pd),
                stream,
                lock: Mutex::new(()),
                shutdown: AtomicBool::new(false),
            });
            let src: IMFMediaSource = obj.to_interface::<IMFMediaSourceEx>().cast()?;
            obj.stream.inner.set_source(src.as_raw());
            Ok(src)
        }
    }

    fn check(&self) -> Result<()> {
        if self.shutdown.load(Acquire) { Err(MF_E_SHUTDOWN.into()) } else { Ok(()) }
    }
}

impl Drop for MediaSource {
    fn drop(&mut self) {
        trace("MediaSource::~MediaSource");
        self.stream.inner.shutdown();
        OBJECTS.fetch_sub(1, SeqCst);
    }
}

impl IMFMediaEventGenerator_Impl for MediaSource_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        self.check()?;
        unsafe { self.queue.0.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        self.check()?;
        unsafe { self.queue.0.BeginGetEvent(cb.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, r: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        self.check()?;
        unsafe { self.queue.0.EndGetEvent(r.as_ref()) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: HRESULT, v: *const PROPVARIANT) -> Result<()> {
        self.check()?;
        unsafe { self.queue.0.QueueEventParamVar(met, ext, hr, v) }
    }
}

impl IMFMediaSource_Impl for MediaSource_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        self.check()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        trace("CreatePresentationDescriptor");
        self.check()?;
        unsafe { self.pd.0.Clone() }
    }

    fn Start(&self, pd: Ref<IMFPresentationDescriptor>, time_format: *const GUID, _start: *const PROPVARIANT) -> Result<()> {
        trace("Start");
        let pd = pd.ok().map_err(|_| Error::from(E_INVALIDARG))?;
        if !time_format.is_null() && unsafe { *time_format } != GUID::zeroed() {
            return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
        }
        self.check()?;
        let _g = self.lock.lock().unwrap();
        let r = (|| unsafe {
            let mut selected = BOOL::default();
            let mut sd = None;
            pd.GetStreamDescriptorByIndex(0, &mut selected, &mut sd)?;
            let sd = sd.ok_or_else(|| Error::from(E_FAIL))?;
            let ty = sd.GetMediaTypeHandler()?.GetCurrentMediaType()?;
            let inner = &self.stream.inner;
            let was_active = inner.active();
            if selected.as_bool() {
                let s: IUnknown = self.stream.to_interface::<IMFMediaStream2>().cast()?;
                self.queue.0.QueueEventParamUnk(
                    if was_active { MEUpdatedStream.0 as u32 } else { MENewStream.0 as u32 },
                    &GUID::zeroed(),
                    S_OK,
                    &s,
                )?;
                inner.start(Some(&ty))?;
            } else if was_active {
                inner.stop()?;
            }
            self.queue.0.QueueEventParamVar(MESourceStarted.0 as u32, &GUID::zeroed(), S_OK, &time_pv(MFGetSystemTime()))
        })();
        trace(&format!("Start -> 0x{:08X}", r.as_ref().err().map(|e| e.code().0).unwrap_or(0)));
        r
    }

    fn Stop(&self) -> Result<()> {
        trace("Stop");
        self.check()?;
        let _g = self.lock.lock().unwrap();
        let _ = self.stream.inner.stop();
        unsafe { self.queue.0.QueueEventParamVar(MESourceStopped.0 as u32, &GUID::zeroed(), S_OK, &time_pv(MFGetSystemTime())) }
    }

    fn Pause(&self) -> Result<()> {
        trace("Pause (unsupported)");
        self.check()?;
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> Result<()> {
        trace("Shutdown");
        if self.shutdown.swap(true, SeqCst) {
            return Err(MF_E_SHUTDOWN.into());
        }
        let _g = self.lock.lock().unwrap();
        self.stream.inner.shutdown();
        unsafe {
            let _ = self.queue.0.Shutdown();
        }
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for MediaSource_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        trace("GetSourceAttributes");
        self.check()?;
        Ok(self.attrs.0.clone())
    }

    fn GetStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        trace(&format!("GetStreamAttributes({id})"));
        self.check()?;
        if id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        Ok(self.stream.inner.attrs.0.clone())
    }

    fn SetD3DManager(&self, m: Ref<IUnknown>) -> Result<()> {
        self.check()?;
        let mgr = m.as_ref().and_then(|u| u.cast::<IMFDXGIDeviceManager>().ok());
        trace(if mgr.is_some() { "SetD3DManager: kept (used only with --mf-gpu)" } else { "SetD3DManager: none" });
        self.stream.inner.set_d3d_manager(mgr);
        Ok(())
    }
}

/// Must exist as a routing target; no property sets are supported.
impl IKsControl_Impl for MediaSource_Impl {
    fn KsProperty(&self, _: *const KSIDENTIFIER, _: u32, _: *mut core::ffi::c_void, _: u32, ret: *mut u32) -> Result<()> {
        if !ret.is_null() {
            unsafe { *ret = 0 };
        }
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
    fn KsMethod(&self, _: *const KSIDENTIFIER, _: u32, _: *mut core::ffi::c_void, _: u32, ret: *mut u32) -> Result<()> {
        if !ret.is_null() {
            unsafe { *ret = 0 };
        }
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
    fn KsEvent(&self, _: *const KSIDENTIFIER, _: u32, _: *mut core::ffi::c_void, _: u32, ret: *mut u32) -> Result<()> {
        if !ret.is_null() {
            unsafe { *ret = 0 };
        }
        Err(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0).into())
    }
}

impl IMFGetService_Impl for MediaSource_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, obj: *mut *mut core::ffi::c_void) -> Result<()> {
        if !obj.is_null() {
            unsafe { *obj = std::ptr::null_mut() };
        }
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

impl IMFSampleAllocatorControl_Impl for MediaSource_Impl {
    fn SetDefaultAllocator(&self, id: u32, allocator: Ref<IUnknown>) -> Result<()> {
        trace(&format!("SetDefaultAllocator({id})"));
        self.check()?;
        if id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        self.stream.inner.set_allocator(allocator.as_ref())
    }

    fn GetAllocatorUsage(&self, id: u32, input_id: *mut u32, usage: *mut MFSampleAllocatorUsage) -> Result<()> {
        trace(&format!("GetAllocatorUsage({id})"));
        if input_id.is_null() || usage.is_null() {
            return Err(E_POINTER.into());
        }
        self.check()?;
        if id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        unsafe {
            *input_id = id;
            *usage = MFSampleAllocatorUsage_UsesProvidedAllocator;
        }
        Ok(())
    }
}
