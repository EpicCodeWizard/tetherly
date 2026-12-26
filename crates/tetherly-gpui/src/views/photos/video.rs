//! Video playback for the viewer: Windows' Media Engine (the engine behind Edge's `<video>`) in
//! frame-server mode on its own thread. It decodes, keeps sound in sync and plays it on the default
//! output (a video's own sound; never call audio). Each new frame is
//! copied, already scaled to the size it shows at, into a BGRA buffer the window uploads to a
//! dynamic texture. A second, muted engine draws the filmstrip frames.
//!
//! The engine draws through a Direct3D 11 device (hardware decode when the GPU has it, WARP on the
//! CPU otherwise). Nothing runs while no video plays: the thread ends with [`Video`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::channel::mpsc::Sender as WakeTx;

/// One decoded frame, top-down BGRA rows.
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub bytes: Vec<u8>,
}

/// What the player shows, read by the UI each frame.
#[derive(Default)]
pub struct Status {
    pub paused: bool,
    pub ended: bool,
    pub time: f64,
    pub duration: f64,
    pub has_video: bool,
    /// frames that reached the window
    pub frames: u64,
    /// MF_MEDIA_ENGINE_ERR: 3 decode, 4 source not supported, others failed
    pub error: Option<u16>,
    pub frame: Option<Frame>,
    /// the source opened (metadata known)
    pub ready: bool,
}

enum Cmd {
    Play,
    Pause,
    Seek(f64),
    Rate(f64),
    Muted(bool),
    Loop(bool),
    Size(u32, u32),
}

/// A playing video; dropping it stops the engine and its thread.
pub struct Video {
    tx: Sender<Cmd>,
    pub status: Arc<Mutex<Status>>,
}

impl Video {
    /// Opens `path` and starts playing (`autoplay`) or waits paused. `wake` hears every new frame
    /// and state change (bounded: a busy UI coalesces them).
    pub fn open(path: &Path, autoplay: bool, muted: bool, looped: bool, rate: f64, size: (u32, u32), wake: WakeTx<()>) -> Video {
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status { paused: !autoplay, ..Default::default() }));
        let st = status.clone();
        let path = path.to_path_buf();
        let _ = std::thread::Builder::new().name("photos-video".into()).spawn(move || {
            if let Err(code) = imp::run(&path, autoplay, muted, looped, rate, size, rx, &st, wake.clone()) {
                if let Ok(mut s) = st.lock() {
                    s.error = Some(code);
                }
                let mut w = wake;
                let _ = w.try_send(());
            }
        });
        Video { tx, status }
    }

    pub fn play(&self) {
        let _ = self.tx.send(Cmd::Play);
    }
    pub fn pause(&self) {
        let _ = self.tx.send(Cmd::Pause);
    }
    pub fn seek(&self, t: f64) {
        if let Ok(mut s) = self.status.lock() {
            s.time = t;
            s.ended = false;
        }
        let _ = self.tx.send(Cmd::Seek(t));
    }
    pub fn set_rate(&self, r: f64) {
        let _ = self.tx.send(Cmd::Rate(r));
    }
    pub fn set_muted(&self, m: bool) {
        let _ = self.tx.send(Cmd::Muted(m));
    }
    pub fn set_loop(&self, l: bool) {
        let _ = self.tx.send(Cmd::Loop(l));
    }
    /// The size frames are drawn at (device pixels of the box the video shows in).
    pub fn set_size(&self, w: u32, h: u32) {
        let _ = self.tx.send(Cmd::Size(w, h));
    }
    pub fn paused(&self) -> bool {
        self.status.lock().map(|s| s.paused).unwrap_or(true)
    }
}

// 0 unknown, 1 plays, 2 does not
static HEVC: AtomicU8 = AtomicU8::new(0);

/// Whether this PC decodes HEVC (iPhones record it; without the HEVC Video Extensions there is
/// no decoder and the picture stays black). The viewer then asks the phone for H.264.
pub fn hevc_plays() -> bool {
    match HEVC.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let ok = imp::hevc_decoder();
            HEVC.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
            ok
        }
    }
}

/// A video opened but its picture never decoded: H.264 from now on.
pub fn hevc_failed() {
    HEVC.store(2, Ordering::Relaxed);
}

/// `n` frames spread along the video, `h` pixels high, for the scrubber; each arrives through
/// `out` as it is drawn. Runs on its own thread and stops when `out` is dropped.
pub fn filmstrip(path: PathBuf, n: usize, h: u32, out: futures::channel::mpsc::UnboundedSender<(usize, Frame)>) {
    let _ = std::thread::Builder::new().name("photos-filmstrip".into()).spawn(move || {
        let _ = imp::filmstrip(&path, n, h, &out);
    });
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::AtomicU32;

    use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, RECT, S_OK};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Media::MediaFoundation::{
        CLSID_MFMediaEngineClassFactory, IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEngine, IMFMediaEngineClassFactory,
        IMFMediaEngineNotify, IMFMediaEngineNotify_Vtbl, MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
        MF_VERSION, MFCreateAttributes, MFCreateDXGIDeviceManager, MFMediaType_Video, MFSTARTUP_FULL, MFStartup, MFT_CATEGORY_VIDEO_DECODER,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
        MFVideoFormat_HEVC,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
    use windows::core::{BSTR, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

    // ---- the engine's callback: a hand-built COM object (events are polled instead) ----

    #[repr(C)]
    struct Notify {
        vtbl: *const IMFMediaEngineNotify_Vtbl,
        refs: AtomicU32,
    }

    unsafe extern "system" fn qi(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        let iid = unsafe { *iid };
        if iid == IUnknown::IID || iid == IMFMediaEngineNotify::IID {
            unsafe {
                add_ref(this);
                *out = this;
            }
            S_OK
        } else {
            unsafe { *out = std::ptr::null_mut() };
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let n = unsafe { &*(this as *const Notify) };
        n.refs.fetch_add(1, Ordering::AcqRel) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let left = unsafe { &*(this as *const Notify) }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(unsafe { Box::from_raw(this as *mut Notify) });
        }
        left
    }

    unsafe extern "system" fn event(_this: *mut c_void, _event: u32, _p1: usize, _p2: u32) -> HRESULT {
        S_OK
    }

    static VTBL: IMFMediaEngineNotify_Vtbl =
        IMFMediaEngineNotify_Vtbl { base__: IUnknown_Vtbl { QueryInterface: qi, AddRef: add_ref, Release: release }, EventNotify: event };

    fn notify() -> IMFMediaEngineNotify {
        let raw = Box::into_raw(Box::new(Notify { vtbl: &VTBL, refs: AtomicU32::new(1) }));
        unsafe { IMFMediaEngineNotify::from_raw(raw as *mut c_void) }
    }

    // ---- device and engine ----

    struct Gpu {
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
        mt: Option<ID3D11Multithread>,
    }

    fn device() -> Option<Gpu> {
        let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device = None;
            let mut ctx = None;
            let ok = unsafe { D3D11CreateDevice(None, driver, Default::default(), flags, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx)) };
            if ok.is_ok()
                && let (Some(device), Some(ctx)) = (device, ctx)
            {
                let mt: Option<ID3D11Multithread> = ctx.cast().ok();
                if let Some(m) = &mt {
                    unsafe {
                        let _ = m.SetMultithreadProtected(true);
                    }
                }
                return Some(Gpu { device, ctx, mt });
            }
        }
        None
    }

    fn startup() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        });
    }

    fn engine(gpu: &Gpu) -> windows::core::Result<(IMFMediaEngine, IMFDXGIDeviceManager)> {
        unsafe {
            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.ok_or_else(windows::core::Error::empty)?;
            mgr.ResetDevice(&gpu.device, token)?;
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs = attrs.ok_or_else(windows::core::Error::empty)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify())?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &mgr)?;
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
            let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let e = factory.CreateInstance(0, &attrs)?;
            Ok((e, mgr))
        }
    }

    /// The render target and the CPU copy for one frame size.
    struct Targets {
        w: u32,
        h: u32,
        rt: ID3D11Texture2D,
        staging: ID3D11Texture2D,
    }

    fn targets(gpu: &Gpu, w: u32, h: u32) -> Option<Targets> {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut rt = None;
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut rt)) }.ok()?;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut staging)) }.ok()?;
        Some(Targets { w, h, rt: rt?, staging: staging? })
    }

    /// The new frame drawn into `t`, read back as BGRA with opaque alpha.
    fn grab(gpu: &Gpu, e: &IMFMediaEngine, t: &Targets) -> Option<Frame> {
        let dst = RECT { left: 0, top: 0, right: t.w as i32, bottom: t.h as i32 };
        unsafe { e.TransferVideoFrame(&t.rt, None, &dst, None) }.ok()?;
        if let Some(m) = &gpu.mt {
            unsafe { m.Enter() };
        }
        let out = (|| unsafe {
            gpu.ctx.CopyResource(&t.staging, &t.rt);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.ctx.Map(&t.staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).ok()?;
            let row = (t.w * 4) as usize;
            let mut bytes = vec![0u8; row * t.h as usize];
            let src = map.pData as *const u8;
            for y in 0..t.h as usize {
                std::ptr::copy_nonoverlapping(src.add(y * map.RowPitch as usize), bytes.as_mut_ptr().add(y * row), row);
            }
            gpu.ctx.Unmap(&t.staging, 0);
            for px in bytes.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Some(Frame { w: t.w, h: t.h, bytes })
        })();
        if let Some(m) = &gpu.mt {
            unsafe { m.Leave() };
        }
        out
    }

    /// S_OK only when a new frame is ready (S_FALSE: none since the last tick).
    fn new_frame(e: &IMFMediaEngine) -> bool {
        let mut pts = 0i64;
        let hr = unsafe { (Interface::vtable(e).OnVideoStreamTick)(Interface::as_raw(e), &mut pts) };
        hr == S_OK
    }

    fn fit(native: (u32, u32), want: (u32, u32)) -> (u32, u32) {
        let (nw, nh) = (native.0.max(1), native.1.max(1));
        let (ww, wh) = (want.0.max(16), want.1.max(16));
        let s = (ww as f64 / nw as f64).min(wh as f64 / nh as f64).min(1.0);
        (((nw as f64 * s).round() as u32).max(2), ((nh as f64 * s).round() as u32).max(2))
    }

    fn url(path: &Path) -> BSTR {
        BSTR::from(path.to_string_lossy().as_ref())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run(
        path: &Path,
        autoplay: bool,
        muted: bool,
        looped: bool,
        rate: f64,
        size: (u32, u32),
        rx: Receiver<Cmd>,
        st: &Arc<Mutex<Status>>,
        mut wake: WakeTx<()>,
    ) -> Result<(), u16> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        startup();
        let gpu = device().ok_or(5u16)?;
        let (e, _mgr) = engine(&gpu).map_err(|_| 5u16)?;
        unsafe {
            let _ = e.SetMuted(muted);
            let _ = e.SetLoop(looped);
            let _ = e.SetDefaultPlaybackRate(rate);
            let _ = e.SetPlaybackRate(rate);
            let _ = e.SetAutoPlay(autoplay);
            e.SetSource(&url(path)).map_err(|_| 4u16)?;
            let _ = e.Load();
        }
        let mut want = size;
        let mut tg: Option<Targets> = None;
        let mut last_sent = Instant::now() - Duration::from_secs(1);
        let mut last_time = -1.0f64;
        let mut last_paused = !autoplay;
        let result = loop {
            // commands
            loop {
                match rx.try_recv() {
                    Ok(c) => unsafe {
                        match c {
                            Cmd::Play => {
                                if e.IsEnded().as_bool() {
                                    let _ = e.SetCurrentTime(0.0);
                                }
                                let _ = e.Play();
                            }
                            Cmd::Pause => {
                                let _ = e.Pause();
                            }
                            Cmd::Seek(t) => {
                                let _ = e.SetCurrentTime(t);
                            }
                            Cmd::Rate(r) => {
                                let _ = e.SetDefaultPlaybackRate(r);
                                let _ = e.SetPlaybackRate(r);
                            }
                            Cmd::Muted(m) => {
                                let _ = e.SetMuted(m);
                            }
                            Cmd::Loop(l) => {
                                let _ = e.SetLoop(l);
                            }
                            Cmd::Size(w, h) => want = (w, h),
                        }
                    },
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        unsafe {
                            let _ = e.Shutdown();
                        }
                        return Ok(());
                    }
                }
            }
            // an error ends playback
            if let Ok(err) = unsafe { e.GetError() } {
                let code = unsafe { err.GetErrorCode() };
                if code != 0 {
                    break Err(code);
                }
            }
            let mut changed = false;
            let mut frame = None;
            let has_video = unsafe { e.HasVideo().as_bool() };
            if has_video && new_frame(&e) {
                let mut nw = 0u32;
                let mut nh = 0u32;
                if unsafe { e.GetNativeVideoSize(Some(&mut nw), Some(&mut nh)) }.is_ok() && nw > 0 && nh > 0 {
                    let (w, h) = fit((nw, nh), want);
                    if tg.as_ref().is_none_or(|t| t.w != w || t.h != h) {
                        tg = targets(&gpu, w, h);
                    }
                    if let Some(t) = &tg {
                        frame = grab(&gpu, &e, t);
                    }
                }
            }
            let (paused, ended, time, duration) =
                unsafe { (e.IsPaused().as_bool(), e.IsEnded().as_bool(), e.GetCurrentTime(), e.GetDuration()) };
            let ready = unsafe { e.GetReadyState() } >= 1;
            if let Ok(mut s) = st.lock() {
                if let Some(f) = frame {
                    s.frame = Some(f);
                    s.frames += 1;
                    changed = true;
                }
                s.paused = paused || ended;
                s.ended = ended;
                s.time = time;
                if duration.is_finite() && duration > 0.0 {
                    s.duration = duration;
                }
                s.has_video = has_video;
                s.ready = ready;
            }
            // time moves the playhead: about 30 a second while playing, at once on a state change
            if paused != last_paused || ((time - last_time).abs() > 0.001 && last_sent.elapsed() > Duration::from_millis(33)) {
                changed = true;
            }
            if changed {
                last_paused = paused;
                last_time = time;
                last_sent = Instant::now();
                if wake.try_send(()).is_err() && wake.is_closed() {
                    unsafe {
                        let _ = e.Shutdown();
                    }
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(if paused { 8 } else { 2 }));
        };
        unsafe {
            let _ = e.Shutdown();
        }
        result
    }

    pub fn filmstrip(path: &Path, n: usize, h: u32, out: &futures::channel::mpsc::UnboundedSender<(usize, Frame)>) -> Result<(), ()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        startup();
        let gpu = device().ok_or(())?;
        let (e, _mgr) = engine(&gpu).map_err(|_| ())?;
        unsafe {
            let _ = e.SetMuted(true);
            let _ = e.SetAutoPlay(false);
            e.SetSource(&url(path)).map_err(|_| ())?;
            let _ = e.Load();
        }
        let wait = |cond: &dyn Fn() -> bool, ms: u64| {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until {
                if cond() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        };
        let ok = wait(&|| unsafe { e.GetReadyState() } >= 2 || unsafe { e.GetError() }.is_ok_and(|x| unsafe { x.GetErrorCode() } != 0), 8000);
        let dur = unsafe { e.GetDuration() };
        let mut nw = 0u32;
        let mut nh = 0u32;
        let sized = unsafe { e.GetNativeVideoSize(Some(&mut nw), Some(&mut nh)) }.is_ok() && nw > 0 && nh > 0;
        if !ok || !sized || !dur.is_finite() || dur <= 0.0 {
            unsafe {
                let _ = e.Shutdown();
            }
            return Err(());
        }
        let w = ((h as u64 * nw as u64) / nh as u64).max(1) as u32;
        let t = targets(&gpu, w, h).ok_or(())?;
        // a paused engine presents nothing after a seek, so it plays (muted) and jumps from one
        // point to the next, taking the first frame drawn at each
        unsafe {
            let _ = e.Play();
        }
        for i in 0..n {
            if out.is_closed() {
                break;
            }
            let at = dur * (i as f64 + 0.5) / n as f64;
            unsafe {
                let _ = e.SetCurrentTime(at);
            }
            wait(&|| !unsafe { e.IsSeeking() }.as_bool(), 3000);
            // drain the frame from before the seek, then take the one after it
            let drawn = wait(&|| new_frame(&e) && unsafe { e.GetCurrentTime() } >= at - 0.25, 1500);
            if drawn && let Some(f) = grab(&gpu, &e, &t) {
                let _ = out.unbounded_send((i, f));
            }
        }
        unsafe {
            let _ = e.Shutdown();
        }
        Ok(())
    }

    pub fn hevc_decoder() -> bool {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        startup();
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_HEVC };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        let ok = unsafe { MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None, &mut list, &mut n) }.is_ok();
        if !list.is_null() {
            for i in 0..n as usize {
                unsafe { std::ptr::drop_in_place(list.add(i)) };
            }
            unsafe { CoTaskMemFree(Some(list as *const c_void)) };
        }
        ok && n > 0
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    #[allow(clippy::too_many_arguments)]
    pub fn run(_: &Path, _: bool, _: bool, _: bool, _: f64, _: (u32, u32), _: Receiver<Cmd>, _: &Arc<Mutex<Status>>, _: WakeTx<()>) -> Result<(), u16> {
        Err(4)
    }
    pub fn filmstrip(_: &Path, _: usize, _: u32, _: &futures::channel::mpsc::UnboundedSender<(usize, Frame)>) -> Result<(), ()> {
        Err(())
    }
    pub fn hevc_decoder() -> bool {
        false
    }
}
