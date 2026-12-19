//! Presentation: the hardware decoder's pictures are copied into D3D11 textures by its backend
//! (`gpu::hw::D3d11Copy`); D3D11 decode pictures are sampled in place. Drawn NV12 -> RGB on a
//! waitable, tearing flip-model swap chain.

use gpu::d3d11::d3d::{DeviceParts, borrowed};
use gpu::d3d11::d3d_decoder::MtGuard;
use gpu::hw::{D3d11Copy, DecodeStatus, DevPtr, Plane, PlaneSet, Status, SyncToken};
use crate::decoder::{
    GpuShared, PicItem, PictureSink, SURF_FREE, SURF_MAPPING, SURF_QUEUED, VideoFormat,
};
use crate::frame::*;
use crate::log::{Ev, EvSrc, hot_event, hr_text};
use crate::options::{GpuWait, Keepalive, Options, PresentMode, PresentThread, Sync};
use crate::precise_sleep::PreciseSleeper;
use crate::qpc::{freq, qpc, us_to_ticks};
use crate::spsc::SpscRing;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::*;
use windows::core::{Interface, PCWSTR};

static VS_MAIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present_vs.cso"));
static PS_MAIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present_ps.cso"));
static PS_PROBE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present_probe_ps.cso"));
static PS_ARRAY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/present_array_ps.cso"));

const SETS: usize = 3;

#[derive(Default)]
pub struct PresenterStats {
    pub presented: AtomicU64,
    pub stale_skipped: AtomicU64,
    pub map_errors: AtomicU64,
    pub copy_errors: AtomicU64,
    pub status_errors: AtomicU64,
    pub flips_matched: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
}

pub struct PresenterShared {
    pub ring: SpscRing<PicItem, 64>,
    pub pushed: AtomicU64,
    pub processed: AtomicU64,
    pub stop: AtomicBool,
    pub closed: AtomicBool,
    pub client_w: AtomicU32,
    pub client_h: AtomicU32,
    pub stats: PresenterStats,
    fmt_gen: AtomicU32,
    pending_fmt: Mutex<(VideoFormat, Option<SendTex>)>,
    hwnd: AtomicU64,
    ui_thread_id: AtomicU32,
    /// The copy queue, for the decode thread's drain before a reconfigure.
    sync: Mutex<SyncToken>,
    inline: bool,
    late_yield: bool,
    gpu: Arc<GpuShared>,
    on_close: Option<Callback>,
    log: Option<LogSink>,
}

pub type Callback = Arc<dyn Fn() + Send + std::marker::Sync>;
pub type LogSink = Arc<dyn Fn(&str) + Send + std::marker::Sync>;

/// The presenter's window as another feature (AirPlay) wants it.
#[derive(Clone)]
pub struct WindowSpec {
    pub title: String,
    /// Runs when the user closes the window (close box or Esc) and when the presenter cannot
    /// go on; None: the screen mirror's `request_quit`.
    pub on_close: Option<Callback>,
    /// Takes the presenter's error lines; None: the screen mirror's log.
    pub log: Option<LogSink>,
}

impl Default for WindowSpec {
    fn default() -> Self {
        WindowSpec {
            title: "ContinuityScreen".into(),
            on_close: None,
            log: None,
        }
    }
}

/// How an embedded presenter shows its swap chain in the host's window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedKind {
    /// A composition swap chain the host puts in its DirectComposition tree.
    Composition,
    /// A flip-model swap chain on a child window the host owns.
    ChildHwnd,
}

/// A window that shows the presenter's picture instead of the presenter's own window (the
/// mirror window). While one is set with [`set_embed`], the next presenter created with a window
/// draws into it, if the host is free.
pub trait EmbedHost: Send + std::marker::Sync {
    fn kind(&self) -> EmbedKind;
    /// Takes the host for this presenter; false when it already shows another. The host keeps
    /// `sh.client_w/client_h` at its picture area's size from here on.
    fn claim(&self, sh: &Arc<PresenterShared>) -> bool;
    /// ChildHwnd: the window to present into.
    fn hwnd(&self) -> isize;
    /// Composition: show this swap chain. Once, from the presenter's thread.
    fn attach(&self, sc: &IDXGISwapChain1);
    /// The presenter is gone: drop its picture and free the host.
    fn release(&self);
    /// The picture's size (it swaps when the phone rotates).
    fn video_size(&self, w: u32, h: u32);
}

static EMBED: Mutex<Option<Arc<dyn EmbedHost>>> = Mutex::new(None);

/// Sets or clears the window that new presenters draw into.
pub fn set_embed(h: Option<Arc<dyn EmbedHost>>) {
    *EMBED.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

fn claim_embed(sh: &Arc<PresenterShared>) -> Option<Arc<dyn EmbedHost>> {
    let h = EMBED.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    h.claim(sh).then_some(h)
}

impl PresenterShared {
    fn close_requested(&self) {
        match &self.on_close {
            Some(f) => f(),
            None => crate::log::request_quit(),
        }
    }
    fn error(&self, msg: &str) {
        match &self.log {
            Some(f) => f(msg),
            None => crate::error!("{msg}"),
        }
    }
}

#[derive(Clone)]
struct SendTex(ID3D11Texture2D);
unsafe impl Send for SendTex {}

#[derive(Clone, Copy)]
enum Src {
    Set(usize),
    Slice(usize, u64),
}

#[derive(Default)]
struct TexSet {
    y: Option<ID3D11Texture2D>,
    uv: Option<ID3D11Texture2D>,
    srv_y: Option<ID3D11ShaderResourceView>,
    srv_uv: Option<ID3D11ShaderResourceView>,
    h_y: HANDLE,
    h_uv: HANDLE,
    /// The planes as the decoder's backend sees them, and the copy's timing.
    cu: Option<Box<dyn PlaneSet>>,
    read_done_value: u64,
}


#[derive(Default)]
struct RecentMin {
    v: [u64; 32],
    n: u32,
}

impl RecentMin {
    fn add(&mut self, d: u64) {
        self.v[(self.n & 31) as usize] = d;
        self.n += 1;
    }
    fn min(&self) -> u64 {
        let k = self.n.min(32) as usize;
        if k < 4 {
            return 0;
        }
        *self.v[..k].iter().min().unwrap()
    }
}

#[derive(Clone, Copy, Default)]
struct FlipSample {
    present_count: u32,
    sync_qpc: u64,
    mode: u32,
}

pub struct PresenterBack {
    opt: Options,
    gpu: Arc<GpuShared>,
    trace: Arc<crate::frame::TraceRing>,
    sh: Arc<PresenterShared>,
    desc: String,
    ui_thread: Option<std::thread::JoinHandle<()>>,
    factory: IDXGIFactory2,
    dev: ID3D11Device5,
    ctx: ID3D11DeviceContext4,
    sc: Option<IDXGISwapChain3>,
    media: Option<IDXGISwapChainMedia>,
    waitable: HANDLE,
    tearing: bool,
    sc_flags: u32,
    rtv: Option<ID3D11RenderTargetView>,
    bb_w: u32,
    bb_h: u32,
    vp: D3D11_VIEWPORT,
    vs: Option<ID3D11VertexShader>,
    ps: Option<ID3D11PixelShader>,
    ps_probe: Option<ID3D11PixelShader>,
    ps_array: Option<ID3D11PixelShader>,
    cb_crop: Option<ID3D11Buffer>,
    slice_srv: Vec<[Option<ID3D11ShaderResourceView>; 2]>,
    slice_tex: Option<ID3D11Texture2D>,
    mt: Option<ID3D11Multithread>,
    last_slice: Option<(usize, u64)>,
    staging: Option<ID3D11Texture2D>,
    checksums: Option<Vec<(u64, u64)>>,
    taken: u64,
    sampler: Option<ID3D11SamplerState>,
    cb_color: Option<ID3D11Buffer>,
    cb_probe: Option<ID3D11Buffer>,
    write_fence: Option<ID3D11Fence>,
    read_fence: Option<ID3D11Fence>,
    h_write_fence: HANDLE,
    h_read_fence: HANDLE,
    write_value: u64,
    read_value: u64,
    done_fence: Option<ID3D11Fence>,
    done_value: u64,
    flush_before_present: bool,
    /// The backend's copy queue, done event and fence imports, once its pictures are shown.
    hwc: Option<Box<dyn D3d11Copy>>,
    /// The copy runs on this device into textures the planes own (host-memory pictures).
    attached: bool,
    sets: [TexSet; SETS],
    next_set: usize,
    tex_w: u32,
    tex_h: u32,
    fmt: VideoFormat,
    decode_dur: RecentMin,
    copy_dur: RecentMin,
    sleeper: PreciseSleeper,
    pending: [FrameRecord; SETS],
    pending_valid: [bool; SETS],
    flips: [FlipSample; 64],
    flip_n: u32,
    last_presented_set: usize,
    event: HANDLE,
    embed: Option<Arc<dyn EmbedHost>>,
}

// The back end is used by one thread at a time (the present thread, or T0 when inline).
unsafe impl Send for PresenterBack {}

const NONE_SET: usize = usize::MAX;

pub struct PresenterFront {
    pub sh: Arc<PresenterShared>,
}

impl PictureSink for PresenterFront {
    fn drain(&mut self) {
        drain_shared(&self.sh);
    }
    fn on_format(&mut self, f: &VideoFormat, array: Option<&ID3D11Texture2D>) {
        set_format(&self.sh, f, array);
    }
    fn on_picture(&mut self, item: &PicItem) {
        if !self.sh.ring.push(*item) {
            if item.surf_gen != 0
                && let Some(s) = self.sh.gpu.surf.get(item.pic_idx)
            {
                s.store(item.surf_gen << 2 | SURF_FREE, Ordering::Release);
            }
            hot_event(EvSrc::Ingest, Ev::PicRingFull, 0, 0);
            if !self.sh.late_yield {
                self.sh.gpu.frame_end();
            }
            return;
        }
        self.sh.pushed.fetch_add(1, Ordering::Relaxed);
        self.sh.ring.notify();
    }
    fn backlog(&self) -> bool {
        !self.sh.ring.empty_approx()
    }
}

/// Finishes every queued picture before the decoder is reconfigured (reconfiguring under a map is UB).
fn drain_shared(sh: &PresenterShared) {
    if !sh.inline {
        let want = sh.pushed.load(Ordering::Relaxed);
        // bounded only as a last resort against a wedged GPU; normally microseconds
        let end = qpc() + 5 * freq();
        while sh.processed.load(Ordering::Acquire) < want
            && !sh.stop.load(Ordering::Relaxed)
            && qpc() < end
        {
            std::thread::yield_now();
        }
        if sh.processed.load(Ordering::Acquire) < want {
            sh.error("format change: presenter did not drain within 5 s");
        }
    }
    // copies still reading decoder memory
    let t = *sh.sync.lock().unwrap_or_else(|e| e.into_inner());
    t.sync();
}

fn set_format(sh: &PresenterShared, f: &VideoFormat, array: Option<&ID3D11Texture2D>) {
    *sh.pending_fmt.lock().unwrap_or_else(|e| e.into_inner()) =
        (*f, array.map(|t| SendTex(t.clone())));
    sh.fmt_gen.store(f.generation, Ordering::Release);
}

impl PictureSink for PresenterBack {
    fn drain(&mut self) {
        drain_shared(&self.sh);
    }
    fn on_format(&mut self, f: &VideoFormat, array: Option<&ID3D11Texture2D>) {
        set_format(&self.sh, f, array);
    }
    fn on_picture(&mut self, item: &PicItem) {
        let mut it = *item;
        self.process(&mut it);
    }
    fn backlog(&self) -> bool {
        !self.sh.ring.empty_approx()
    }
}

unsafe extern "system" fn wnd_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::*;
    // the UI thread holds an Arc of it for the window's lifetime
    let sh = unsafe { GetWindowLongPtrW(h, GWLP_USERDATA) } as *const PresenterShared;
    let close = || {
        if let Some(sh) = unsafe { sh.as_ref() } {
            sh.closed.store(true, Ordering::SeqCst);
            sh.close_requested();
        } else {
            crate::log::request_quit();
        }
    };
    match m {
        WM_CLOSE => {
            close();
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if w.0 == windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0 as usize {
                close();
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1), // never let GDI paint over the swap chain
        WM_SETCURSOR if (l.0 as u32 & 0xFFFF) == HTCLIENT => {
            unsafe { SetCursor(None) };
            return LRESULT(1);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// `want` < 0: the foreground window's monitor, else the primary.
fn pick_monitor(want: i32) -> Option<RECT> {
    use windows::Win32::Graphics::Gdi::*;
    if want < 0 {
        unsafe {
            let fg = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            let hm = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !hm.is_invalid() && GetMonitorInfoW(hm, &mut mi).as_bool() {
                return Some(mi.rcMonitor);
            }
        }
    }
    struct Pick {
        want: i32,
        idx: i32,
        rc: Option<RECT>,
    }
    unsafe extern "system" fn enum_cb(
        hm: HMONITOR,
        _: HDC,
        _: *mut RECT,
        p: LPARAM,
    ) -> windows::core::BOOL {
        let mp = unsafe { &mut *(p.0 as *mut Pick) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let _ = GetMonitorInfoW(hm, &mut mi);
        }
        let primary =
            (mi.dwFlags & windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY) != 0;
        if (mp.want < 0 && primary) || mp.want == mp.idx {
            mp.rc = Some(mi.rcMonitor);
            return false.into();
        }
        mp.idx += 1;
        true.into()
    }
    let mut p = Pick {
        want,
        idx: 0,
        rc: None,
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_cb),
            LPARAM(&mut p as *mut Pick as isize),
        );
    }
    p.rc
}

fn ui_loop(
    sh: Arc<PresenterShared>,
    monitor: i32,
    windowed: bool,
    title: String,
    ready: std::sync::mpsc::Sender<()>,
) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;
    unsafe {
        // a DPI-virtualised window gets a scaled swap chain DWM must compose (no direct flip)
        let _ = windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
        sh.ui_thread_id
            .store(GetCurrentThreadId(), Ordering::SeqCst);
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("ContinuityScreenWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mon = pick_monitor(monitor).unwrap_or(RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        });
        let title_w: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let mut style = WS_POPUP | WS_VISIBLE;
        let mut r = mon;
        if windowed {
            style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            let h = (mon.bottom - mon.top) * 85 / 100;
            let w = h * 9 / 19;
            r = RECT {
                left: mon.left + 80,
                top: mon.top + 40,
                right: mon.left + 80 + w,
                bottom: mon.top + 40 + h,
            };
            let _ = AdjustWindowRect(&mut r, style, false);
        }
        let hwnd = CreateWindowExW(
            if windowed {
                WINDOW_EX_STYLE(0)
            } else {
                WS_EX_TOPMOST
            },
            class,
            PCWSTR(title_w.as_ptr()),
            style,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(inst.into()),
            None,
        );
        let update_client = |hwnd: HWND| {
            let mut c = RECT::default();
            if GetClientRect(hwnd, &mut c).is_ok() {
                sh.client_w
                    .store((c.right - c.left) as u32, Ordering::Relaxed);
                sh.client_h
                    .store((c.bottom - c.top) as u32, Ordering::Relaxed);
            }
        };
        if let Ok(hwnd) = hwnd {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                Arc::as_ptr(&sh) as isize,
            );
            update_client(hwnd);
            sh.hwnd.store(hwnd.0 as u64, Ordering::SeqCst);
        }
        let _ = ready.send(());
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if let Ok(h) = hwnd {
                update_client(h);
            }
        }
        if let Ok(h) = hwnd {
            let _ = DestroyWindow(h);
        }
    }
}

impl PresenterBack {
    pub fn new(
        o: &Options,
        gpu: Arc<GpuShared>,
        trace: Arc<TraceRing>,
    ) -> Result<PresenterBack, String> {
        Self::with_window(o, gpu, trace, WindowSpec::default())
    }

    /// `new` with the window's title, close action and error log chosen by the caller.
    pub fn with_window(
        o: &Options,
        gpu: Arc<GpuShared>,
        trace: Arc<TraceRing>,
        win: WindowSpec,
    ) -> Result<PresenterBack, String> {
        let sh = Arc::new(PresenterShared {
            ring: SpscRing::new(),
            pushed: AtomicU64::new(0),
            processed: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            client_w: AtomicU32::new(0),
            client_h: AtomicU32::new(0),
            stats: PresenterStats::default(),
            fmt_gen: AtomicU32::new(0),
            pending_fmt: Mutex::new((VideoFormat::default(), None)),
            hwnd: AtomicU64::new(0),
            ui_thread_id: AtomicU32::new(0),
            sync: Mutex::new(SyncToken::NONE),
            inline: o.present_thread == PresentThread::Inline,
            late_yield: o.keepalive_late_yield,
            gpu: gpu.clone(),
            on_close: win.on_close.clone(),
            log: win.log.clone(),
        });
        let (factory, dev, ctx, tearing, desc, flush_before_present) = create_device(&gpu)?;
        let event = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("CreateEvent: {e}"))?;
        let mut p = PresenterBack {
            opt: o.clone(),
            gpu: gpu.clone(),
            trace,
            sh: sh.clone(),
            desc,
            ui_thread: None,
            factory,
            dev,
            ctx,
            sc: None,
            media: None,
            waitable: HANDLE::default(),
            tearing,
            sc_flags: 0,
            rtv: None,
            bb_w: 0,
            bb_h: 0,
            vp: D3D11_VIEWPORT::default(),
            vs: None,
            ps: None,
            ps_probe: None,
            ps_array: None,
            cb_crop: None,
            slice_srv: Vec::new(),
            slice_tex: None,
            mt: None,
            last_slice: None,
            staging: None,
            checksums: None,
            taken: 0,
            sampler: None,
            cb_color: None,
            cb_probe: None,
            write_fence: None,
            read_fence: None,
            h_write_fence: HANDLE::default(),
            h_read_fence: HANDLE::default(),
            write_value: 0,
            read_value: 0,
            done_fence: None,
            done_value: 0,
            flush_before_present,
            hwc: None,
            attached: false,
            sets: Default::default(),
            next_set: 0,
            tex_w: 0,
            tex_h: 0,
            fmt: VideoFormat::default(),
            decode_dur: RecentMin::default(),
            copy_dur: RecentMin::default(),
            sleeper: PreciseSleeper::new(),
            pending: [FrameRecord::default(); SETS],
            pending_valid: [false; SETS],
            flips: [FlipSample::default(); 64],
            flip_n: 0,
            last_presented_set: NONE_SET,
            event,
            embed: None,
        };
        p.init_d3d_objects()?;
        let copy_desc = if gpu.hw().is_some() {
            p.init_hw_copy()?
        } else {
            "no hardware copy queue until a vendor decoder fallback".to_string()
        };

        let embed = if o.show_window { claim_embed(&sh) } else { None };
        if let Some(h) = embed {
            if h.kind() == EmbedKind::ChildHwnd {
                sh.hwnd.store(h.hwnd() as u64, Ordering::SeqCst);
            }
            p.embed = Some(h.clone());
            if let Err(e) = p.create_swap_chain() {
                h.release();
                p.embed = None;
                return Err(e);
            }
        } else if o.show_window {
            let (tx, rx) = std::sync::mpsc::channel();
            let sh2 = sh.clone();
            let (mon, windowed, title) = (o.monitor, o.windowed, win.title.clone());
            p.ui_thread = Some(
                std::thread::Builder::new()
                    .name("ui".into())
                    .spawn(move || ui_loop(sh2, mon, windowed, title, tx))
                    .map_err(|e| e.to_string())?,
            );
            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
            if sh.hwnd.load(Ordering::SeqCst) == 0 {
                return Err("window creation failed".into());
            }
            p.create_swap_chain()?;
        }
        p.desc += &format!(
            ", sync {}, {}, {} present thread",
            match o.sync {
                Sync::Fence => "D3D11 fence (GPU-side wait, no CPU in the loop)",
                Sync::CpuWait => "CPU wait on the copy's event",
                _ => "legacy per-frame texture map",
            },
            copy_desc,
            if o.present_thread == PresentThread::Inline {
                "inline"
            } else {
                "separate"
            }
        );
        Ok(p)
    }

    fn init_hw_copy(&mut self) -> Result<String, String> {
        let o = self.opt.clone();
        let g = self.gpu.device().cloned().ok_or("no hardware device")?;
        let _cur = g.enter();
        let (least, greatest) = g.queue_priority_range();
        let mut cs = g.clone().d3d11_copy(o.high_priority_stream, o.gpu_wait == GpuWait::Block)?;
        self.attached = cs.attach(&self.dev, &self.ctx);
        let prio = cs.priority();
        *self.sh.sync.lock().unwrap_or_else(|e| e.into_inner()) = cs.sync_token();
        let cs = self.hwc.insert(cs);
        if self.attached {
            return Ok(format!("{} pictures uploaded on the presenter's device", g.backend().name));
        }
        unsafe {
            if o.sync == Sync::Fence {
                let mut wf: Option<ID3D11Fence> = None;
                let mut rf: Option<ID3D11Fence> = None;
                let made = self
                    .dev
                    .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut wf)
                    .is_ok()
                    && self
                        .dev
                        .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut rf)
                        .is_ok();
                let hw = wf.as_ref().filter(|_| made).and_then(|f| {
                    f.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
                        .ok()
                });
                let hr = rf.as_ref().filter(|_| made).and_then(|f| {
                    f.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
                        .ok()
                });
                let (Some(hw), Some(hr)) = (hw, hr) else {
                    return Err(
                        "shared ID3D11Fence creation failed (use --sync cpuwait or legacy)".into(),
                    );
                };
                self.write_fence = wf;
                self.read_fence = rf;
                self.h_write_fence = hw;
                self.h_read_fence = hr;
                cs.import_fences(hw.0, hr.0)?;
            }
        }
        Ok(format!(
            "{} copy queue priority {prio} (range {least}..{greatest}) in the shared device",
            g.backend().name
        ))
    }

    fn init_d3d_objects(&mut self) -> Result<(), String> {
        let o = self.opt.clone();
        unsafe {
            if o.keepalive == Keepalive::Yield {
                let mut f: Option<ID3D11Fence> = None;
                if self
                    .dev
                    .CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f)
                    .is_ok()
                    && let Some(f) = f
                {
                    self.gpu.set_gpu_done_fence(f.clone());
                    self.done_fence = Some(f);
                }
            }
            if o.sync == Sync::CpuWait {
                let mut f: Option<ID3D11Fence> = None;
                let _ = self.dev.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f); // texture-set reuse guard
                self.read_fence = f;
            } else if o.sync == Sync::KeyedMutex {
                return Err(
                    "--sync keyedmutex is not implemented yet (fence, cpuwait, legacy are)".into(),
                );
            }
            if self
                .dev
                .CreateVertexShader(VS_MAIN, None, Some(&mut self.vs))
                .is_err()
                || self
                    .dev
                    .CreatePixelShader(PS_MAIN, None, Some(&mut self.ps))
                    .is_err()
                || self
                    .dev
                    .CreatePixelShader(PS_PROBE, None, Some(&mut self.ps_probe))
                    .is_err()
                || self
                    .dev
                    .CreatePixelShader(PS_ARRAY, None, Some(&mut self.ps_array))
                    .is_err()
            {
                return Err("shader creation failed".into());
            }
            let smp = D3D11_SAMPLER_DESC {
                Filter: if o.point_sample {
                    D3D11_FILTER_MIN_MAG_MIP_POINT
                } else {
                    D3D11_FILTER_MIN_MAG_MIP_LINEAR
                },
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: D3D11_FLOAT32_MAX,
                ..Default::default()
            };
            let _ = self.dev.CreateSamplerState(&smp, Some(&mut self.sampler));
            let mut bd = D3D11_BUFFER_DESC {
                ByteWidth: 64,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let _ = self.dev.CreateBuffer(&bd, None, Some(&mut self.cb_color));
            bd.ByteWidth = 16;
            let _ = self.dev.CreateBuffer(&bd, None, Some(&mut self.cb_probe));
            bd.ByteWidth = 32;
            let _ = self.dev.CreateBuffer(&bd, None, Some(&mut self.cb_crop));
        }
        self.update_color_constants(&VideoFormat::default());
        Ok(())
    }

    /// The copy queue for hardware-decoded pictures (created once).
    pub fn ensure_hw_copy(&mut self) -> Result<(), String> {
        if self.hwc.is_some() {
            return Ok(());
        }
        let d = self.init_hw_copy()?;
        self.desc += &format!(", {d}");
        Ok(())
    }

    pub fn shared(&self) -> &Arc<PresenterShared> {
        &self.sh
    }
    pub fn describe(&self) -> &str {
        &self.desc
    }
    pub fn stats(&self) -> &PresenterStats {
        &self.sh.stats
    }
    pub fn device(&self) -> (&ID3D11Device5, &ID3D11DeviceContext4) {
        (&self.dev, &self.ctx)
    }
    pub fn enable_checksums(&mut self) {
        self.checksums = Some(Vec::new());
    }
    pub fn take_checksums(&mut self) -> Vec<u64> {
        self.take_checksum_records()
            .into_iter()
            .map(|(_, h)| h)
            .collect()
    }
    pub fn take_checksum_records(&mut self) -> Vec<(u64, u64)> {
        self.checksums.take().unwrap_or_default()
    }

    fn create_swap_chain(&mut self) -> Result<(), String> {
        let hwnd = HWND(self.sh.hwnd.load(Ordering::SeqCst) as *mut c_void);
        let cw = self.sh.client_w.load(Ordering::Relaxed);
        let ch = self.sh.client_h.load(Ordering::Relaxed);
        self.sc_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32
            | if self.tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
            } else {
                0
            };
        let sd = DXGI_SWAP_CHAIN_DESC1 {
            Width: cw.max(1),
            Height: ch.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: self.opt.backbuffers,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: self.sc_flags,
            ..Default::default()
        };
        let composition = self
            .embed
            .as_ref()
            .is_some_and(|h| h.kind() == EmbedKind::Composition);
        let mut sd = sd;
        unsafe {
            let sc1 = if composition {
                match self.factory.CreateSwapChainForComposition(&self.dev, &sd, None) {
                    Ok(s) => s,
                    // some drivers refuse tearing on a composition swap chain
                    Err(_) if self.tearing => {
                        self.tearing = false;
                        self.sc_flags &= !(DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32);
                        sd.Flags = self.sc_flags;
                        self.factory
                            .CreateSwapChainForComposition(&self.dev, &sd, None)
                            .map_err(|e| {
                                format!("CreateSwapChainForComposition failed: {}", hr_text(e.code()))
                            })?
                    }
                    Err(e) => {
                        return Err(format!(
                            "CreateSwapChainForComposition failed: {}",
                            hr_text(e.code())
                        ));
                    }
                }
            } else {
                self.factory
                    .CreateSwapChainForHwnd(&self.dev, hwnd, &sd, None, None)
                    .map_err(|e| format!("CreateSwapChainForHwnd failed: {}", hr_text(e.code())))?
            };
            let sc: IDXGISwapChain3 = sc1
                .cast()
                .map_err(|e| format!("swap chain: {}", hr_text(e.code())))?;
            if !composition {
                let _ = self.factory.MakeWindowAssociation(
                    hwnd,
                    DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES,
                );
            }
            let _ = sc.SetMaximumFrameLatency(1);
            self.waitable = sc.GetFrameLatencyWaitableObject();
            self.media = sc.cast::<IDXGISwapChainMedia>().ok();
            self.bb_w = sd.Width;
            self.bb_h = sd.Height;
            if let Ok(bb) = sc.GetBuffer::<ID3D11Texture2D>(0) {
                let _ = self
                    .dev
                    .CreateRenderTargetView(&bb, None, Some(&mut self.rtv));
            }
            if let Some(rtv) = &self.rtv {
                self.ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            WaitForSingleObjectEx(self.waitable, 1000, true);
            let _ = sc.Present(
                0,
                if self.tearing {
                    DXGI_PRESENT_ALLOW_TEARING
                } else {
                    DXGI_PRESENT(0)
                },
            );
            if composition && let Some(h) = &self.embed {
                h.attach(&sc1);
            }
            self.sc = Some(sc);
        }
        self.desc += &format!(
            ", {}swap chain {}x{} flip-discard x{}, waitable, max latency 1{}",
            match self.embed.as_ref().map(|h| h.kind()) {
                Some(EmbedKind::Composition) => "composition ",
                Some(EmbedKind::ChildHwnd) => "child window ",
                None => "",
            },
            self.bb_w,
            self.bb_h,
            sd.BufferCount,
            if self.tearing { ", tearing" } else { "" }
        );
        Ok(())
    }

    fn resize_if_needed(&mut self) {
        let (w, h) = (
            self.sh.client_w.load(Ordering::Relaxed),
            self.sh.client_h.load(Ordering::Relaxed),
        );
        let Some(sc) = &self.sc else { return };
        if w == 0 || h == 0 || (w == self.bb_w && h == self.bb_h) {
            return;
        }
        self.rtv = None;
        unsafe {
            self.ctx.OMSetRenderTargets(None, None);
            self.ctx.Flush();
            if sc
                .ResizeBuffers(
                    0,
                    w,
                    h,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(self.sc_flags as i32),
                )
                .is_err()
            {
                return;
            }
            if let Ok(bb) = sc.GetBuffer::<ID3D11Texture2D>(0) {
                let _ = self
                    .dev
                    .CreateRenderTargetView(&bb, None, Some(&mut self.rtv));
            }
        }
        self.bb_w = w;
        self.bb_h = h;
        self.compute_viewport();
    }

    fn compute_viewport(&mut self) {
        if self.tex_w == 0 || self.tex_h == 0 || self.bb_w == 0 || self.bb_h == 0 {
            return;
        }
        // the mirror window sizes its screen to the stream's aspect: fill it edge to edge (the
        // rounding left is under a pixel), never a letterbox line under the rounded clip. Until
        // it has (or for a stream no phone could send) the picture keeps its shape.
        let off = (self.bb_w as f64 * self.tex_h as f64) / (self.bb_h as f64 * self.tex_w as f64);
        if self.embed.is_some() && (off - 1.0).abs() < 0.02 {
            self.vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.bb_w as f32,
                Height: self.bb_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            return;
        }
        let mut s =
            (self.bb_w as f64 / self.tex_w as f64).min(self.bb_h as f64 / self.tex_h as f64);
        if self.opt.point_sample && s >= 1.0 {
            s = s.floor();
        }
        let (w, h) = (self.tex_w as f64 * s, self.tex_h as f64 * s);
        self.vp = D3D11_VIEWPORT {
            TopLeftX: ((self.bb_w as f64 - w) / 2.0).floor() as f32,
            TopLeftY: ((self.bb_h as f64 - h) / 2.0).floor() as f32,
            Width: w as f32,
            Height: h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
    }

    fn update_color_constants(&mut self, f: &VideoFormat) {
        let (mut kr, mut kb) = (0.2126f64, 0.0722f64); // BT.709
        if f.matrix == 5 || f.matrix == 6 || (f.matrix == 2 && f.height != 0 && f.height < 720) {
            kr = 0.299;
            kb = 0.114;
        }
        let kg = 1.0 - kr - kb;
        let (ys, yo, cs, co) = if f.full_range {
            (1.0, 0.0, 1.0, -128.0 / 255.0)
        } else {
            (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0, -128.0 / 224.0)
        };
        let a = 2.0 * (1.0 - kr);
        let b = 2.0 * (1.0 - kb) * kb / kg;
        let c = 2.0 * (1.0 - kr) * kr / kg;
        let d = 2.0 * (1.0 - kb);
        let m: [f32; 16] = [
            ys as f32,
            0.0,
            (a * cs) as f32,
            (yo + a * co) as f32,
            ys as f32,
            (-b * cs) as f32,
            (-c * cs) as f32,
            (yo - b * co - c * co) as f32,
            ys as f32,
            (d * cs) as f32,
            0.0,
            (yo + d * co) as f32,
            self.opt.sharpen as f32,
            if self.opt.downscale_linear { 1.0 } else { 0.0 },
            0.0,
            0.0,
        ];
        if let Some(cb) = &self.cb_color {
            unsafe {
                self.ctx
                    .UpdateSubresource(cb, 0, None, m.as_ptr() as *const c_void, 0, 0)
            };
        }
    }

    fn import_set(&mut self, i: usize, w: u32, h: u32) -> Result<(), String> {
        let legacy = self.opt.sync == Sync::Legacy;
        let mut td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: if legacy {
                0
            } else {
                (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0) as u32
            },
        };
        let planes = self.gpu.device().ok_or("no hardware device")?.planes();
        let s = &mut self.sets[i];
        let cu = s.cu.insert(planes);
        if self.attached {
            cu.create_events(); // the planes make their own textures on the first copy
            return Ok(());
        }
        unsafe {
            let mut hr = self.dev.CreateTexture2D(&td, None, Some(&mut s.y));
            td.Width = w.div_ceil(2);
            td.Height = h.div_ceil(2);
            td.Format = DXGI_FORMAT_R8G8_UNORM;
            if hr.is_ok() {
                hr = self.dev.CreateTexture2D(&td, None, Some(&mut s.uv));
            }
            if let Err(e) = hr {
                return Err(format!(
                    "plane texture creation failed: {}",
                    hr_text(e.code())
                ));
            }
            let (ty, tuv) = (s.y.clone().unwrap(), s.uv.clone().unwrap());
            let _ = self
                .dev
                .CreateShaderResourceView(&ty, None, Some(&mut s.srv_y));
            let _ = self
                .dev
                .CreateShaderResourceView(&tuv, None, Some(&mut s.srv_uv));
            cu.create_events();
            if legacy {
                return cu.register(&ty, &tuv);
            }
            let shared = |tex: &ID3D11Texture2D, handle: &mut HANDLE| -> Result<(), String> {
                let res: IDXGIResource1 = tex
                    .cast()
                    .map_err(|_| "CreateSharedHandle(texture) failed".to_string())?;
                *handle = res
                    .CreateSharedHandle(
                        None,
                        DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                        PCWSTR::null(),
                    )
                    .map_err(|_| "CreateSharedHandle(texture) failed".to_string())?;
                Ok(())
            };
            shared(&ty, &mut s.h_y)?;
            cu.import(Plane::Y, s.h_y.0, w, h, 1)?;
            shared(&tuv, &mut s.h_uv)?;
            cu.import(Plane::Uv, s.h_uv.0, w.div_ceil(2), h.div_ceil(2), 2)?;
        }
        Ok(())
    }

    fn create_textures(&mut self, w: u32, h: u32) -> Result<(), String> {
        self.destroy_textures();
        for i in 0..SETS {
            self.import_set(i, w, h)?;
        }
        self.tex_w = w;
        self.tex_h = h;
        self.sh.stats.width.store(w, Ordering::Relaxed);
        self.sh.stats.height.store(h, Ordering::Relaxed);
        self.compute_viewport();
        if let Some(e) = &self.embed {
            e.video_size(w, h);
        }
        Ok(())
    }

    fn destroy_textures(&mut self) {
        unsafe {
            if let Some(cs) = &self.hwc {
                cs.synchronize();
            }
            self.ctx.ClearState();
            self.ctx.Flush();
            if let Some(rf) = &self.read_fence
                && rf.GetCompletedValue() < self.read_value
            {
                let _ = rf.SetEventOnCompletion(self.read_value, self.event);
                WaitForSingleObject(self.event, 500);
            }
        }
        for i in 0..SETS {
            if self.pending_valid[i] {
                self.finalize(i);
            }
            let s = std::mem::take(&mut self.sets[i]);
            if let Some(cu) = s.cu {
                cu.release();
            }
            unsafe {
                if !s.h_y.is_invalid() && !s.h_y.0.is_null() {
                    let _ = CloseHandle(s.h_y);
                }
                if !s.h_uv.is_invalid() && !s.h_uv.0.is_null() {
                    let _ = CloseHandle(s.h_uv);
                }
            }
        }
        self.tex_w = 0;
        self.tex_h = 0;
        self.last_presented_set = NONE_SET;
    }

    pub fn present_loop(&mut self) {
        let _scope = gpu::thread_scope();
        if let Some(g) = self.gpu.device() {
            g.make_current();
        }
        let hot = tetherly_windows::thread::hot(&crate::tuning::hot_present(&self.opt));
        crate::tuning::log_hot("present", &hot);
        // while set, the decoder waits for a surface this thread is mapping instead of reusing it
        struct Alive<'a>(&'a AtomicBool);
        impl Drop for Alive<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let gpu = self.gpu.clone();
        gpu.surf.consumer_alive.store(true, Ordering::Release);
        let _alive = Alive(&gpu.surf.consumer_alive);
        while !self.sh.stop.load(Ordering::Relaxed) {
            let Some(mut it) = self.sh.ring.pop() else {
                // idle: park on the ring head; wake every 4 ms for the last flip time and finished records
                self.sh.ring.wait_briefly(4);
                self.poll_flip_stats();
                let (cw, ch) = (
                    self.sh.client_w.load(Ordering::Relaxed),
                    self.sh.client_h.load(Ordering::Relaxed),
                );
                if self.opt.show_window
                    && self.last_presented_set != NONE_SET
                    && self.tex_w != 0
                    && (cw != self.bb_w || ch != self.bb_h)
                    && cw != 0
                    && ch != 0
                {
                    if !self.waitable.is_invalid() && !self.waitable.0.is_null() {
                        unsafe { WaitForSingleObjectEx(self.waitable, 100, true) };
                    }
                    let mut idle = FrameRecord::default();
                    let src = match self.last_slice {
                        Some((k, tag)) if self.fmt.d3d11 => Src::Slice(k, tag),
                        _ => Src::Set(self.last_presented_set),
                    };
                    self.draw(src, &mut idle);
                }
                let now = qpc();
                for i in 0..SETS {
                    if self.pending_valid[i]
                        && self.pending[i].t_present_queued != 0
                        && now - self.pending[i].t_present_queued > freq() / 20
                    {
                        self.finalize(i);
                    }
                }
                continue;
            };
            self.process(&mut it);
            self.sh.processed.fetch_add(1, Ordering::Release);
        }
    }

    fn wait_decode(&mut self, it: &mut PicItem) {
        let r = &mut it.rec;
        if self.opt.gpu_wait == GpuWait::Block {
            return; // the map call waits in the driver
        }
        if self.opt.gpu_wait == GpuWait::Hybrid {
            let m = self.decode_dur.min();
            if m != 0 {
                let margin = us_to_ticks(self.sleeper.margin_us()) as u64;
                if m > margin {
                    self.sleeper.sleep_until(r.t_decode_submit + m - margin);
                }
            }
        }
        let deadline = qpc() + us_to_ticks(100_000.0) as u64;
        let status = match self.gpu.hw() {
            Some(h) => h.wait_decode_status(it.pic_idx, &|| qpc() < deadline),
            None => DecodeStatus::Success,
        };
        r.t_decode_done = qpc();
        if r.t_decode_done > r.t_decode_submit {
            self.decode_dur.add(r.t_decode_done - r.t_decode_submit);
        }
        if status.is_error() {
            self.sh.stats.status_errors.fetch_add(1, Ordering::Relaxed);
            hot_event(EvSrc::Present, Ev::DecodeError, status.code(), r.seq);
        }
    }

    fn copy_and_signal(
        &mut self,
        si: usize,
        src: DevPtr,
        pitch: u32,
        r: &mut FrameRecord,
    ) -> bool {
        let Some(cs) = &self.hwc else { return false };
        let Some(planes) = self.sets[si].cu.as_deref_mut() else { return false };
        let mut res = Status::OK;
        let fence = self.opt.sync == Sync::Fence && !self.attached;
        let rdv = self.sets[si].read_done_value;
        if !fence
            && !self.attached
            && rdv != 0
            && let Some(rf) = &self.read_fence
            && unsafe { rf.GetCompletedValue() } < rdv
        {
            // cpuwait: D3D still samples this set (only if the GPU fell 3 frames behind)
            unsafe {
                let _ = rf.SetEventOnCompletion(rdv, self.event);
                WaitForSingleObject(self.event, 50);
            }
        }
        if fence && self.opt.show_window && rdv != 0 {
            res = cs.wait_read(rdv);
        }
        let legacy = self.opt.sync == Sync::Legacy;
        res = cs.copy(
            planes,
            res,
            src,
            pitch,
            self.tex_w,
            self.tex_h,
            legacy,
        );
        if fence && res.ok() {
            self.write_value += 1;
            res = cs.signal_write(self.write_value);
        }
        let views = (self.attached && res.ok()).then(|| planes.views()).flatten();
        if let Some((y, uv)) = views
            && self.sets[si].srv_y.as_ref() != Some(&y)
        {
            self.sets[si].srv_y = Some(y);
            self.sets[si].srv_uv = Some(uv);
        }
        r.t_copy_queued = qpc();
        if !res.ok() {
            self.sh.stats.copy_errors.fetch_add(1, Ordering::Relaxed);
            hot_event(EvSrc::Present, Ev::CopyError, res.code(), r.seq);
            return false;
        }
        // the CPU waits for the copy only with --sync cpuwait, or with no window (to measure it)
        if self.opt.sync == Sync::CpuWait || !self.opt.show_window {
            cs.record_copy_done();
            if self.opt.gpu_wait == GpuWait::Block {
                cs.sync_copy_done();
            } else {
                if self.opt.gpu_wait == GpuWait::Hybrid {
                    let mn = self.copy_dur.min();
                    if mn != 0 {
                        let margin = us_to_ticks(self.sleeper.margin_us()) as u64;
                        if mn > margin {
                            self.sleeper.sleep_until(r.t_copy_queued + mn - margin);
                        }
                    }
                }
                cs.spin_copy_done();
            }
            r.t_copy_done = qpc();
            self.copy_dur.add(r.t_copy_done - r.t_copy_queued);
        }
        true
    }

    /// False (nothing drawn) when a D3D11 slice was already reused, or there is no swap chain.
    fn draw(&mut self, src: Src, r: &mut FrameRecord) -> bool {
        self.resize_if_needed();
        let (Some(rtv), Some(sc)) = (&self.rtv, &self.sc) else {
            return false;
        };
        let ctx = &self.ctx;
        // D3D11: check and draw under the decoder's lock so the draw lands before any reuse
        let mut lock = None;
        let (srv_y, srv_uv, ps, si) = match src {
            Src::Set(si) => (
                &self.sets[si].srv_y,
                &self.sets[si].srv_uv,
                &self.ps,
                Some(si),
            ),
            Src::Slice(k, tag) => {
                let (Some(mt), Some(views)) = (&self.mt, self.slice_srv.get(k)) else {
                    return false;
                };
                lock = Some(MtGuard::new(mt));
                if self.gpu.surface_tag[k].load(Ordering::Acquire) != tag {
                    return false;
                }
                (&views[0], &views[1], &self.ps_array, None)
            }
        };
        unsafe {
            if si.is_some()
                && self.opt.sync == Sync::Fence
                && let Some(wf) = &self.write_fence
            {
                let _ = ctx.Wait(wf, self.write_value);
            }
            if self.vp.TopLeftX > 0.0 || self.vp.TopLeftY > 0.0 {
                ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            let rt = [borrowed(rtv)];
            ctx.OMSetRenderTargets(
                Some(std::slice::from_raw_parts(
                    rt.as_ptr() as *const Option<ID3D11RenderTargetView>,
                    1,
                )),
                None,
            );
            ctx.RSSetViewports(Some(&[self.vp]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(self.vs.as_ref(), None);
            ctx.PSSetShader(ps.as_ref(), None);
            let srvs: [ManuallyDrop<Option<ID3D11ShaderResourceView>>; 2] = [
                std::mem::transmute_copy(srv_y),
                std::mem::transmute_copy(srv_uv),
            ];
            ctx.PSSetShaderResources(
                0,
                Some(std::slice::from_raw_parts(
                    srvs.as_ptr() as *const Option<ID3D11ShaderResourceView>,
                    2,
                )),
            );
            let smp: [ManuallyDrop<Option<ID3D11SamplerState>>; 1] =
                [std::mem::transmute_copy(&self.sampler)];
            ctx.PSSetSamplers(
                0,
                Some(std::slice::from_raw_parts(
                    smp.as_ptr() as *const Option<ID3D11SamplerState>,
                    1,
                )),
            );
            let cb: [ManuallyDrop<Option<ID3D11Buffer>>; 1] =
                [std::mem::transmute_copy(&self.cb_color)];
            ctx.PSSetConstantBuffers(
                0,
                Some(std::slice::from_raw_parts(
                    cb.as_ptr() as *const Option<ID3D11Buffer>,
                    1,
                )),
            );
            if si.is_none() {
                let cc: [ManuallyDrop<Option<ID3D11Buffer>>; 1] =
                    [std::mem::transmute_copy(&self.cb_crop)];
                ctx.PSSetConstantBuffers(
                    2,
                    Some(std::slice::from_raw_parts(
                        cc.as_ptr() as *const Option<ID3D11Buffer>,
                        1,
                    )),
                );
            }
            ctx.Draw(3, 0);
            drop(lock);
            if self.opt.latency_probe
                && let Some(cbp) = &self.cb_probe
            {
                let v: [u32; 4] = [
                    ((qpc() as u128 * 1000 / freq() as u128) % 1_000_000) as u32,
                    0,
                    0,
                    0,
                ];
                ctx.UpdateSubresource(cbp, 0, None, v.as_ptr() as *const c_void, 0, 0);
                let ph = (self.bb_h / 12).max(40) as f32;
                ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: ph * 4.0,
                    Height: ph,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                ctx.PSSetShader(self.ps_probe.as_ref(), None);
                let cb1: [ManuallyDrop<Option<ID3D11Buffer>>; 1] =
                    [std::mem::transmute_copy(&self.cb_probe)];
                ctx.PSSetConstantBuffers(
                    1,
                    Some(std::slice::from_raw_parts(
                        cb1.as_ptr() as *const Option<ID3D11Buffer>,
                        1,
                    )),
                );
                ctx.Draw(3, 0);
            }
            // keep this before Present: the Signal is a synchronous flush (~150 us) that hands the
            // draw to the GPU at once; moved after Present the draw reached the GPU later and
            // draw-start -> flip did not improve (measured)
            if let Some(rf) = &self.read_fence {
                self.read_value += 1;
                let _ = ctx.Signal(rf, self.read_value);
            }
            if self.flush_before_present {
                ctx.Flush(); // GPU starts the draw while Present runs on the CPU
            }
            let hr = if self.opt.present == PresentMode::Tear {
                sc.Present(
                    0,
                    if self.tearing {
                        DXGI_PRESENT_ALLOW_TEARING
                    } else {
                        DXGI_PRESENT(0)
                    },
                )
            } else {
                sc.Present(1, DXGI_PRESENT(0))
            };
            if let Some(df) = &self.done_fence {
                self.done_value += 1;
                let _ = ctx.Signal(df, self.done_value);
                self.gpu.note_gpu_work(self.done_value);
            }
            r.t_present_queued = qpc();
            if hr.is_err() {
                hot_event(EvSrc::Present, Ev::PresentError, hr.0 as u32, r.seq);
            }
            r.present_id = sc.GetLastPresentCount().unwrap_or(0);
        }
        if let Some(si) = si
            && self.read_fence.is_some()
        {
            self.sets[si].read_done_value = self.read_value;
        }
        true
    }

    /// D3D11: waits for the decode only to stamp its time; `abandon` stops once another is queued.
    fn wait_d3d_decode(&mut self, it: &mut PicItem, abandon: bool) {
        let Some(fence) = self.gpu.d3d_fence() else {
            return;
        };
        let r = &mut it.rec;
        let done = |f: &ID3D11Fence| unsafe { f.GetCompletedValue() } >= it.tag;
        if !done(fence) {
            if !abandon && self.opt.gpu_wait == GpuWait::Hybrid {
                let m = self.decode_dur.min();
                let margin = us_to_ticks(self.sleeper.margin_us()) as u64;
                if m > margin {
                    self.sleeper.sleep_until(r.t_decode_submit + m - margin);
                }
            }
            if !abandon && self.opt.gpu_wait == GpuWait::Block {
                unsafe {
                    let _ = fence.SetEventOnCompletion(it.tag, self.event);
                    WaitForSingleObject(self.event, 100);
                }
            }
            let deadline = qpc() + us_to_ticks(100_000.0) as u64;
            while !done(fence) && qpc() < deadline {
                if abandon && !self.sh.ring.empty_approx() {
                    return;
                }
                std::hint::spin_loop();
            }
            if !done(fence) {
                return;
            }
        }
        r.t_decode_done = qpc();
        if r.t_decode_done > r.t_decode_submit {
            self.decode_dur.add(r.t_decode_done - r.t_decode_submit);
        }
    }

    fn create_slice_views(&mut self, tex: &ID3D11Texture2D) -> Result<(), String> {
        self.destroy_textures();
        self.slice_srv.clear();
        self.slice_tex = None;
        self.staging = None;
        let f = self.fmt;
        let mut td = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut td) };
        for k in 0..td.ArraySize {
            let mut pair: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
            for (plane, fmt) in [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM]
                .into_iter()
                .enumerate()
            {
                let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                            FirstArraySlice: k,
                            ArraySize: 1,
                        },
                    },
                };
                unsafe {
                    self.dev
                        .CreateShaderResourceView(tex, Some(&d), Some(&mut pair[plane]))
                }
                .map_err(|e| format!("decoder array view (slice {k}): {}", hr_text(e.code())))?;
            }
            self.slice_srv.push(pair);
        }
        let (cw, ch) = (td.Width as f32, td.Height as f32);
        let c: [f32; 8] = [
            f.width as f32 / cw,
            f.height as f32 / ch,
            f.crop_left as f32 / cw,
            f.crop_top as f32 / ch,
            f.crop_left as f32 / cw,
            f.crop_top as f32 / ch,
            (f.crop_left + f.width) as f32 / cw,
            (f.crop_top + f.height) as f32 / ch,
        ];
        if let Some(cb) = &self.cb_crop {
            unsafe {
                self.ctx
                    .UpdateSubresource(cb, 0, None, c.as_ptr() as *const c_void, 0, 0)
            };
        }
        if self.mt.is_none() {
            self.mt = self.ctx.cast::<ID3D11Multithread>().ok();
        }
        self.slice_tex = Some(tex.clone());
        self.tex_w = f.width;
        self.tex_h = f.height;
        self.sh.stats.width.store(f.width, Ordering::Relaxed);
        self.sh.stats.height.store(f.height, Ordering::Relaxed);
        self.compute_viewport();
        if let Some(e) = &self.embed {
            e.video_size(f.width, f.height);
        }
        Ok(())
    }

    /// No-window check that the slice still holds this picture, under the decoder's lock.
    fn slice_current(&mut self, k: usize, tag: u64) -> bool {
        if self.checksums.is_some() && self.staging.is_none() {
            let Some(tex) = &self.slice_tex else {
                return false;
            };
            let mut td = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut td) };
            let sd = D3D11_TEXTURE2D_DESC {
                ArraySize: 1,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..td
            };
            let _ = unsafe { self.dev.CreateTexture2D(&sd, None, Some(&mut self.staging)) };
        }
        let Some(mt) = &self.mt else { return false };
        let _lock = MtGuard::new(mt);
        if self
            .gpu
            .surface_tag
            .get(k)
            .is_none_or(|t| t.load(Ordering::Acquire) != tag)
        {
            return false;
        }
        if self.checksums.is_some()
            && let (Some(st), Some(tex)) = (&self.staging, &self.slice_tex)
        {
            unsafe {
                self.ctx
                    .CopySubresourceRegion(st, 0, 0, 0, 0, tex, k as u32, None)
            };
        }
        true
    }

    /// The last shown D3D11 decode slice as NV12, if the decoder has not reused it yet.
    fn readback_last_slice(&mut self) -> Option<(Vec<u8>, u32, u32)> {
        let (k, tag) = self.last_slice?;
        let tex = self.slice_tex.clone()?;
        if self.staging.is_none() {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut td) };
            let sd = D3D11_TEXTURE2D_DESC {
                ArraySize: 1,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..td
            };
            let _ = unsafe { self.dev.CreateTexture2D(&sd, None, Some(&mut self.staging)) };
        }
        {
            let mt = self.mt.as_ref()?;
            let _lock = MtGuard::new(mt);
            if self.gpu.surface_tag.get(k)?.load(Ordering::Acquire) != tag {
                return None;
            }
            let st = self.staging.as_ref()?;
            unsafe { self.ctx.CopySubresourceRegion(st, 0, 0, 0, 0, &tex, k as u32, None) };
        }
        let (w, h) = (self.fmt.width, self.fmt.height);
        self.readback_slice().map(|v| (v, w, h))
    }

    fn readback_slice(&mut self) -> Option<Vec<u8>> {
        let tex = self.slice_tex.clone()?;
        let f = self.fmt;
        let mut td = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut td) };
        let st = self.staging.clone()?;
        let (w, h) = (f.width as usize, f.height as usize);
        let mut out = vec![0u8; w * h + w * (h / 2)];
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
            let base = m.pData as *const u8;
            let pitch = m.RowPitch as usize;
            let (l, t) = (f.crop_left as usize, f.crop_top as usize);
            for y in 0..h {
                std::ptr::copy_nonoverlapping(
                    base.add((t + y) * pitch + l),
                    out.as_mut_ptr().add(y * w),
                    w,
                );
            }
            let uv = base.add(pitch * td.Height as usize);
            for y in 0..h / 2 {
                std::ptr::copy_nonoverlapping(
                    uv.add((t / 2 + y) * pitch + l),
                    out.as_mut_ptr().add(w * h + y * w),
                    w,
                );
            }
            self.ctx.Unmap(&st, 0);
        }
        Some(out)
    }

    fn record_checksum(&mut self, src: Src, seq: u64) {
        if self.checksums.is_none() {
            return;
        }
        let px = match src {
            Src::Set(_) => self.readback_last().map(|(v, _, _)| v),
            Src::Slice(..) => self.readback_slice(),
        };
        let h = px.map_or(0, |v| hash_bytes(&v));
        if let Some(c) = &mut self.checksums {
            c.push((seq, h));
        }
    }

    fn poll_flip_stats(&mut self) {
        let Some(sc) = &self.sc else { return };
        let mut m = DXGI_FRAME_STATISTICS_MEDIA::default();
        let (count, sync, mode) = match &self.media {
            Some(media) if unsafe { media.GetFrameStatisticsMedia(&mut m) }.is_ok() => (
                m.PresentCount,
                m.SyncQPCTime as u64,
                (m.CompositionMode.0 as u32)
                    .wrapping_add(1)
                    .min(PM_COMPOSITION_FAILURE),
            ),
            _ => {
                let mut st = DXGI_FRAME_STATISTICS::default();
                if unsafe { sc.GetFrameStatistics(&mut st) }.is_err() {
                    return;
                }
                (st.PresentCount, st.SyncQPCTime as u64, PM_UNKNOWN)
            }
        };
        if count == 0 {
            return;
        }
        let last = self.flips[(self.flip_n.wrapping_sub(1) & 63) as usize];
        if self.flip_n != 0 && last.present_count == count {
            return;
        }
        self.flips[(self.flip_n & 63) as usize] = FlipSample {
            present_count: count,
            sync_qpc: sync,
            mode,
        };
        self.flip_n += 1;
    }

    fn match_flip(&mut self, r: &mut FrameRecord) {
        if r.present_id == 0 {
            return;
        }
        for k in 0..64.min(self.flip_n) {
            let f = self.flips[((self.flip_n - 1 - k) & 63) as usize];
            if f.present_count == r.present_id {
                r.t_flip = f.sync_qpc;
                r.present_mode = f.mode;
                self.sh.stats.flips_matched.fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    fn finalize(&mut self, i: usize) {
        let mut r = self.pending[i];
        if let Some(ms) = self.sets[i].cu.as_mut().and_then(|c| c.take_copy_ms()) {
            r.gpu_copy_us = ms * 1000.0;
        }
        if r.present_id != 0 {
            self.poll_flip_stats();
            self.match_flip(&mut r);
        }
        self.pending[i] = r;
        if !self.trace.push(r) {
            hot_event(EvSrc::Present, Ev::TraceRingFull, 0, 0);
        }
        self.pending_valid[i] = false;
    }

    fn finalize_record(&mut self, mut r: FrameRecord) {
        self.match_flip(&mut r);
        if !self.trace.push(r) {
            hot_event(EvSrc::Present, Ev::TraceRingFull, 0, 0);
        }
    }

    fn process(&mut self, it: &mut PicItem) {
        // yielding keepalive bracket: early mode began at decode submit, late mode begins here
        struct FrameEnd<'a> {
            g: &'a GpuShared,
            active: bool,
        }
        impl Drop for FrameEnd<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.g.frame_end();
                }
            }
        }
        // borrowed without touching the Arc's count: `self.gpu` outlives the call
        let gpu: &GpuShared = unsafe { &*Arc::as_ptr(&self.gpu) };
        let mut frame_end = FrameEnd {
            g: gpu,
            active: !self.opt.keepalive_late_yield,
        };
        self.taken += 1;
        if self.opt.test_present_stall.0 == self.taken {
            std::thread::sleep(std::time::Duration::from_millis(
                self.opt.test_present_stall.1 as u64,
            ));
        }
        if self.opt.test_map_delay_us != 0 {
            std::thread::sleep(std::time::Duration::from_micros(
                self.opt.test_map_delay_us as u64,
            ));
        }
        it.rec.t_present_dequeue = qpc();
        // hardware decode: claim the decode surface; freed on return, so the decoder may reuse it
        struct Claim<'a> {
            s: Option<&'a AtomicU32>,
            held: u32,
        }
        impl Drop for Claim<'_> {
            fn drop(&mut self) {
                if let Some(s) = self.s {
                    s.store(self.held | SURF_FREE, Ordering::Release);
                }
            }
        }
        let mut claim = Claim {
            s: None,
            held: it.surf_gen << 2,
        };
        if it.surf_gen != 0
            && let Some(s) = gpu.surf.get(it.pic_idx)
        {
            if s.compare_exchange(
                claim.held | SURF_QUEUED,
                claim.held | SURF_MAPPING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
            {
                it.rec.flags |= FR_DROPPED;
                let _ = self.trace.push(it.rec);
                return;
            }
            claim.s = Some(s);
        }
        self.poll_flip_stats(); // the previous frame has flipped by now: record its flip time
        if self.sh.fmt_gen.load(Ordering::Acquire) != self.fmt.generation {
            let (f, array) = self
                .sh
                .pending_fmt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.fmt = f;
            let made = match array {
                Some(a) if f.d3d11 => self.create_slice_views(&a.0),
                _ => {
                    self.slice_srv.clear();
                    self.slice_tex = None;
                    self.last_slice = None;
                    let lazy = self.hwc.is_none();
                    self.ensure_hw_copy()
                        .map(|_| {
                            if lazy && let Some(g) = self.gpu.device() {
                                g.make_current(); // this thread holds a thread scope
                            }
                        })
                        .and_then(|_| self.create_textures(f.width, f.height))
                }
            };
            if let Err(e) = made {
                self.sh.error(&e);
                self.sh.close_requested();
                return;
            }
            let f = self.fmt;
            self.update_color_constants(&f);
        }
        // catch-up: after a stall, decode everything (references) but show only the newest
        if self.opt.catch_up && (it.stale != 0 || !self.sh.ring.empty_approx()) {
            self.sh.stats.stale_skipped.fetch_add(1, Ordering::Relaxed);
            it.rec.flags |= FR_STALE;
            let _ = self.trace.push(it.rec);
            return;
        }
        // one queued frame, enforced by the waitable; waiting before the decode wait overlaps the decode
        if self.opt.show_window && !self.waitable.is_invalid() && !self.waitable.0.is_null() {
            unsafe { WaitForSingleObjectEx(self.waitable, 100, true) };
        }
        if self.fmt.d3d11 {
            if self.opt.keepalive_late_yield {
                gpu.frame_begin();
                frame_end.active = true;
            }
            let src = Src::Slice(it.pic_idx as usize, it.tag);
            if (!self.opt.show_window || self.checksums.is_some())
                && !self.slice_current(it.pic_idx as usize, it.tag)
            {
                self.sh.stats.stale_skipped.fetch_add(1, Ordering::Relaxed);
                it.rec.flags |= FR_STALE;
                let _ = self.trace.push(it.rec);
                return;
            }
            if self.opt.show_window {
                it.rec.t_copy_queued = qpc(); // draw start: "present call" is draw + Present
                if !self.draw(src, &mut it.rec) {
                    self.sh.stats.stale_skipped.fetch_add(1, Ordering::Relaxed);
                    it.rec.flags |= FR_STALE;
                    let _ = self.trace.push(it.rec);
                    return;
                }
            }
            self.wait_d3d_decode(it, self.opt.show_window);
            if !self.opt.show_window {
                it.rec.t_copy_done = it.rec.t_decode_done;
            }
            let si = self.next_set;
            self.next_set = (self.next_set + 1) % SETS;
            if self.pending_valid[si] {
                let prev = self.pending[si];
                self.pending_valid[si] = false;
                self.finalize_record(prev);
            }
            self.last_presented_set = si;
            self.last_slice = Some((it.pic_idx as usize, it.tag));
            self.sh.stats.presented.fetch_add(1, Ordering::Relaxed);
            self.pending[si] = it.rec;
            self.pending_valid[si] = true;
            self.poll_flip_stats();
            self.record_checksum(src, it.rec.seq);
            return;
        }
        self.wait_decode(it);
        if self.opt.keepalive_late_yield {
            gpu.frame_begin(); // the keepalive exits within one sleep step (~8 us) before the map kernel
            frame_end.active = true;
        }
        let stream = self.hwc.as_ref().map_or(gpu::hw::StreamRef::NULL, |c| c.stream());
        let Some(dec) = gpu.hw() else {
            self.sh.stats.map_errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if self.opt.test_map_hold_us != 0 {
            std::thread::sleep(std::time::Duration::from_micros(
                self.opt.test_map_hold_us as u64,
            ));
        }
        let (mr, dptr, pitch) = dec.map(it.pic_idx, stream);
        let r = &mut it.rec;
        r.t_mapped = qpc();
        if self.opt.gpu_wait == GpuWait::Block {
            r.t_decode_done = r.t_mapped;
        }
        if !mr.ok() {
            self.sh.stats.map_errors.fetch_add(1, Ordering::Relaxed);
            hot_event(EvSrc::Present, Ev::MapError, mr.code(), r.seq);
            return;
        }
        let si = self.next_set;
        self.next_set = (self.next_set + 1) % SETS;
        let had_prev = self.pending_valid[si];
        let mut prev = if had_prev {
            self.pending[si]
        } else {
            FrameRecord::default()
        }; // finalized after this Present
        self.pending_valid[si] = false;
        if had_prev && let Some(ms) = self.sets[si].cu.as_mut().and_then(|c| c.take_copy_ms()) {
            prev.gpu_copy_us = ms * 1000.0;
        }
        let ok = self.copy_and_signal(si, dptr, pitch, r);
        dec.unmap(dptr);
        if !ok {
            return;
        }
        if self.opt.show_window {
            self.draw(Src::Set(si), r);
        }
        if had_prev {
            self.pending[si] = prev;
            self.finalize_record(prev);
        }
        self.last_presented_set = si;
        self.sh.stats.presented.fetch_add(1, Ordering::Relaxed);
        self.pending[si] = *r;
        self.pending_valid[si] = true;
        self.poll_flip_stats();
        let seq = r.seq;
        self.record_checksum(Src::Set(si), seq);
        drop(claim);
    }

    pub fn readback_last(&mut self) -> Option<(Vec<u8>, u32, u32)> {
        if self.fmt.d3d11 {
            return self.readback_last_slice();
        }
        if self.last_presented_set == NONE_SET || self.tex_w == 0 {
            return None;
        }
        let cs = self.hwc.as_ref()?;
        let (w, h) = (self.tex_w, self.tex_h);
        let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
        let s = self.sets[self.last_presented_set].cu.as_deref()?;
        let legacy = self.opt.sync == Sync::Legacy;
        cs.read_back(s, w, h, legacy, &mut nv12)
            .then_some((nv12, w, h))
    }
}

impl Drop for PresenterBack {
    fn drop(&mut self) {
        if self.hwc.is_some()
            && let Some(g) = self.gpu.device().cloned()
        {
            let _quiet = g.quiesce(); // the interop teardown waits for the shared device to idle
            let cur = g.enter();
            if let Some(cs) = &self.hwc {
                cs.synchronize();
            }
            self.destroy_textures();
            if let Some(cs) = self.hwc.as_mut() {
                cs.release();
            }
            *self.sh.sync.lock().unwrap_or_else(|e| e.into_inner()) = SyncToken::NONE;
            self.hwc = None;
            drop(cur);
        }
        // release the swap chain while its window still exists: no stale frame left in fullscreen
        self.rtv = None;
        self.media = None;
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
        }
        self.sc = None;
        if let Some(e) = self.embed.take() {
            // the host's window, not ours: never post WM_QUIT to it
            self.sh.hwnd.store(0, Ordering::SeqCst);
            e.release();
        }
        unsafe {
            for h in [self.h_write_fence, self.h_read_fence, self.event] {
                if !h.is_invalid() && !h.0.is_null() {
                    let _ = CloseHandle(h);
                }
            }
            use windows::Win32::UI::WindowsAndMessaging::{
                PostMessageW, PostThreadMessageW, WM_QUIT,
            };
            let hwnd = self.sh.hwnd.load(Ordering::SeqCst);
            if hwnd != 0 {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut c_void)),
                    WM_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            let tid = self.sh.ui_thread_id.load(Ordering::SeqCst);
            if tid != 0 {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.ui_thread.take() {
            let _ = t.join();
        }
    }
}

pub use gpu::d3d11::d3d::hash_bytes;

/// The D3D11 device on the decoding device's adapter.
fn create_device(gpu: &GpuShared) -> Result<DeviceParts, String> {
    gpu::d3d11::d3d::create_device(gpu.luid())
}

/// The back end comes back when the thread ends, so it drops on the main thread in order.
pub fn spawn_present_thread(mut back: PresenterBack) -> std::thread::JoinHandle<PresenterBack> {
    std::thread::Builder::new()
        .name("present".into())
        .spawn(move || {
            back.present_loop();
            back
        })
        .expect("present thread")
}

/// None if it did not stop within 10 s: the caller must then leak what it uses.
pub fn stop_present_thread(
    sh: &PresenterShared,
    t: std::thread::JoinHandle<PresenterBack>,
) -> Option<PresenterBack> {
    sh.stop.store(true, Ordering::SeqCst);
    sh.ring.notify();
    let end = qpc() + 10 * freq();
    while !t.is_finished() {
        if qpc() > end {
            std::mem::forget(t);
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    t.join().ok()
}
