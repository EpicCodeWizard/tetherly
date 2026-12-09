//! DirectShow capture checks, in this process: list the audio inputs as apps see them, and pull
//! audio from one through a real graph into a checking sink. These were the native ds_probe.exe
//! and ds_loopback.exe (native/ds_filter/src/common/ds_graph.h and ds_sink.h); each function
//! returns the line the exe printed and its exit code, so callers read the same text.
//!
//! In process means 64-bit only: the 32-bit registration view is no longer checked this way.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, E_POINTER, E_UNEXPECTED, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{WAVE_FORMAT_PCM, WAVEFORMATEX};
use windows::Win32::Media::DirectShow::{
    FILTER_INFO, FILTER_STATE, IBaseFilter, IBaseFilter_Impl, ICreateDevEnum, IEnumMediaTypes,
    IEnumPins, IEnumPins_Impl, IFilterGraph, IGraphBuilder, IMediaControl, IMediaFilter,
    IMediaFilter_Impl, IMediaSample, IMemAllocator, IMemInputPin, IMemInputPin_Impl, IPin,
    IPin_Impl, PIN_DIRECTION, PIN_INFO, PINDIR_INPUT, PINDIR_OUTPUT,
    State_Paused, State_Running, State_Stopped, VFW_E_ALREADY_CONNECTED, VFW_E_NO_ALLOCATOR,
    VFW_E_NOT_CONNECTED, VFW_E_NOT_FOUND, VFW_E_TYPE_NOT_ACCEPTED, VFW_E_WRONG_STATE,
};
use windows::Win32::Media::IReferenceClock;
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_AudioInputDeviceCategory, CLSID_FilterGraph, CLSID_SystemDeviceEnum,
    FORMAT_WaveFormatEx, MEDIATYPE_Audio,
};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc,
    CoTaskMemFree, CoUninitialize, IClassFactory, IEnumMoniker, IPersist_Impl,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Variant::{VARIANT, VT_BSTR};
use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, implement, w};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// {D1C3A6B2-5E4F-4C8A-9B7D-2E6F1A0C3B58}, the C++ test sinks' class id.
const TEST_SINK_CLSID: GUID = GUID::from_u128(0xd1c3a6b2_5e4f_4c8a_9b7d_2e6f1a0c3b58);

struct Com(bool);

impl Com {
    fn init() -> Com {
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn utf16_name(s: &str) -> [u16; 128] {
    let mut a = [0u16; 128];
    for (d, c) in a.iter_mut().zip(s.encode_utf16().take(127)) {
        *d = c;
    }
    a
}

fn co_string(s: &str) -> PWSTR {
    let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let p = CoTaskMemAlloc(w.len() * 2) as *mut u16;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        }
        PWSTR(p)
    }
}

/// How the sink judges what it renders.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// ds_sink.h's TestAudioSink: any PCM or float audio; samples, bytes and non-silent samples.
    Probe,
    /// ds_loopback's RampSink: 16-bit PCM (mono unless `any_channels`), the test ramp checked.
    Ramp { any_channels: bool },
}

#[derive(Default)]
struct Ramp {
    last_qpc: i64,
    max_gap: i64,
    values: i64,
    sum_sq: f64,
    frames: i64,
    good: i64,
    breaks: i64,
    last: i32,
    started: bool,
}

struct SinkState {
    kind: Kind,
    format: Mutex<Option<WAVEFORMATEX>>,
    samples: AtomicU64,
    bytes: AtomicU64,
    loud: AtomicU64,
    ramp: Mutex<Ramp>,
    state: AtomicI64,
}

impl SinkState {
    fn new(kind: Kind) -> Arc<SinkState> {
        Arc::new(SinkState {
            kind,
            format: Mutex::new(None),
            samples: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            loud: AtomicU64::new(0),
            ramp: Mutex::new(Ramp::default()),
            state: AtomicI64::new(State_Stopped.0 as i64),
        })
    }

    fn format(&self) -> WAVEFORMATEX {
        self.format
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or_default()
    }

    fn check_media_type(&self, mt: &AM_MEDIA_TYPE) -> Option<WAVEFORMATEX> {
        if mt.majortype != MEDIATYPE_Audio
            || mt.formattype != FORMAT_WaveFormatEx
            || mt.pbFormat.is_null()
            || (mt.cbFormat as usize) < std::mem::size_of::<WAVEFORMATEX>() - 2
        {
            return None;
        }
        let mut w = WAVEFORMATEX::default();
        let n = (mt.cbFormat as usize).min(std::mem::size_of::<WAVEFORMATEX>());
        unsafe {
            std::ptr::copy_nonoverlapping(mt.pbFormat, &mut w as *mut _ as *mut u8, n);
        }
        let tag = w.wFormatTag;
        match self.kind {
            Kind::Probe => Some(w),
            Kind::Ramp { any_channels } => (tag as u32 == WAVE_FORMAT_PCM
                && w.wBitsPerSample == 16
                && (w.nChannels == 1 || any_channels))
                .then_some(w),
        }
    }

    fn render(&self, data: &[u8]) {
        let f = self.format();
        self.samples.fetch_add(1, Ordering::Relaxed);
        match self.kind {
            Kind::Probe => {
                self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                let mut loud = false;
                if f.wBitsPerSample == 16 {
                    loud = data
                        .chunks_exact(2)
                        .any(|c| (i16::from_le_bytes([c[0], c[1]]) as i32).abs() > 64);
                }
                if !loud && f.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
                    loud = data
                        .chunks_exact(4)
                        .any(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]).abs() > 0.002);
                }
                if loud {
                    self.loud.fetch_add(1, Ordering::Relaxed);
                }
            }
            Kind::Ramp { .. } => {
                let mut r = self.ramp.lock().unwrap_or_else(|e| e.into_inner());
                let mut t = 0i64;
                unsafe {
                    let _ = QueryPerformanceCounter(&mut t);
                }
                if r.last_qpc != 0 && t - r.last_qpc > r.max_gap {
                    r.max_gap = t - r.last_qpc;
                }
                r.last_qpc = t;
                let ch = if f.nChannels != 0 {
                    f.nChannels as usize
                } else {
                    1
                };
                for (i, c) in data.chunks_exact(2).enumerate() {
                    let x = i16::from_le_bytes([c[0], c[1]]) as i32;
                    r.sum_sq += (x as f64) * (x as f64);
                    r.values += 1;
                    if i % ch != 0 {
                        continue;
                    }
                    r.frames += 1;
                    // silence before the writer's format arrived
                    if x == 0 && !r.started {
                        continue;
                    }
                    if r.started {
                        if x == (r.last + 1) % 30000 {
                            r.good += 1;
                        } else {
                            r.breaks += 1;
                        }
                    }
                    r.started = true;
                    r.last = x;
                }
            }
        }
    }
}

struct Connection {
    peer: IPin,
    mt: AM_MEDIA_TYPE,
    format: Vec<u8>,
}

#[implement(IPin, IMemInputPin)]
struct SinkPin {
    /// The owning filter, not counted (the filter owns the pin).
    filter: Arc<AtomicPtr<c_void>>,
    st: Arc<SinkState>,
    conn: Mutex<Option<Connection>>,
}

impl IPin_Impl for SinkPin_Impl {
    fn Connect(&self, _pin: Ref<IPin>, _mt: *const AM_MEDIA_TYPE) -> windows::core::Result<()> {
        Err(E_UNEXPECTED.into())
    }

    fn ReceiveConnection(
        &self,
        pconnector: Ref<IPin>,
        pmt: *const AM_MEDIA_TYPE,
    ) -> windows::core::Result<()> {
        let peer = pconnector.ok()?.clone();
        if pmt.is_null() {
            return Err(E_POINTER.into());
        }
        let mut c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_some() {
            return Err(VFW_E_ALREADY_CONNECTED.into());
        }
        let mt = unsafe { &*pmt };
        let Some(w) = self.st.check_media_type(mt) else {
            return Err(VFW_E_TYPE_NOT_ACCEPTED.into());
        };
        *self.st.format.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
        let format = if mt.pbFormat.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(mt.pbFormat, mt.cbFormat as usize) }.to_vec()
        };
        let copy = AM_MEDIA_TYPE {
            majortype: mt.majortype,
            subtype: mt.subtype,
            bFixedSizeSamples: mt.bFixedSizeSamples,
            bTemporalCompression: mt.bTemporalCompression,
            lSampleSize: mt.lSampleSize,
            formattype: mt.formattype,
            pUnk: std::mem::ManuallyDrop::new(None),
            cbFormat: mt.cbFormat,
            pbFormat: std::ptr::null_mut(),
        };
        *c = Some(Connection {
            peer,
            mt: copy,
            format,
        });
        Ok(())
    }

    fn Disconnect(&self) -> windows::core::Result<()> {
        match self.conn.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(_) => Ok(()),
            None => Err(S_FALSE.into()),
        }
    }

    fn ConnectedTo(&self) -> windows::core::Result<IPin> {
        match &*self.conn.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(c) => Ok(c.peer.clone()),
            None => Err(VFW_E_NOT_CONNECTED.into()),
        }
    }

    fn ConnectionMediaType(&self, pmt: *mut AM_MEDIA_TYPE) -> windows::core::Result<()> {
        if pmt.is_null() {
            return Err(E_POINTER.into());
        }
        let c = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = &*c else {
            return Err(VFW_E_NOT_CONNECTED.into());
        };
        let mut out = AM_MEDIA_TYPE {
            majortype: c.mt.majortype,
            subtype: c.mt.subtype,
            bFixedSizeSamples: c.mt.bFixedSizeSamples,
            bTemporalCompression: c.mt.bTemporalCompression,
            lSampleSize: c.mt.lSampleSize,
            formattype: c.mt.formattype,
            pUnk: std::mem::ManuallyDrop::new(None),
            cbFormat: 0,
            pbFormat: std::ptr::null_mut(),
        };
        if !c.format.is_empty() {
            let p = unsafe { CoTaskMemAlloc(c.format.len()) } as *mut u8;
            if p.is_null() {
                return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
            }
            unsafe { std::ptr::copy_nonoverlapping(c.format.as_ptr(), p, c.format.len()) };
            out.cbFormat = c.format.len() as u32;
            out.pbFormat = p;
        }
        unsafe { pmt.write(out) };
        Ok(())
    }

    fn QueryPinInfo(&self, pinfo: *mut PIN_INFO) -> windows::core::Result<()> {
        if pinfo.is_null() {
            return Err(E_POINTER.into());
        }
        let f = self.filter.load(Ordering::Acquire);
        let filter = unsafe { IBaseFilter::from_raw_borrowed(&f) }.cloned();
        unsafe {
            pinfo.write(PIN_INFO {
                pFilter: std::mem::ManuallyDrop::new(filter),
                dir: PINDIR_INPUT,
                achName: utf16_name("In"),
            })
        };
        Ok(())
    }

    fn QueryDirection(&self) -> windows::core::Result<PIN_DIRECTION> {
        Ok(PINDIR_INPUT)
    }

    fn QueryId(&self) -> windows::core::Result<PWSTR> {
        Ok(co_string("In"))
    }

    fn QueryAccept(&self, pmt: *const AM_MEDIA_TYPE) -> HRESULT {
        if !pmt.is_null() && self.st.check_media_type(unsafe { &*pmt }).is_some() {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn EnumMediaTypes(&self) -> windows::core::Result<IEnumMediaTypes> {
        Err(E_NOTIMPL.into())
    }

    fn QueryInternalConnections(
        &self,
        _appin: windows::core::OutRef<IPin>,
        _npin: *mut u32,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EndOfStream(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn BeginFlush(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn EndFlush(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn NewSegment(&self, _start: i64, _stop: i64, _rate: f64) -> windows::core::Result<()> {
        Ok(())
    }
}

impl IMemInputPin_Impl for SinkPin_Impl {
    fn GetAllocator(&self) -> windows::core::Result<IMemAllocator> {
        Err(VFW_E_NO_ALLOCATOR.into())
    }

    fn NotifyAllocator(
        &self,
        _allocator: Ref<IMemAllocator>,
        _read_only: BOOL,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn GetAllocatorRequirements(
        &self,
    ) -> windows::core::Result<windows::Win32::Media::DirectShow::ALLOCATOR_PROPERTIES> {
        Err(E_NOTIMPL.into())
    }

    /// Renders on arrival (the graph has no clock), as the C++ sinks' ShouldDrawSampleNow did.
    fn Receive(&self, psample: Ref<IMediaSample>) -> windows::core::Result<()> {
        let s = psample.ok()?;
        if self.st.state.load(Ordering::Acquire) == State_Stopped.0 as i64 {
            return Err(VFW_E_WRONG_STATE.into());
        }
        let n = unsafe { s.GetActualDataLength() };
        let p = unsafe { s.GetPointer() }.unwrap_or(std::ptr::null_mut());
        let data = if p.is_null() || n <= 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(p, n as usize) }
        };
        self.st.render(data);
        Ok(())
    }

    fn ReceiveMultiple(
        &self,
        psamples: *const Option<IMediaSample>,
        nsamples: i32,
    ) -> windows::core::Result<i32> {
        let mut done = 0;
        for i in 0..nsamples.max(0) as usize {
            let s = unsafe { &*psamples.add(i) };
            self.Receive(Ref::from(s))?;
            done += 1;
        }
        Ok(done)
    }

    fn ReceiveCanBlock(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

#[implement(IEnumPins)]
struct OnePin {
    pin: IPin,
    pos: AtomicU32,
}

impl IEnumPins_Impl for OnePin_Impl {
    fn Next(&self, cpins: u32, pppins: *mut Option<IPin>, pcfetched: *mut u32) -> HRESULT {
        if pppins.is_null() {
            return E_POINTER;
        }
        let mut n = 0u32;
        if cpins > 0 && self.pos.fetch_add(1, Ordering::SeqCst) == 0 {
            unsafe { pppins.write(Some(self.pin.clone())) };
            n = 1;
        }
        if !pcfetched.is_null() {
            unsafe { pcfetched.write(n) };
        }
        if n == cpins { S_OK } else { S_FALSE }
    }

    fn Skip(&self, cpins: u32) -> windows::core::Result<()> {
        self.pos.fetch_add(cpins, Ordering::SeqCst);
        Ok(())
    }

    fn Reset(&self) -> windows::core::Result<()> {
        self.pos.store(0, Ordering::SeqCst);
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IEnumPins> {
        Ok(OnePin {
            pin: self.pin.clone(),
            pos: AtomicU32::new(self.pos.load(Ordering::SeqCst)),
        }
        .into())
    }
}

#[implement(IBaseFilter)]
struct SinkFilter {
    pin: IPin,
    st: Arc<SinkState>,
    /// Not counted, as DirectShow filters keep it (the graph owns the filter).
    graph: AtomicPtr<c_void>,
    name: Mutex<String>,
}

impl IPersist_Impl for SinkFilter_Impl {
    fn GetClassID(&self) -> windows::core::Result<GUID> {
        Ok(TEST_SINK_CLSID)
    }
}

impl IMediaFilter_Impl for SinkFilter_Impl {
    fn Stop(&self) -> windows::core::Result<()> {
        self.st.state.store(State_Stopped.0 as i64, Ordering::Release);
        Ok(())
    }

    fn Pause(&self) -> windows::core::Result<()> {
        self.st.state.store(State_Paused.0 as i64, Ordering::Release);
        Ok(())
    }

    fn Run(&self, _tstart: i64) -> windows::core::Result<()> {
        self.st.state.store(State_Running.0 as i64, Ordering::Release);
        Ok(())
    }

    fn GetState(&self, _timeout_ms: u32) -> windows::core::Result<FILTER_STATE> {
        Ok(FILTER_STATE(self.st.state.load(Ordering::Acquire) as i32))
    }

    fn SetSyncSource(&self, _clock: Ref<IReferenceClock>) -> windows::core::Result<()> {
        Ok(())
    }

    fn GetSyncSource(&self) -> windows::core::Result<IReferenceClock> {
        Err(S_FALSE.into())
    }
}

impl IBaseFilter_Impl for SinkFilter_Impl {
    fn EnumPins(&self) -> windows::core::Result<IEnumPins> {
        Ok(OnePin {
            pin: self.pin.clone(),
            pos: AtomicU32::new(0),
        }
        .into())
    }

    fn FindPin(&self, id: &PCWSTR) -> windows::core::Result<IPin> {
        if !id.is_null() && unsafe { id.to_string() }.is_ok_and(|s| s == "In") {
            Ok(self.pin.clone())
        } else {
            Err(VFW_E_NOT_FOUND.into())
        }
    }

    fn QueryFilterInfo(&self, pinfo: *mut FILTER_INFO) -> windows::core::Result<()> {
        if pinfo.is_null() {
            return Err(E_POINTER.into());
        }
        let g = self.graph.load(Ordering::Acquire);
        let graph = unsafe { IFilterGraph::from_raw_borrowed(&g) }.cloned();
        let name = self.name.lock().unwrap_or_else(|e| e.into_inner()).clone();
        unsafe {
            pinfo.write(FILTER_INFO {
                achName: utf16_name(&name),
                pGraph: std::mem::ManuallyDrop::new(graph),
            })
        };
        Ok(())
    }

    fn JoinFilterGraph(
        &self,
        pgraph: Ref<IFilterGraph>,
        pname: &PCWSTR,
    ) -> windows::core::Result<()> {
        let raw = pgraph.as_ref().map(|g| g.as_raw()).unwrap_or(std::ptr::null_mut());
        self.graph.store(raw, Ordering::Release);
        let name = if pname.is_null() {
            String::new()
        } else {
            unsafe { pname.to_string() }.unwrap_or_default()
        };
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = name;
        Ok(())
    }

    fn QueryVendorInfo(&self) -> windows::core::Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
}

/// The sink filter (holding its pin) and the state the caller reads afterwards.
fn sink(kind: Kind) -> (IBaseFilter, IPin, Arc<SinkState>) {
    let st = SinkState::new(kind);
    let owner = Arc::new(AtomicPtr::new(std::ptr::null_mut()));
    let pin: IPin = SinkPin {
        filter: owner.clone(),
        st: st.clone(),
        conn: Mutex::new(None),
    }
    .into();
    let filter: IBaseFilter = SinkFilter {
        pin: pin.clone(),
        st: st.clone(),
        graph: AtomicPtr::new(std::ptr::null_mut()),
        name: Mutex::new(String::new()),
    }
    .into();
    owner.store(filter.as_raw(), Ordering::Release);
    (filter, pin, st)
}

fn first_pin(f: &IBaseFilter, dir: PIN_DIRECTION) -> Option<IPin> {
    unsafe {
        let e = f.EnumPins().ok()?;
        loop {
            let mut p = [None];
            let mut n = 0u32;
            if e.Next(&mut p, Some(&mut n)) != S_OK || n == 0 {
                return None;
            }
            let p = p[0].take()?;
            if p.QueryDirection().is_ok_and(|d| d == dir) {
                return Some(p);
            }
        }
    }
}

/// Each audio input's friendly name and moniker display name, as apps enumerate them.
fn audio_inputs(bind: Option<&str>) -> (Vec<(String, String)>, Option<IBaseFilter>) {
    let mut out = Vec::new();
    let mut found = None;
    unsafe {
        let Ok(de) = CoCreateInstance::<_, ICreateDevEnum>(
            &CLSID_SystemDeviceEnum,
            None::<&IUnknown>,
            CLSCTX_INPROC_SERVER,
        ) else {
            return (out, None);
        };
        let mut em: Option<IEnumMoniker> = None;
        if de
            .CreateClassEnumerator(&CLSID_AudioInputDeviceCategory, &mut em, 0)
            .is_err()
        {
            return (out, None);
        }
        let Some(em) = em else {
            return (out, None);
        };
        loop {
            let mut m = [None];
            if em.Next(&mut m, None) != S_OK {
                break;
            }
            let Some(m) = m[0].take() else { break };
            let Ok(bag) = m.BindToStorage::<_, _, IPropertyBag>(None, None) else {
                continue;
            };
            let mut v = VARIANT::default();
            let name = if bag.Read(w!("FriendlyName"), &mut v, None).is_ok()
                && v.vt() == VT_BSTR
            {
                windows::core::BSTR::try_from(&v)
                    .map(|b| b.to_string())
                    .ok()
            } else {
                None
            };
            let Some(name) = name else { continue };
            if let Some(want) = bind {
                if found.is_none() && want == name {
                    found = m.BindToObject::<_, _, IBaseFilter>(None, None).ok();
                }
                continue;
            }
            let display = m
                .GetDisplayName(None, None)
                .map(|p| {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const c_void));
                    s
                })
                .unwrap_or_default();
            out.push((name, display));
        }
    }
    (out, found)
}

/// Runs `src` into `sink` with no graph clock for `run`, then stops and removes both.
fn run_graph(
    src: &IBaseFilter,
    sink: &IBaseFilter,
    sink_pin: &IPin,
    run: impl FnOnce(),
) -> Result<(), String> {
    unsafe {
        let g: IGraphBuilder =
            CoCreateInstance(&CLSID_FilterGraph, None::<&IUnknown>, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("graph failed: 0x{:08X}", e.code().0 as u32))?;
        let r = (|| -> windows::core::Result<()> {
            g.AddFilter(src, w!("mic"))?;
            g.AddFilter(sink, w!("sink"))?;
            let out = first_pin(src, PINDIR_OUTPUT).ok_or(windows::core::Error::from(E_FAIL))?;
            g.ConnectDirect(&out, sink_pin, None)?;
            g.cast::<IMediaFilter>()?.SetSyncSource(None)?;
            let mc = g.cast::<IMediaControl>()?;
            mc.Run()?;
            run();
            let _ = mc.Stop();
            Ok(())
        })();
        let _ = g.RemoveFilter(src);
        let _ = g.RemoveFilter(sink);
        r.map_err(|e| format!("graph failed: 0x{:08X}", e.code().0 as u32))
    }
}

/// ds_probe with no arguments: the audio inputs, as "<n> DirectShow audio input device(s)" and
/// each name with its moniker below.
pub fn probe_list() -> String {
    let _com = Com::init();
    let (names, _) = audio_inputs(None);
    let mut s = format!(
        "{} DirectShow audio input device(s) ({}-bit process):\n",
        names.len(),
        std::mem::size_of::<usize>() * 8
    );
    for (n, d) in &names {
        s += &format!("  {n}\n      {d}\n");
    }
    s
}

/// ds_probe "<name>" <seconds>: captures from `name`; (exit code, the line it printed).
pub fn probe(name: &str, seconds: f64) -> (i32, String) {
    let _com = Com::init();
    let Some(src) = audio_inputs(Some(name)).1 else {
        return (
            1,
            "error: device not found among DirectShow audio inputs\n".into(),
        );
    };
    let (filter, pin, st) = sink(Kind::Probe);
    let r = run_graph(&src, &filter, &pin, || {
        for _ in 0..(seconds * 10.0) as i32 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    if let Err(e) = r {
        return (1, format!("error: {e}\n"));
    }
    let f = st.format();
    let samples = st.samples.load(Ordering::SeqCst);
    let (rate, ch, bits, tag, avg) = (
        f.nSamplesPerSec,
        f.nChannels,
        f.wBitsPerSample,
        f.wFormatTag,
        f.nAvgBytesPerSec,
    );
    (
        if samples != 0 { 0 } else { 1 },
        format!(
            "{rate} Hz {ch} ch {bits}-bit {}: {samples} samples, {} bytes in {seconds:.1} s ({:.0} bytes/s expected), {} non-silent\n",
            if tag == WAVE_FORMAT_IEEE_FLOAT {
                "float"
            } else {
                "PCM"
            },
            st.bytes.load(Ordering::SeqCst),
            avg as f64,
            st.loud.load(Ordering::SeqCst)
        ),
    )
}

/// ds_loopback --name "<input>" <seconds>: frames, longest gap and RMS dBFS of `name`.
pub fn loopback_name(name: &str, seconds: f64) -> (i32, String) {
    let _com = Com::init();
    let Some(src) = audio_inputs(Some(name)).1 else {
        return (
            1,
            "error: device not found among DirectShow audio inputs\n".into(),
        );
    };
    let (filter, pin, st) = sink(Kind::Ramp { any_channels: true });
    if let Err(e) = run_graph(&src, &filter, &pin, || {
        std::thread::sleep(std::time::Duration::from_millis((seconds * 1000.0) as u64))
    }) {
        return (1, format!("error: {e}\n"));
    }
    let f = st.format();
    let r = st.ramp.lock().unwrap_or_else(|e| e.into_inner());
    let mut fq = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut fq);
    }
    let rms = if r.values != 0 {
        (r.sum_sq / r.values as f64).sqrt() / 32768.0
    } else {
        0.0
    };
    let (rate, ch) = (f.nSamplesPerSec, f.nChannels);
    (
        0,
        format!(
            "rate {rate} channels {ch} frames {} samples {} maxgap_ms {:.1} rms_dbfs {:.1}\n",
            r.frames,
            st.samples.load(Ordering::SeqCst),
            r.max_gap as f64 * 1000.0 / fq as f64,
            if rms > 0.0 { 20.0 * rms.log10() } else { -120.0 }
        ),
    )
}

/// ds_loopback <dll> <seconds>: the filter straight from `dll` (no registration) into a sink
/// that checks the test ramp (n+1 == n + 1 mod 30000). Exit code 0 when continuous.
pub fn loopback_dll(dll: &Path, seconds: f64) -> (i32, String) {
    let _com = Com::init();
    type GetClassObject =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    // stays loaded: the graph's threads may still run its code when this returns
    if let Err(e) = tetherly_windows::dll::check_app_dll(dll, tetherly_windows::dll::Publisher::Tetherly) {
        return (1, format!("error: {e}\n"));
    }
    let lib = match unsafe { libloading::Library::new(dll) } {
        Ok(l) => std::mem::ManuallyDrop::new(l),
        Err(e) => return (1, format!("error: cannot load the dll ({e})\n")),
    };
    let src = unsafe {
        lib.get::<GetClassObject>(b"DllGetClassObject\0")
            .ok()
            .and_then(|gco| {
                let mut cf = std::ptr::null_mut();
                gco(&crate::ids::DS_FILTER_CLSID, &IClassFactory::IID, &mut cf)
                    .ok()
                    .ok()?;
                let cf = IClassFactory::from_raw(cf);
                cf.CreateInstance::<_, IBaseFilter>(None::<&IUnknown>).ok()
            })
    };
    let Some(src) = src else {
        return (1, "error: filter not created\n".into());
    };
    let (filter, pin, st) = sink(Kind::Ramp {
        any_channels: false,
    });
    if let Err(e) = run_graph(&src, &filter, &pin, || {
        std::thread::sleep(std::time::Duration::from_millis((seconds * 1000.0) as u64))
    }) {
        return (1, format!("error: {e}\n"));
    }
    let f = st.format();
    let r = st.ramp.lock().unwrap_or_else(|e| e.into_inner());
    let (rate, ch, bits) = (f.nSamplesPerSec, f.nChannels, f.wBitsPerSample);
    (
        if r.breaks == 0 && r.good > 0 { 0 } else { 1 },
        format!(
            "format {rate} Hz {ch} ch {bits}-bit, samples {}, frames {}, continuous {}, breaks {}, {}-bit process\n",
            st.samples.load(Ordering::SeqCst),
            r.frames,
            r.good,
            r.breaks,
            std::mem::size_of::<usize>() * 8
        ),
    )
}
