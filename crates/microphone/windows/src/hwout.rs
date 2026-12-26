//! The "hw" microphone: the USB microphone (usbip.rs), or WASAPI rendering into the playback
//! side of a virtual audio cable or the driver's feed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE,
    IAudioClient3, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    PKEY_AudioEngine_DeviceFormat, WAVEFORMATEX, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc,
    CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::{VT_BLOB, VT_LPWSTR};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, PCWSTR};

use crate::console::{EV_HW, Ev, hot_event, hr_of, wide};
use crate::frame_types::{HwRing, HwTiming};
use crate::ipc;
use crate::jitter::{JitterBuffer, JitterConfig};
use crate::options::{HwBackend, Options};
use crate::pcm;
use crate::publisher::Publisher;
use crate::qpc::qpc;
use crate::usbip;

/// Where the hardware microphone is, for the microphone window. Only the receiver writes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HwState {
    /// No receiver, or it does not make one (software microphone only).
    #[default]
    Off,
    /// The USB/IP server listens and the attach task ran; usbip-win2 has not connected yet.
    Attaching,
    /// usbip-win2 imported the device (Windows then lists the endpoint), or a WASAPI output runs.
    Attached,
    /// Why there is none.
    Failed(String),
}

/// usbip-win2 connects within about a second of the attach task; past this the attach failed.
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(20);

static HW_STATE: std::sync::Mutex<Option<(HwState, std::time::Instant)>> = std::sync::Mutex::new(None);

pub fn set_hw_state(s: HwState) {
    let mut g = HW_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().map(|(c, _)| c) != Some(&s) {
        *g = Some((s, std::time::Instant::now()));
    }
}

/// The state and how long it has held.
pub fn hw_state() -> (HwState, Duration) {
    match &*HW_STATE.lock().unwrap_or_else(|e| e.into_inner()) {
        Some((s, t)) => (s.clone(), t.elapsed()),
        None => (HwState::Off, Duration::ZERO),
    }
}

pub const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

#[derive(Default)]
pub struct AtomicF32(AtomicU32);
impl AtomicF32 {
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct AtomicF64(AtomicU64);
impl AtomicF64 {
    pub fn load(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn store(&self, v: f64) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
}

#[derive(Clone, Debug, Default)]
pub struct OutputEndpoint {
    pub id: String,
    pub name: String,
    pub cable: bool,
    /// the ContinuityMicrophone kernel driver's feed
    pub own: bool,
    /// no render endpoint: we are the device
    pub usbip: bool,
    pub product: String,
    pub serial: String,
}

#[derive(Default)]
pub struct HwStats {
    pub periods: AtomicU64,
    pub underruns: AtomicU64,
    pub underrun_frames: AtomicU64,
    pub catch_ups: AtomicU64,
    pub device_errors: AtomicU64,
    pub overruns: AtomicU64,
    pub fill_ms: AtomicF32,
    pub ppm: AtomicF32,
    pub target_ms: AtomicF32,
    pub period_frames: AtomicU32,
    pub buffer_frames: AtomicU32,
    pub device_rate: AtomicU32,
    pub stream_latency_ms: AtomicF64,
    /// The USB microphone's streaming interface is on: an app records from it.
    pub usb_streaming: std::sync::atomic::AtomicBool,
}

// playback sides; apps record from the matching capture side
const CABLE_PATTERNS: [&str; 8] = [
    "cable input",
    "vb-audio",
    "voicemeeter",
    "virtual audio cable",
    "line 1",
    "hi-fi cable",
    "steam streaming microphone",
    "virtual cable",
];

fn looks_like_cable(name: &str) -> bool {
    let n = name.to_lowercase();
    CABLE_PATTERNS.iter().any(|p| n.contains(p))
}

pub fn is_own_feed(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("(continuitymicrophone)") && n.contains("feed")
}

pub(crate) unsafe fn prop_string(ps: &IPropertyStore, k: &PROPERTYKEY) -> String {
    unsafe {
        let Ok(mut v) = ps.GetValue(k) else {
            return String::new();
        };
        let raw = &v.Anonymous.Anonymous;
        let s = if raw.vt == VT_LPWSTR && !raw.Anonymous.pwszVal.is_null() {
            raw.Anonymous.pwszVal.to_string().unwrap_or_default()
        } else {
            String::new()
        };
        let _ = PropVariantClear(&mut v);
        s
    }
}

fn is_float(f: *const WAVEFORMATEX) -> bool {
    unsafe {
        let tag = std::ptr::read_unaligned(std::ptr::addr_of!((*f).wFormatTag)) as u32;
        if tag == WAVE_FORMAT_IEEE_FLOAT {
            return true;
        }
        if tag == WAVE_FORMAT_EXTENSIBLE {
            let sub = std::ptr::read_unaligned((f as *const u8).add(24) as *const GUID);
            return sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        }
        false
    }
}

#[derive(Clone, Copy)]
struct Fmt {
    tag: u32,
    channels: u32,
    rate: u32,
    block_align: u32,
    bits: u32,
    valid_bits: u32,
    float: bool,
}

fn read_fmt(f: *const WAVEFORMATEX) -> Fmt {
    let w = unsafe { std::ptr::read_unaligned(f) };
    let tag = w.wFormatTag as u32;
    let valid_bits = if tag == WAVE_FORMAT_EXTENSIBLE {
        unsafe { std::ptr::read_unaligned((f as *const u8).add(18) as *const u16) as u32 }
    } else {
        w.wBitsPerSample as u32
    };
    Fmt {
        tag,
        channels: w.nChannels as u32,
        rate: w.nSamplesPerSec,
        block_align: w.nBlockAlign as u32,
        bits: w.wBitsPerSample as u32,
        valid_bits,
        float: is_float(f),
    }
}

fn write_device(input: &[f32], f: &Fmt, out: *mut u8) {
    let samples = input.len();
    if f.float && f.bits == 32 {
        unsafe { std::ptr::copy_nonoverlapping(input.as_ptr() as *const u8, out, samples * 4) };
        return;
    }
    let bytes = f.block_align / f.channels;
    let _ = f.tag;
    for (i, &x) in input.iter().enumerate() {
        let v = x.clamp(-1.0, 1.0);
        unsafe {
            if bytes == 2 {
                let s = pcm::to_s16(v).to_le_bytes();
                std::ptr::copy_nonoverlapping(s.as_ptr(), out.add(2 * i), 2);
            } else if bytes == 3 {
                let s = (v * 8388607.0) as i32;
                *out.add(3 * i) = s as u8;
                *out.add(3 * i + 1) = (s >> 8) as u8;
                *out.add(3 * i + 2) = (s >> 16) as u8;
            } else {
                let mut s = (v as f64 * 2147483647.0) as i32;
                if f.valid_bits == 24 {
                    s &= !0xFF;
                }
                std::ptr::copy_nonoverlapping(s.to_le_bytes().as_ptr(), out.add(4 * i), 4);
            }
        }
    }
}

/// CoTaskMemAlloc'd (caller frees), or null.
unsafe fn device_format(dev: &IMMDevice) -> *mut WAVEFORMATEX {
    unsafe {
        let Ok(ps) = dev.OpenPropertyStore(STGM_READ) else {
            return std::ptr::null_mut();
        };
        let Ok(mut v) = ps.GetValue(&PKEY_AudioEngine_DeviceFormat) else {
            return std::ptr::null_mut();
        };
        let mut out = std::ptr::null_mut();
        let raw = &v.Anonymous.Anonymous;
        if raw.vt == VT_BLOB
            && raw.Anonymous.blob.cbSize as usize >= std::mem::size_of::<WAVEFORMATEX>()
        {
            let n = raw.Anonymous.blob.cbSize as usize;
            let p = CoTaskMemAlloc(n) as *mut u8;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(raw.Anonymous.blob.pBlobData, p, n);
                out = p as *mut WAVEFORMATEX;
            }
        }
        let _ = PropVariantClear(&mut v as *mut PROPVARIANT);
        out
    }
}

pub fn list_outputs() -> Result<Vec<OutputEndpoint>, String> {
    unsafe {
        let r: windows::core::Result<Vec<OutputEndpoint>> = (|| {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let n = col.GetCount()?;
            let mut out = Vec::new();
            for i in 0..n {
                let Ok(d) = col.Item(i) else { continue };
                let mut e = OutputEndpoint::default();
                if let Ok(id) = d.GetId() {
                    e.id = id.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(id.0 as *const _));
                }
                if let Ok(ps) = d.OpenPropertyStore(STGM_READ) {
                    e.name = prop_string(&ps, &PKEY_DEVICE_FRIENDLY_NAME);
                }
                e.own = is_own_feed(&e.name);
                e.cable = e.own || looks_like_cable(&e.name);
                out.push(e);
            }
            Ok(out)
        })();
        r.map_err(|e| format!("enumerating audio outputs failed: {}", hr_of(&e)))
    }
}

/// Name contains `want`, else the driver's feed, else the first cable.
pub fn choose_output(want: &str) -> Result<OutputEndpoint, String> {
    let all = list_outputs()?;
    if !want.is_empty() {
        let w = want.to_lowercase();
        return all
            .into_iter()
            .find(|e| e.name.to_lowercase().contains(&w))
            .ok_or_else(|| {
                format!("no audio output's name contains \"{want}\" (--list-outputs shows them)")
            });
    }
    if let Some(e) = all.iter().find(|e| e.own) {
        return Ok(e.clone());
    }
    if let Some(e) = all.iter().find(|e| e.cable) {
        return Ok(e.clone());
    }
    Err("neither the Continuity Microphone driver nor a virtual audio cable is installed, so there is no hw microphone (README: hw microphone), or pick an output with --hw-device".into())
}

pub fn choose_hw_output(o: &Options, phone: &str, udid: &str) -> Result<OutputEndpoint, String> {
    let want_usb = o.hw_backend == HwBackend::Usb
        || (o.hw_backend == HwBackend::Auto && o.hw_device.is_empty());
    if want_usb {
        if usbip::client_installed() && usbip::attach_task_installed() {
            let product = if phone.is_empty() {
                "iPhone".to_string()
            } else {
                phone.to_string()
            };
            // Windows caches names per serial: a rename, new descriptors or class 2 must change it
            let class = if o.usb_class == 2 {
                format!("|uac2-{}", usbip::UAC2_DESCRIPTOR_VERSION)
            } else {
                String::new()
            };
            let serial = usbip::serial_for(&format!(
                "{udid}|{product}|{}{class}",
                usbip::DESCRIPTOR_VERSION
            ));
            let name = usbip::endpoint_name(&product, usbip::UsbClass::from_option(o.usb_class));
            return Ok(OutputEndpoint {
                usbip: true,
                product,
                serial,
                name,
                ..Default::default()
            });
        }
        if o.hw_backend == HwBackend::Usb {
            return Err(
                "the USB microphone needs usbip-win2 and its attach task (run install)".into(),
            );
        }
    }
    choose_output(&o.hw_device)
}

pub(crate) struct Ctx {
    pub opt: Options,
    pub ep: OutputEndpoint,
    pub publ: Arc<Publisher>,
    pub timing: Arc<HwRing>,
    pub stats: Arc<HwStats>,
    pub stop: Arc<AtomicBool>,
}

pub(crate) type Ready = mpsc::Sender<Result<(String, u16), String>>;

#[derive(Default)]
pub struct HwOutput {
    opt: Options,
    ep: OutputEndpoint,
    stats: Arc<HwStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    info: String,
    usbip_port: u16,
}

impl HwOutput {
    pub fn start(
        &mut self,
        o: &Options,
        ep: &OutputEndpoint,
        publ: Arc<Publisher>,
        timing: Arc<HwRing>,
    ) -> Result<(), String> {
        self.stop();
        self.opt = o.clone();
        self.ep = ep.clone();
        self.stop = Arc::new(AtomicBool::new(false));
        let ctx = Ctx {
            opt: o.clone(),
            ep: ep.clone(),
            publ,
            timing,
            stats: self.stats.clone(),
            stop: self.stop.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let t = std::thread::Builder::new()
            .name("hw output".into())
            .spawn(move || {
                let _w = crate::console::WorkerGuard;
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                if ctx.ep.usbip {
                    usbip::server_loop(&ctx, tx);
                } else {
                    wasapi_loop(&ctx, tx);
                }
                unsafe { CoUninitialize() };
            })
            .map_err(|_| "CreateThread failed".to_string())?;
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok((info, port))) => {
                if !ep.usbip {
                    set_hw_state(HwState::Attached);
                }
                self.info = info;
                self.usbip_port = port;
                self.thread = Some(t);
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = t.join();
                Err(e)
            }
            Err(_) => {
                self.stop.store(true, Ordering::SeqCst);
                Err("the output thread did not start".into())
            }
        }
    }

    pub fn stop(&mut self) {
        // else the device lingers silent for 15 to 20 s while the client retries
        if self.thread.is_some() && self.ep.usbip && self.opt.usbip_attach && self.usbip_port != 0 {
            usbip::detach(self.usbip_port);
        }
        self.stop.store(true, Ordering::SeqCst);
        if self.thread.is_some() && self.ep.usbip && self.usbip_port != 0 {
            usbip::wake_listener(self.usbip_port);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
            set_hw_state(HwState::Off);
        }
    }

    pub fn running(&self) -> bool {
        self.thread.is_some()
    }
    /// The USB microphone (it reports when an app records); false for a WASAPI output.
    pub fn is_usb(&self) -> bool {
        self.ep.usbip
    }
    pub fn info(&self) -> &str {
        &self.info
    }
    pub fn usbip_port(&self) -> u16 {
        self.usbip_port
    }
    pub fn stats(&self) -> &Arc<HwStats> {
        &self.stats
    }
}

impl Drop for HwOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn pull_ring(
    h: &ipc::RegionHeader,
    ring: *const f32,
    jb: &mut JitterBuffer,
    read_pos: &mut u64,
    stats: &HwStats,
) {
    let w = h.write_frame.load(Ordering::Acquire);
    if w.wrapping_sub(*read_pos) > ipc::RING_FRAMES as u64 {
        *read_pos = w;
        stats.overruns.fetch_add(1, Ordering::Relaxed);
    }
    let ch = jb.src_channels() as usize;
    while *read_pos < w {
        let at = (*read_pos & (ipc::RING_FRAMES as u64 - 1)) as u32;
        let n = (w - *read_pos).min((ipc::RING_FRAMES - at) as u64) as u32;
        let src =
            unsafe { std::slice::from_raw_parts(ring.add(at as usize * ch), n as usize * ch) };
        jb.push(src, n);
        *read_pos += n as u64;
    }
}

pub(crate) fn jitter_config(o: &Options) -> JitterConfig {
    JitterConfig {
        target_ms: o.jitter_ms,
        catch_up_ms: o.hw_catchup_ms,
        auto_grow: !o.jitter_fixed,
        shrink_after_s: if o.jitter_fixed {
            0.0
        } else {
            o.jitter_shrink_s
        },
        ..Default::default()
    }
}

struct FmtGuard(*mut WAVEFORMATEX);
impl Drop for FmtGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
        }
    }
}

fn wasapi_loop(ctx: &Ctx, ready: Ready) {
    let ev = match unsafe { CreateEventW(None, false, false, None) } {
        Ok(e) => e,
        Err(e) => {
            let _ = ready.send(Err(format!("CreateEvent: {}", hr_of(&e))));
            return;
        }
    };
    let r = unsafe { wasapi_run(ctx, &ready, ev) };
    if let Err(msg) = r {
        let _ = ready.send(Err(msg));
    }
    unsafe {
        let _ = CloseHandle(ev);
    }
}

unsafe fn wasapi_run(
    ctx: &Ctx,
    ready: &Ready,
    ev: windows::Win32::Foundation::HANDLE,
) -> Result<(), String> {
    let name = &ctx.ep.name;
    let opening = |e: windows::core::Error| format!("opening {name}: {}", hr_of(&e));
    let initializing = |e: windows::core::Error| format!("initializing {name}: {}", hr_of(&e));
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(opening)?;
        let id = wide(&ctx.ep.id);
        let dev = en.GetDevice(PCWSTR(id.as_ptr())).map_err(opening)?;
        let mut ac: IAudioClient3 = dev.Activate(CLSCTX_ALL, None).map_err(opening)?;
        let mut fmt = FmtGuard(ac.GetMixFormat().map_err(initializing)?);
        let mut period = 0u32;
        let mut mode = String::new();
        // the feed has no other client, so exclusive skips the engine's mixing period
        let exclusive_wanted = ctx.opt.hw_exclusive || (ctx.ep.own && !ctx.opt.hw_shared);
        if exclusive_wanted {
            let (mut def, mut mn) = (0i64, 0i64);
            let _ = ac.GetDevicePeriod(Some(&mut def), Some(&mut mn));
            let mut closest: *mut WAVEFORMATEX = std::ptr::null_mut();
            let mut hr =
                ac.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, fmt.0, Some(&mut closest));
            if !closest.is_null() {
                CoTaskMemFree(Some(closest as *const _));
            }
            if hr.0 != 0 {
                // integer-only devices refuse the float mix format
                let df = device_format(&dev);
                if !df.is_null() {
                    if ac
                        .IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, df, None)
                        .0
                        == 0
                    {
                        fmt = FmtGuard(df);
                        hr = windows::core::HRESULT(0);
                    } else {
                        CoTaskMemFree(Some(df as *const _));
                    }
                }
            }
            if hr.0 == 0 {
                let mut r = ac.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    mn,
                    mn,
                    fmt.0,
                    None,
                );
                if let Err(e) = &r
                    && e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
                {
                    let frames = ac.GetBufferSize().unwrap_or(0);
                    let rate = read_fmt(fmt.0).rate;
                    let aligned = (10000.0 * 1000.0 * frames as f64 / rate as f64 + 0.5) as i64;
                    r = dev
                        .Activate::<IAudioClient3>(CLSCTX_ALL, None)
                        .and_then(|a| {
                            ac = a;
                            ac.Initialize(
                                AUDCLNT_SHAREMODE_EXCLUSIVE,
                                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                aligned,
                                aligned,
                                fmt.0,
                                None,
                            )
                        });
                }
                match r {
                    Ok(()) => mode = "exclusive".into(),
                    Err(e) => {
                        crate::log_warn!(
                            "hw microphone: exclusive mode on {name} failed ({}); using shared mode",
                            hr_of(&e)
                        );
                        ac = dev.Activate(CLSCTX_ALL, None).map_err(initializing)?;
                        fmt = FmtGuard(ac.GetMixFormat().map_err(initializing)?);
                    }
                }
            } else {
                crate::log_warn!(
                    "hw microphone: {name} refuses its mix format in exclusive mode; using shared mode"
                );
            }
        }
        if mode.is_empty() {
            let (mut def_p, mut fund_p, mut min_p, mut max_p) = (0u32, 0u32, 0u32, 0u32);
            let r = ac
                .GetSharedModeEnginePeriod(fmt.0, &mut def_p, &mut fund_p, &mut min_p, &mut max_p)
                .and_then(|_| {
                    ac.InitializeSharedAudioStream(
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        min_p,
                        fmt.0,
                        None,
                    )
                });
            if r.is_ok() {
                period = min_p;
                mode = "shared, smallest period".into();
            } else {
                // older drivers
                ac = dev.Activate(CLSCTX_ALL, None).map_err(initializing)?;
                ac.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    fmt.0,
                    None,
                )
                .map_err(initializing)?;
                mode = "shared, default period".into();
            }
        }
        ac.SetEventHandle(ev).map_err(initializing)?;
        let buffer_frames = ac.GetBufferSize().map_err(initializing)?;
        let rc: IAudioRenderClient = ac.GetService().map_err(initializing)?;
        let f = read_fmt(fmt.0);
        if period == 0 {
            let (mut def, mut mn) = (0i64, 0i64);
            let _ = ac.GetDevicePeriod(Some(&mut def), Some(&mut mn));
            period = if mode == "exclusive" {
                buffer_frames
            } else {
                (def as f64 * f.rate as f64 / 1e7 + 0.5) as u32
            };
        }
        let lat = ac.GetStreamLatency().unwrap_or(0);
        let (dev_rate, dev_ch) = (f.rate, f.channels);
        let st = &ctx.stats;
        st.period_frames.store(period, Ordering::SeqCst);
        st.buffer_frames.store(buffer_frames, Ordering::SeqCst);
        st.device_rate.store(dev_rate, Ordering::SeqCst);
        st.stream_latency_ms.store(lat as f64 / 10000.0);
        let info = format!(
            "\"{name}\", {mode}, {dev_rate} Hz {dev_ch} ch {}{}, period {period} frames ({:.2} ms), buffer {buffer_frames} frames, stream latency {:.2} ms",
            if f.float { "float" } else { "int" },
            f.bits,
            period as f64 * 1000.0 / dev_rate as f64,
            lat as f64 / 10000.0
        );

        // one period of silence so the first event has something queued
        let first = period.min(buffer_frames);
        if rc.GetBuffer(first).is_ok() {
            let _ = rc.ReleaseBuffer(first, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
        }
        ac.Start()
            .map_err(|e| format!("starting {name}: {}", hr_of(&e)))?;
        let _ = ready.send(Ok((info, 0)));
        let _mm = crate::hot::raise_audio_thread(
            &ctx.opt,
            tetherly_windows::cpu::Role::UsbipPacing,
            "hw output",
        );

        let cfg = jitter_config(&ctx.opt);
        let mut jb = JitterBuffer::default();
        let mut tmp = vec![0f32; buffer_frames as usize * dev_ch as usize];
        let h = ctx.publ.header();
        let ring = ctx.publ.ring_ptr();
        let mut seen_seq = 0u32;
        let mut read_pos = 0u64;
        let mut configured = false;
        let exclusive = mode == "exclusive";
        let (mut last_underruns, mut last_catch_ups) = (0u64, 0u64);
        while !ctx.stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(ev, 200) != WAIT_OBJECT_0 {
                continue;
            }
            let fs = h.format_seq.load(Ordering::Acquire);
            let (sr, sc) = (
                h.sample_rate.load(Ordering::Relaxed),
                h.channels.load(Ordering::Relaxed),
            );
            if fs != seen_seq && sr != 0 && sc != 0 {
                seen_seq = fs;
                jb.configure(sr, sc, dev_rate, dev_ch, &cfg);
                read_pos = h.format_start_frame.load(Ordering::Relaxed);
                configured = true;
            }
            if configured {
                pull_ring(h, ring, &mut jb, &mut read_pos, st);
            }
            let padding = match ac.GetCurrentPadding() {
                Ok(p) => p,
                Err(_) => {
                    st.device_errors.fetch_add(1, Ordering::SeqCst);
                    hot_event(EV_HW, Ev::HwDeviceError, 0, 0);
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            };
            // shared: at most two periods queued, the second covers a late wake-up
            let mut want = if exclusive {
                buffer_frames - padding
            } else {
                (2 * period).saturating_sub(padding)
            };
            want = want.min(buffer_frames - padding);
            // don't eat into the cushion unless the device would run dry this period
            if !exclusive && configured && jb.primed() {
                let min_want = period.saturating_sub(padding);
                let spare = (jb.fill_ms() - jb.target_ms()) * dev_rate as f64 / 1000.0;
                if want > min_want && spare < want as f64 {
                    want = min_want.max(if spare > 0.0 { spare as u32 } else { 0 });
                }
            }
            if want == 0 {
                continue;
            }
            let Ok(data) = rc.GetBuffer(want) else {
                st.device_errors.fetch_add(1, Ordering::SeqCst);
                continue;
            };
            let n = want as usize * dev_ch as usize;
            let silent = if configured {
                jb.render(&mut tmp[..n], want)
            } else {
                tmp[..n].fill(0.0);
                0
            };
            write_device(&tmp[..n], &f, data);
            let _ = rc.ReleaseBuffer(want, 0);
            let written = qpc();
            st.periods.fetch_add(1, Ordering::Relaxed);
            if jb.underruns() != last_underruns {
                last_underruns = jb.underruns();
                st.underruns.store(last_underruns, Ordering::SeqCst);
                st.underrun_frames
                    .fetch_add(silent as u64, Ordering::SeqCst);
                hot_event(EV_HW, Ev::HwUnderrun, silent, 0);
            }
            if jb.catch_ups() != last_catch_ups {
                last_catch_ups = jb.catch_ups();
                st.catch_ups.store(last_catch_ups, Ordering::SeqCst);
                hot_event(EV_HW, Ev::HwCatchUp, 0, 0);
            }
            st.fill_ms.store(jb.fill_ms() as f32);
            st.ppm.store(jb.ppm() as f32);
            st.target_ms.store(jb.target_ms() as f32);
            if configured && jb.primed() {
                let consumed = read_pos - jb.fill_frames();
                if let Some(e) = ipc::packet_at(h, consumed) {
                    ctx.timing.push(HwTiming {
                        written_qpc: written,
                        published_qpc: e.published_qpc,
                        capture_qpc: e.capture_qpc,
                        padding_frames: padding,
                        written_frames: want,
                        device_rate: dev_rate,
                        underrun_frames: silent,
                        fill_ms: jb.fill_ms() as f32,
                        ppm: jb.ppm() as f32,
                    });
                }
            }
        }
        let _ = ac.Stop();
        Ok(())
    }
}
