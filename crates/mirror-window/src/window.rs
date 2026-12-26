//! The window: Win32 popup with no frame, per-pixel alpha through DirectComposition
//! (`WS_EX_NOREDIRECTIONBITMAP`), the phone and side bar drawn with Direct2D into one surface
//! visual above the video. The video is the presenter's swap chain: a composition swap chain in a
//! visual under the chrome, clipped to the screen's rounded corners, or a child window's own
//! swap chain (with the chrome as a topmost target above it).
//!
//! One thread per window runs its message loop. Other threads talk to it through [`Handle`]
//! (posted messages); the presenter through [`EmbedHost`].

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use screen_mirror_windows::presenter::{EmbedHost, EmbedKind, PresenterShared};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::outline::{Bar, CutoutShape, Layout, Model, Outline, RRect};

/// The remote control button's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remote {
    Off,
    /// Asked for; waiting for the phone over Bluetooth.
    Pending,
    /// The PC's keyboard and mouse go to the phone.
    Locked,
}

/// What the window's buttons do. Called on the window's thread: do not block.
pub trait Events: Send + Sync {
    fn remote(&self);
    /// The window got a click or the wheel while the input was meant to be taken: remote control
    /// no longer has the mouse (its hook is gone), so the window let the cursor go. Stop remote
    /// control.
    fn lock_lost(&self) {}
    /// A key reached the window while the input was taken. The window eats it and stays locked
    /// (the capture layer forwards such keys and hooks again); for diagnostics only.
    fn key_reached(&self, _msg: u32, _vk: usize) {}
    /// The window became active again while the input was taken (back from the lock screen,
    /// UAC or Ctrl+Alt+Del): key releases may have been missed, so held keys are checked.
    fn refocused(&self) {}
    fn audio(&self);
    /// The user picked how the picture comes: `wired` true for the cable ("Use wired mode"),
    /// false for AirPlay ("Use AirPlay mode").
    fn mode(&self, wired: bool);
    /// The key translation button: Windows shortcuts on the iPhone (`ios_shortcuts`) on or off.
    fn shortcuts(&self, _on: bool) {}
    /// The window is gone (its X, Alt+F4 or [`Handle::close`]).
    fn closed(&self);
}

/// How the picture comes now: the mode buttons show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Airplay,
    Wired,
}

pub struct Options {
    pub kind: EmbedKind,
    pub model: &'static Model,
    pub title: String,
}

const WM_REFRESH: u32 = WM_APP + 1;
const WM_ATTACH: u32 = WM_APP + 2;
const WM_DETACH: u32 = WM_APP + 3;
const WM_VIDEO: u32 = WM_APP + 4;
const WM_REMOTE: u32 = WM_APP + 5;
const WM_FOCUS: u32 = WM_APP + 6;
const WM_CLAIM: u32 = WM_APP + 7;

/// Not in the bindings this crate pulls in.
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_TIP: usize = 1;
const TIMER_HINT: usize = 2;
fn lock_hint() -> &'static str {
    i18n::t("screen.lockHint")
}

struct SendSc(IDXGISwapChain1);
// handed from the presenter's thread to the window's once
unsafe impl Send for SendSc {}

struct Ui {
    status: Option<String>,
    remote: Remote,
    audio: bool,
    model: &'static Model,
    /// A short line over the bottom of the screen, and whether it goes away by itself.
    hint: Option<(String, bool)>,
    /// Remote control cannot start now, and why (its tooltip); the button is dimmed and inert.
    remote_blocked: Option<String>,
    /// The picture's route; None hides the mode buttons (nothing to pick from).
    route: Option<Route>,
    /// The phone is on the cable: "Use wired mode" shows only then.
    cable: bool,
    /// Wi-Fi is up for AirPlay: "Use AirPlay mode" shows only then.
    wifi: bool,
    /// Windows shortcuts on the iPhone (key translation), the side bar's toggle.
    shortcuts: bool,
}

struct Shared {
    hwnd: AtomicIsize,
    child: AtomicIsize,
    kind: EmbedKind,
    alive: AtomicBool,
    ui: Mutex<Ui>,
    presenter: Mutex<Option<Arc<PresenterShared>>>,
    sc: Mutex<Option<SendSc>>,
    screen_w: AtomicU32,
    screen_h: AtomicU32,
    video_w: AtomicU32,
    video_h: AtomicU32,
}

impl Shared {
    fn post(&self, m: u32) {
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), m, WPARAM(0), LPARAM(0));
            }
        }
    }
    fn ui(&self) -> std::sync::MutexGuard<'_, Ui> {
        self.ui.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl EmbedHost for Shared {
    fn kind(&self) -> EmbedKind {
        self.kind
    }
    fn claim(&self, sh: &Arc<PresenterShared>) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        let mut p = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        if p.is_some() {
            return false;
        }
        sh.client_w.store(self.screen_w.load(Ordering::SeqCst), Ordering::Relaxed);
        sh.client_h.store(self.screen_h.load(Ordering::SeqCst), Ordering::Relaxed);
        *p = Some(sh.clone());
        drop(p);
        self.post(WM_CLAIM);
        true
    }
    fn hwnd(&self) -> isize {
        self.child.load(Ordering::SeqCst)
    }
    fn attach(&self, sc: &IDXGISwapChain1) {
        *self.sc.lock().unwrap_or_else(|e| e.into_inner()) = Some(SendSc(sc.clone()));
        self.post(WM_ATTACH);
    }
    fn release(&self) {
        *self.presenter.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.sc.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.post(WM_DETACH);
    }
    fn video_size(&self, w: u32, h: u32) {
        self.video_w.store(w, Ordering::SeqCst);
        self.video_h.store(h, Ordering::SeqCst);
        self.post(WM_VIDEO);
    }
}

/// The window, from any thread. Cheap to clone.
#[derive(Clone)]
pub struct Handle {
    sh: Arc<Shared>,
}

impl Handle {
    /// What the presenter draws into ([`screen_mirror_windows::presenter::set_embed`]).
    pub fn embed_host(&self) -> Arc<dyn EmbedHost> {
        self.sh.clone()
    }
    pub fn alive(&self) -> bool {
        self.sh.alive.load(Ordering::SeqCst)
    }
    /// A line in the screen while there is no picture; None hides it.
    pub fn set_status(&self, text: Option<String>) {
        let changed = {
            let mut u = self.sh.ui();
            let c = u.status != text;
            u.status = text;
            c
        };
        if changed {
            self.sh.post(WM_REFRESH);
        }
    }
    pub fn set_remote(&self, r: Remote) {
        self.sh.ui().remote = r;
        self.sh.post(WM_REMOTE);
    }
    /// Dims the remote control button with `why` as its tooltip, or (None) enables it again.
    /// The state of a lock already on is left alone.
    pub fn set_remote_blocked(&self, why: Option<String>) {
        let changed = {
            let mut u = self.sh.ui();
            let c = u.remote_blocked != why;
            u.remote_blocked = why;
            c
        };
        if changed {
            self.sh.post(WM_REFRESH);
        }
    }
    /// The picture's route for the mode buttons (None: no picture route, buttons hidden).
    pub fn set_route(&self, r: Option<Route>) {
        let changed = {
            let mut u = self.sh.ui();
            let c = u.route != r;
            u.route = r;
            c
        };
        if changed {
            self.sh.post(WM_REFRESH);
        }
    }
    /// What the mode button over the screen can switch to: the cable is up, Wi-Fi is up.
    pub fn set_links(&self, cable: bool, wifi: bool) {
        let changed = {
            let mut u = self.sh.ui();
            let c = (u.cable, u.wifi) != (cable, wifi);
            u.cable = cable;
            u.wifi = wifi;
            c
        };
        if changed {
            self.sh.post(WM_REFRESH);
        }
    }
    /// The key translation toggle's state (the saved `ios_shortcuts` setting).
    pub fn set_shortcuts(&self, on: bool) {
        let changed = {
            let mut u = self.sh.ui();
            let c = u.shortcuts != on;
            u.shortcuts = on;
            c
        };
        if changed {
            self.sh.post(WM_REFRESH);
        }
    }
    pub fn set_audio(&self, on: bool) {
        self.sh.ui().audio = on;
        self.sh.post(WM_REFRESH);
    }
    /// A short line at the bottom of the screen for a few seconds.
    pub fn hint(&self, text: &str) {
        self.sh.ui().hint = Some((text.to_string(), true));
        self.sh.post(WM_REFRESH);
    }
    pub fn set_model(&self, m: &'static Model) {
        let changed = {
            let mut u = self.sh.ui();
            let c = !std::ptr::eq(u.model, m);
            u.model = m;
            c
        };
        if changed {
            self.sh.post(WM_VIDEO);
        }
    }
    pub fn focus(&self) {
        self.sh.post(WM_FOCUS);
    }
    pub fn close(&self) {
        self.sh.post(WM_CLOSE);
    }
    /// Whether a presenter draws into the window now.
    pub fn showing(&self) -> bool {
        self.sh.presenter.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
    /// Whether the presenter drawing into the window has shown a picture yet: a black window
    /// must never take the PC's input.
    pub fn has_video(&self) -> bool {
        self.sh
            .presenter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|p| p.stats.presented.load(Ordering::Relaxed) > 0)
    }
}

/// Opens the window on its own thread; returns once it is on screen.
pub fn open(o: Options, events: Arc<dyn Events>) -> Result<Handle, String> {
    let sh = Arc::new(Shared {
        hwnd: AtomicIsize::new(0),
        child: AtomicIsize::new(0),
        kind: o.kind,
        alive: AtomicBool::new(false),
        ui: Mutex::new(Ui { status: None, remote: Remote::Off, audio: false, model: o.model, hint: None, remote_blocked: None, route: None, cable: false, wifi: false, shortcuts: false }),
        presenter: Mutex::new(None),
        sc: Mutex::new(None),
        screen_w: AtomicU32::new(0),
        screen_h: AtomicU32::new(0),
        video_w: AtomicU32::new(0),
        video_h: AtomicU32::new(0),
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let sh2 = sh.clone();
    std::thread::Builder::new()
        .name("mirror-window".into())
        .spawn(move || ui_thread(sh2, o.title, events, tx))
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "the window did not open".to_string())??;
    Ok(Handle { sh })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Btn {
    Remote,
    Audio,
    /// Key translation: Windows shortcuts on the iPhone.
    Keys,
    Close,
    // the mode button over the screen: the other mode
    UseAirplay,
    UseWired,
}
/// The side bar's, top to bottom.
const BUTTONS: [Btn; 4] = [Btn::Remote, Btn::Audio, Btn::Keys, Btn::Close];

fn on_side(b: Btn) -> bool {
    BUTTONS.contains(&b)
}

/// The mode button shows in the instructions (no picture yet, input not taken), and only when
/// the other mode can run: the cable for "Use wired mode", Wi-Fi for "Use AirPlay mode".
fn panel_shown(ui: &Ui, attached: bool) -> bool {
    let other = match ui.route {
        Some(Route::Airplay) => ui.cable,
        Some(Route::Wired) => ui.wifi,
        None => false,
    };
    other && ui.remote != Remote::Locked && !attached
}

type Rect = (f32, f32, f32, f32);

fn inside(r: Rect, x: f32, y: f32) -> bool {
    x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3
}

fn d2r(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r.0, top: r.1, right: r.0 + r.2, bottom: r.1 + r.3 }
}

/// The remote control button does nothing: blocked and not already on.
fn remote_inert(ui: &Ui) -> bool {
    ui.remote == Remote::Off && ui.remote_blocked.is_some()
}

fn tip_text(b: Btn, ui: &Ui) -> &str {
    use i18n::t;
    match b {
        Btn::Remote if remote_inert(ui) => ui.remote_blocked.as_deref().unwrap_or_default(),
        Btn::Remote if ui.remote == Remote::Off => t("screen.tip.remote"),
        Btn::Remote => t("screen.tip.stopRemote"),
        Btn::Audio if ui.audio => t("screen.tip.stopAudio"),
        Btn::Audio => t("screen.tip.playAudio"),
        Btn::Keys if ui.shortcuts => t("screen.tip.shortcutsOn"),
        Btn::Keys => t("screen.tip.shortcutsOff"),
        Btn::Close => t("common.close"),
        _ => "",
    }
}

struct Gfx {
    dwrite: IDWriteFactory,
    d2f: ID2D1Factory1,
    dc: IDCompositionDesktopDevice,
    _target: IDCompositionTarget,
    root: IDCompositionVisual2,
    video: IDCompositionVisual2,
    chrome: IDCompositionVisual2,
    clip: IDCompositionRectangleClip,
    surface: Option<(IDCompositionSurface, u32, u32)>,
    text: IDWriteTextFormat,
    small: IDWriteTextFormat,
}

struct Win {
    sh: Arc<Shared>,
    events: Arc<dyn Events>,
    hwnd: HWND,
    child: Option<HWND>,
    dpi: u32,
    layout: Layout,
    gfx: Gfx,
    hover: Option<Btn>,
    pressed: Option<Btn>,
    tip: Option<Btn>,
    tracking: bool,
    attached: bool,
    locked: bool,
}

fn dip(dpi: u32, v: f32) -> f32 {
    v * dpi as f32 / 96.0
}

fn bar(dpi: u32) -> Bar {
    let (b, pad, sp) = (dip(dpi, 34.0), dip(dpi, 6.0), dip(dpi, 6.0));
    let n = BUTTONS.len() as f32;
    Bar { w: (b + 2.0 * pad).round(), h: (n * b + (n - 1.0) * sp + 2.0 * pad).round(), gap: dip(dpi, 12.0).round() }
}

/// The scale that makes the window `height` pixels tall, not below a usable size.
fn clamp_scale(model: &Model, o: &Outline, landscape: bool, s: f32, dpi: u32) -> f32 {
    let min = Layout::scale_for_height(o, landscape, dip(dpi, if landscape { 200.0 } else { 320.0 }));
    // one window pixel per phone pixel at most
    s.clamp(min, model.scale.max(min))
}

impl Win {
    fn model(&self) -> &'static Model {
        self.sh.ui().model
    }

    /// The model's outline with the screen at the stream's aspect, once a stream has one.
    fn outline(&self) -> Outline {
        let (w, h) = (self.sh.video_w.load(Ordering::SeqCst), self.sh.video_h.load(Ordering::SeqCst));
        self.model().outline_for(Some((w, h)))
    }

    fn landscape(&self) -> bool {
        let (w, h) = (self.sh.video_w.load(Ordering::SeqCst), self.sh.video_h.load(Ordering::SeqCst));
        w > h && h != 0
    }

    fn button_rect(&self, i: usize) -> (f32, f32, f32, f32) {
        let (sx, sy, sw, _) = self.layout.sidebar;
        let (b, pad, sp) = (dip(self.dpi, 34.0), dip(self.dpi, 6.0), dip(self.dpi, 6.0));
        (sx + (sw - b) / 2.0, sy + pad + i as f32 * (b + sp), b, b)
    }

    fn button_at(&self, x: f32, y: f32) -> Option<Btn> {
        let over = {
            let ui = self.sh.ui();
            panel_shown(&ui, self.attached)
                .then(|| self.panel_button(ui.route))
                .and_then(|(b, r)| inside(r, x, y).then_some(b))
        };
        over.or_else(|| (0..BUTTONS.len()).find_map(|i| inside(self.button_rect(i), x, y).then_some(BUTTONS[i])))
    }

    fn screen_rect(&self) -> Rect {
        let (x, y, w, h, _) = self.layout.screen_px();
        (x as f32, y as f32, w as f32, h as f32)
    }

    /// The button to the other mode, low in the screen: "Use wired mode" in AirPlay mode, "Use
    /// AirPlay mode" in wired mode.
    fn panel_button(&self, route: Option<Route>) -> (Btn, Rect) {
        let (sx, sy, sw, sh) = self.screen_rect();
        let bh = dip(self.dpi, 34.0);
        let bw = (sw - dip(self.dpi, 32.0)).min(dip(self.dpi, 220.0)).max(1.0);
        let b = if route == Some(Route::Wired) { Btn::UseAirplay } else { Btn::UseWired };
        (b, (sx + (sw - bw) / 2.0, sy + sh - dip(self.dpi, 28.0) - bh, bw, bh))
    }

    /// A click on the mode button over the screen.
    fn on_mode_button(&mut self, b: Btn) {
        if matches!(b, Btn::UseAirplay | Btn::UseWired) {
            self.events.mode(b == Btn::UseWired);
        }
    }

    /// Flips key translation; the owner saves it and confirms with [`Handle::set_shortcuts`].
    fn on_keys_button(&mut self) {
        let on = {
            let mut u = self.sh.ui();
            u.shortcuts = !u.shortcuts;
            u.shortcuts
        };
        self.events.shortcuts(on);
    }

    /// Lays out at `scale` and sizes the window to match (keeps its top left).
    fn relayout(&mut self, scale: f32, move_window: bool) {
        let (m, o) = (self.model(), self.outline());
        let land = self.landscape();
        let s = clamp_scale(m, &o, land, scale, self.dpi);
        self.layout = Layout::new(&o, land, s, bar(self.dpi));
        if move_window {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    self.layout.width as i32,
                    self.layout.height as i32,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        self.apply_layout();
    }

    /// Region, video placement, the presenter's size, then the chrome.
    fn apply_layout(&mut self) {
        let l = &self.layout;
        let (x, y, w, h, r) = l.screen_px();
        self.sh.screen_w.store(w, Ordering::SeqCst);
        self.sh.screen_h.store(h, Ordering::SeqCst);
        if let Some(p) = self.sh.presenter.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            p.client_w.store(w, Ordering::Relaxed);
            p.client_h.store(h, Ordering::Relaxed);
            p.ring.notify();
        }
        unsafe {
            let g = &self.gfx;
            let _ = g.video.SetOffsetX2(x as f32);
            let _ = g.video.SetOffsetY2(y as f32);
            let _ = g.clip.SetLeft2(0.0);
            let _ = g.clip.SetTop2(0.0);
            let _ = g.clip.SetRight2(w as f32);
            let _ = g.clip.SetBottom2(h as f32);
            let _ = g.clip.SetTopLeftRadiusX2(r);
            let _ = g.clip.SetTopLeftRadiusY2(r);
            let _ = g.clip.SetTopRightRadiusX2(r);
            let _ = g.clip.SetTopRightRadiusY2(r);
            let _ = g.clip.SetBottomLeftRadiusX2(r);
            let _ = g.clip.SetBottomLeftRadiusY2(r);
            let _ = g.clip.SetBottomRightRadiusX2(r);
            let _ = g.clip.SetBottomRightRadiusY2(r);
            if let Some(c) = self.child {
                let _ = SetWindowPos(c, None, x, y, w as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            self.set_region();
        }
        self.draw();
    }

    /// Clicks outside the phone and the side bar go to the windows below.
    unsafe fn set_region(&self) {
        let l = &self.layout;
        let o = &l.outline;
        unsafe {
            let rr = |x: f32, y: f32, w: f32, h: f32, r: f32| {
                CreateRoundRectRgn(
                    x.floor() as i32 - 1,
                    y.floor() as i32 - 1,
                    (x + w).ceil() as i32 + 2,
                    (y + h).ceil() as i32 + 2,
                    (2.0 * r) as i32 + 2,
                    (2.0 * r) as i32 + 2,
                )
            };
            let (bx, by, bw, bh) = l.xf.rect(o.body.x, o.body.y, o.body.w, o.body.h);
            let rgn = rr(bx, by, bw, bh, o.body.r * l.scale);
            for k in &o.keys {
                let (kx, ky, kw, kh) = l.xf.rect(k.x, k.y, k.w, k.h);
                let kr = rr(kx, ky, kw, kh, k.r * l.scale);
                CombineRgn(Some(rgn), Some(rgn), Some(kr), RGN_OR);
                let _ = DeleteObject(kr.into());
            }
            let (sx, sy, sw, sh) = l.sidebar;
            let sr = rr(sx, sy, sw, sh, dip(self.dpi, 12.0));
            CombineRgn(Some(rgn), Some(rgn), Some(sr), RGN_OR);
            let _ = DeleteObject(sr.into());
            // the system owns the region from here
            SetWindowRgn(self.hwnd, Some(rgn), true);
        }
    }

    fn draw(&mut self) {
        if let Err(e) = self.try_draw() {
            eprintln!("mirror window: draw: {e}");
        }
    }

    fn try_draw(&mut self) -> windows::core::Result<()> {
        let (w, h) = (self.layout.width.max(1), self.layout.height.max(1));
        unsafe {
            if self.gfx.surface.as_ref().is_none_or(|s| s.1 != w || s.2 != h) {
                let s = self.gfx.dc.CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
                self.gfx.chrome.SetContent(&s)?;
                self.gfx.surface = Some((s, w, h));
            }
            let surface = self.gfx.surface.as_ref().unwrap().0.clone();
            let mut off = POINT::default();
            let dc: ID2D1DeviceContext = surface.BeginDraw(None, &mut off)?;
            dc.SetDpi(96.0, 96.0);
            let r = self.paint(&dc, off.x as f32, off.y as f32);
            let e = surface.EndDraw();
            r?;
            e?;
            self.gfx.dc.Commit()?;
        }
        Ok(())
    }

    unsafe fn paint(&self, dc: &ID2D1DeviceContext, ox: f32, oy: f32) -> windows::core::Result<()> {
        let l = &self.layout;
        let o = &l.outline;
        let ui = self.sh.ui();
        let s = l.scale;
        let brush = |c: u32, a: f32| -> windows::core::Result<ID2D1SolidColorBrush> {
            let col = D2D1_COLOR_F {
                r: ((c >> 16) & 255) as f32 / 255.0,
                g: ((c >> 8) & 255) as f32 / 255.0,
                b: (c & 255) as f32 / 255.0,
                a,
            };
            unsafe { dc.CreateSolidColorBrush(&col, None) }
        };
        let rr = |r: &RRect| D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() },
            radiusX: r.r,
            radiusY: r.r,
        };
        let px = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: ox, M32: oy };
        let pt = Matrix3x2 {
            M11: l.xf.a,
            M12: l.xf.b,
            M21: l.xf.c,
            M22: l.xf.d,
            M31: l.xf.e + ox,
            M32: l.xf.f + oy,
        };
        unsafe {
            // the surface's BeginDraw already opened the context; never BeginDraw/EndDraw it
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            dc.SetTransform(&pt);
            let frame = brush(0x3a3a3c, 1.0)?;
            let frame_hi = brush(0x6e6e73, 1.0)?;
            let black = brush(0x050505, 1.0)?;
            // side buttons, under the body's edge
            for k in &o.keys {
                dc.FillRoundedRectangle(&rr(k), &frame);
            }
            let body = self.gfx.d2f.CreateRoundedRectangleGeometry(&rr(&o.body))?;
            let inner = o.body.inset(o.band);
            let inner_g = self.gfx.d2f.CreateRoundedRectangleGeometry(&rr(&inner))?;
            let screen_g = self.gfx.d2f.CreateRoundedRectangleGeometry(&rr(&o.screen))?;
            // metal band: body minus inner; bezel: inner minus screen (the video shows through)
            let band = self.combine(&body, &inner_g)?;
            let bezel = self.combine(&inner_g, &screen_g)?;
            dc.FillGeometry(&band, &frame, None);
            dc.DrawRoundedRectangle(&rr(&o.body.inset(0.5 / s)), &frame_hi, 1.0 / s, None);
            dc.FillGeometry(&bezel, &black, None);
            if !self.attached {
                dc.FillGeometry(&screen_g, &brush(0x0c0c0e, 1.0)?, None);
            }
            match o.cutout {
                CutoutShape::Notch(n) => {
                    // its top corners sit in the bezel, so only the lower ones show round
                    let up = RRect { y: n.y - n.r, h: n.h + n.r, ..n };
                    dc.FillRoundedRectangle(&rr(&up), &black);
                }
                CutoutShape::Island(i) => dc.FillRoundedRectangle(&rr(&i), &black),
                CutoutShape::Home { cx, cy, r } => {
                    let e = D2D1_ELLIPSE { point: Vector2 { X: cx, Y: cy }, radiusX: r, radiusY: r };
                    dc.FillEllipse(&e, &brush(0x111113, 1.0)?);
                    dc.DrawEllipse(&e, &frame_hi, 1.2 / s, None);
                }
                CutoutShape::None => {}
            }
            dc.SetTransform(&px);
            let (sx, sy, sw, sh) = self.screen_rect();
            let panel = panel_shown(&ui, self.attached).then(|| self.panel_button(ui.route));
            // the mode button takes the bottom of the screen; text stays above it
            let bottom = panel.map_or(sy + sh, |p| p.1.1 - dip(self.dpi, 8.0));
            if !self.attached
                && let Some(t) = &ui.status
            {
                let pad = dip(self.dpi, 28.0);
                let r = D2D_RECT_F { left: sx + pad, top: sy, right: sx + sw - pad, bottom };
                let t: Vec<u16> = t.encode_utf16().collect();
                dc.DrawText(&t, &self.gfx.text, &r, &brush(0xa1a1a6, 1.0)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
            // back to AirPlay is the prominent one; wired mode stays plain
            if let Some((b, r)) = panel {
                let label = if b == Btn::UseAirplay { i18n::t("screen.useAirplay") } else { i18n::t("screen.useWired") };
                self.pill(dc, r, label, b == Btn::UseAirplay, b, &brush)?;
            }
            if let Some((t, _)) = &ui.hint {
                let (tw, th) = self.measure(t, &self.gfx.small);
                let (pw, ph) = (tw + dip(self.dpi, 28.0), th + dip(self.dpi, 14.0));
                let base = panel.map_or(sy + sh - dip(self.dpi, 36.0), |_| bottom);
                let r = D2D_RECT_F {
                    left: sx + (sw - pw) / 2.0,
                    top: base - ph,
                    right: sx + (sw + pw) / 2.0,
                    bottom: base,
                };
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: ph / 2.0, radiusY: ph / 2.0 }, &brush(0x1c1c1e, 0.9)?);
                let t: Vec<u16> = t.encode_utf16().collect();
                dc.DrawText(&t, &self.gfx.small, &r, &brush(0xf5f5f7, 1.0)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
            self.paint_sidebar(dc, &ui, &brush)?;
        }
        Ok(())
    }

    unsafe fn paint_sidebar(
        &self,
        dc: &ID2D1DeviceContext,
        ui: &Ui,
        brush: &dyn Fn(u32, f32) -> windows::core::Result<ID2D1SolidColorBrush>,
    ) -> windows::core::Result<()> {
        let (sx, sy, sw, sh) = self.layout.sidebar;
        let r = dip(self.dpi, 12.0);
        let bar = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + sh }, radiusX: r, radiusY: r };
        let white = brush(0xf5f5f7, 1.0)?;
        let dim = brush(0x8e8e93, 1.0)?;
        let faint = brush(0x8e8e93, 0.45)?;
        unsafe {
            dc.FillRoundedRectangle(&bar, &brush(0x1c1c1e, 0.96)?);
            dc.DrawRoundedRectangle(&bar, &brush(0xffffff, 0.12)?, 1.0, None);
            for (i, b) in BUTTONS.iter().enumerate() {
                let (bx, by, bw, bh) = self.button_rect(i);
                let cell = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: bx, top: by, right: bx + bw, bottom: by + bh },
                    radiusX: dip(self.dpi, 8.0),
                    radiusY: dip(self.dpi, 8.0),
                };
                let on = (*b == Btn::Remote && ui.remote == Remote::Locked) || (*b == Btn::Keys && ui.shortcuts);
                let inert = *b == Btn::Remote && remote_inert(ui);
                if on {
                    dc.FillRoundedRectangle(&cell, &brush(0x0a84ff, 1.0)?);
                } else if inert {
                    // dimmed: no hover or press feedback
                } else if self.pressed == Some(*b) {
                    dc.FillRoundedRectangle(&cell, &brush(0xffffff, 0.2)?);
                } else if self.hover == Some(*b) {
                    dc.FillRoundedRectangle(&cell, &brush(0xffffff, 0.1)?);
                }
                // icons on a 20 x 20 grid, centred
                let u = dip(self.dpi, 1.0);
                let (gx, gy) = (bx + (bw - 20.0 * u) / 2.0, by + (bh - 20.0 * u) / 2.0);
                let p = |x: f32, y: f32| Vector2 { X: gx + x * u, Y: gy + y * u };
                let sw = 1.6 * u;
                match b {
                    Btn::Remote => {
                        let pts = [p(5.0, 2.5), p(5.0, 16.0), p(8.6, 12.6), p(11.2, 17.6), p(13.4, 16.6), p(10.9, 11.6), p(15.6, 11.6)];
                        let g = self.poly(&pts, true)?;
                        dc.DrawGeometry(&g, if inert { &faint } else { &white }, sw, None);
                        if ui.remote == Remote::Pending {
                            let e = D2D1_ELLIPSE { point: p(16.5, 4.0), radiusX: 2.6 * u, radiusY: 2.6 * u };
                            dc.FillEllipse(&e, &brush(0xff9f0a, 1.0)?);
                        }
                    }
                    Btn::Audio => {
                        let c = if ui.audio { &white } else { &dim };
                        let pts = [p(3.0, 7.5), p(6.5, 7.5), p(10.5, 3.8), p(10.5, 16.2), p(6.5, 12.5), p(3.0, 12.5)];
                        let g = self.poly(&pts, true)?;
                        dc.DrawGeometry(&g, c, sw, None);
                        if ui.audio {
                            let arc = |r: f32| -> windows::core::Result<ID2D1PathGeometry1> {
                                let a = 0.75f32;
                                let (c0, s0) = (a.cos() * r, a.sin() * r);
                                let g = self.gfx.d2f.CreatePathGeometry()?;
                                let k = g.Open()?;
                                {
                                    k.BeginFigure(p(10.5 + c0, 10.0 - s0), D2D1_FIGURE_BEGIN_HOLLOW);
                                    k.AddArc(&D2D1_ARC_SEGMENT {
                                        point: p(10.5 + c0, 10.0 + s0),
                                        size: D2D_SIZE_F { width: r * u, height: r * u },
                                        rotationAngle: 0.0,
                                        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                                        arcSize: D2D1_ARC_SIZE_SMALL,
                                    });
                                    k.EndFigure(D2D1_FIGURE_END_OPEN);
                                    k.Close()?;
                                }
                                Ok(g)
                            };
                            dc.DrawGeometry(&arc(3.6)?, c, sw, None);
                            dc.DrawGeometry(&arc(6.6)?, c, sw, None);
                        } else {
                            dc.DrawLine(p(3.0, 3.0), p(17.0, 17.0), c, sw, None);
                        }
                    }
                    Btn::Close => {
                        dc.DrawLine(p(5.0, 5.0), p(15.0, 15.0), &white, sw, None);
                        dc.DrawLine(p(15.0, 5.0), p(5.0, 15.0), &white, sw, None);
                    }
                    // a keyboard: two rows of keys over a space bar
                    Btn::Keys => {
                        let c = if ui.shortcuts { &white } else { &dim };
                        let body = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F { left: p(2.5, 5.0).X, top: p(2.5, 5.0).Y, right: p(17.5, 15.0).X, bottom: p(17.5, 15.0).Y },
                            radiusX: 2.0 * u,
                            radiusY: 2.0 * u,
                        };
                        dc.DrawRoundedRectangle(&body, c, sw, None);
                        let k = 0.9 * u;
                        for (x, y) in [(6.0, 8.2), (8.67, 8.2), (11.33, 8.2), (14.0, 8.2), (6.0, 10.6), (8.67, 10.6), (11.33, 10.6), (14.0, 10.6)] {
                            dc.FillEllipse(&D2D1_ELLIPSE { point: p(x, y), radiusX: k, radiusY: k }, c);
                        }
                        dc.DrawLine(p(7.0, 12.9), p(13.0, 12.9), c, sw, None);
                    }
                    _ => {}
                }
            }
            if let Some(b) = self.tip {
                let i = BUTTONS.iter().position(|x| *x == b).unwrap_or(0);
                let (_, by, _, bh) = self.button_rect(i);
                let t = tip_text(b, ui);
                let (tw, th) = self.measure(t, &self.gfx.small);
                let (pw, ph) = (tw + dip(self.dpi, 16.0), th + dip(self.dpi, 10.0));
                let right = sx - dip(self.dpi, 8.0);
                let r = D2D_RECT_F { left: right - pw, top: by + (bh - ph) / 2.0, right, bottom: by + (bh + ph) / 2.0 };
                let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: dip(self.dpi, 6.0), radiusY: dip(self.dpi, 6.0) };
                dc.FillRoundedRectangle(&rr, &brush(0x2c2c2e, 0.97)?);
                dc.DrawRoundedRectangle(&rr, &brush(0xffffff, 0.12)?, 1.0, None);
                let t: Vec<u16> = t.encode_utf16().collect();
                dc.DrawText(&t, &self.gfx.small, &r, &white, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
        }
        Ok(())
    }

    /// A text button over the screen: blue when `active` (prominent), else dark with the side
    /// bar's hover and press feedback.
    unsafe fn pill(
        &self,
        dc: &ID2D1DeviceContext,
        r: Rect,
        label: &str,
        active: bool,
        b: Btn,
        brush: &dyn Fn(u32, f32) -> windows::core::Result<ID2D1SolidColorBrush>,
    ) -> windows::core::Result<()> {
        let rad = r.3 / 2.0;
        let rr = D2D1_ROUNDED_RECT { rect: d2r(r), radiusX: rad, radiusY: rad };
        unsafe {
            if active {
                dc.FillRoundedRectangle(&rr, &brush(0x0a84ff, 1.0)?);
            } else {
                dc.FillRoundedRectangle(&rr, &brush(0x2c2c2e, 0.96)?);
                if self.pressed == Some(b) {
                    dc.FillRoundedRectangle(&rr, &brush(0xffffff, 0.2)?);
                } else if self.hover == Some(b) {
                    dc.FillRoundedRectangle(&rr, &brush(0xffffff, 0.1)?);
                }
                dc.DrawRoundedRectangle(&rr, &brush(0xffffff, 0.12)?, 1.0, None);
            }
            let t: Vec<u16> = label.encode_utf16().collect();
            dc.DrawText(&t, &self.gfx.small, &d2r(r), &brush(0xf5f5f7, 1.0)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }
        Ok(())
    }

    fn combine(&self, a: &ID2D1RoundedRectangleGeometry, b: &ID2D1RoundedRectangleGeometry) -> windows::core::Result<ID2D1PathGeometry> {
        unsafe {
            let g = self.gfx.d2f.CreatePathGeometry()?;
            let k = g.Open()?;
            a.CombineWithGeometry(b, D2D1_COMBINE_MODE_EXCLUDE, None, 0.05, &k)?;
            k.Close()?;
            Ok(g.cast()?)
        }
    }

    fn poly(&self, pts: &[Vector2], closed: bool) -> windows::core::Result<ID2D1PathGeometry> {
        unsafe {
            let g = self.gfx.d2f.CreatePathGeometry()?;
            let k = g.Open()?;
            k.SetFillMode(D2D1_FILL_MODE_WINDING);
            k.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
            k.AddLines(&pts[1..]);
            k.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
            k.Close()?;
            Ok(g.cast()?)
        }
    }

    fn measure(&self, t: &str, f: &IDWriteTextFormat) -> (f32, f32) {
        let t: Vec<u16> = t.encode_utf16().collect();
        unsafe {
            let Ok(lay) = self.gfx.dwrite.CreateTextLayout(&t, f, 4000.0, 400.0) else { return (100.0, 16.0) };
            let mut m = DWRITE_TEXT_METRICS::default();
            if lay.GetMetrics(&mut m).is_err() {
                return (100.0, 16.0);
            }
            (m.widthIncludingTrailingWhitespace.ceil(), m.height.ceil())
        }
    }

    fn hit(&self, x: f32, y: f32) -> u32 {
        let l = &self.layout;
        if l.in_sidebar(x, y) {
            return if self.button_at(x, y).is_some() { HTCLIENT } else { HTCAPTION };
        }
        let (px, py, pw, ph) = l.phone;
        let e = dip(self.dpi, 8.0);
        let c = dip(self.dpi, 22.0);
        if x >= px && y >= py && x < px + pw && y < py + ph {
            let (left, right) = (x < px + e, x >= px + pw - e);
            let (top, bottom) = (y < py + e, y >= py + ph - e);
            let (lc, rc) = (x < px + c, x >= px + pw - c);
            let (tc, bc) = (y < py + c, y >= py + ph - c);
            let edge = match () {
                _ if (top && lc) || (left && tc) => Some(HTTOPLEFT),
                _ if (top && rc) || (right && tc) => Some(HTTOPRIGHT),
                _ if (bottom && lc) || (left && bc) => Some(HTBOTTOMLEFT),
                _ if (bottom && rc) || (right && bc) => Some(HTBOTTOMRIGHT),
                _ if top => Some(HTTOP),
                _ if bottom => Some(HTBOTTOM),
                _ if left => Some(HTLEFT),
                _ if right => Some(HTRIGHT),
                _ => None,
            };
            if let Some(h) = edge {
                return h;
            }
            if l.in_screen(x, y) {
                return HTCLIENT;
            }
            return HTCAPTION;
        }
        HTNOWHERE
    }

    /// While remote control has the PC's input, the cursor stays hidden on the phone's screen.
    fn apply_lock(&mut self) {
        let want = self.sh.ui().remote == Remote::Locked;
        if want == self.locked {
            self.draw();
            return;
        }
        self.locked = want;
        unsafe {
            if want {
                let (x, y, w, h, _) = self.layout.screen_px();
                let mut p = POINT { x, y };
                let _ = ClientToScreen(self.hwnd, &mut p);
                let r = RECT { left: p.x, top: p.y, right: p.x + w as i32, bottom: p.y + h as i32 };
                let _ = SetCursorPos(p.x + w as i32 / 2, p.y + h as i32 / 2);
                let _ = ClipCursor(Some(&r));
                SetCursor(None);
                self.sh.ui().hint = Some((lock_hint().into(), true));
                SetTimer(Some(self.hwnd), TIMER_HINT, 3000, None);
            } else {
                let _ = ClipCursor(None);
                SetCursor(LoadCursorW(None, IDC_ARROW).ok());
                let mut u = self.sh.ui();
                if u.hint.as_ref().is_some_and(|h| h.0 == lock_hint()) {
                    u.hint = None;
                }
            }
        }
        self.draw();
    }

    /// Input reached the window while it was locked, so nothing takes it: never trap the user.
    fn lose_lock(&mut self) {
        self.sh.ui().remote = Remote::Off;
        self.apply_lock();
        self.events.lock_lost();
    }

    fn set_hover(&mut self, b: Option<Btn>) {
        if self.hover == b {
            return;
        }
        self.hover = b;
        if self.tip.is_some() && self.tip != b {
            self.tip = None;
        }
        unsafe {
            if b.is_some_and(on_side) {
                SetTimer(Some(self.hwnd), TIMER_TIP, 450, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_TIP);
            }
        }
        self.draw();
    }

    fn on_attach(&mut self) {
        let sc = self.sh.sc.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(SendSc(sc)) = sc {
            unsafe {
                let _ = self.gfx.video.SetContent(&sc);
            }
        }
        self.attached = true;
        self.draw();
    }

    fn on_claim(&mut self) {
        if let Some(c) = self.child {
            unsafe {
                let _ = ShowWindow(c, SW_SHOWNA);
            }
            self.attached = true;
            self.draw();
        }
    }

    fn on_detach(&mut self) {
        if self.sh.presenter.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return; // another presenter claimed it since
        }
        unsafe {
            let _ = self.gfx.video.SetContent(None::<&windows::core::IUnknown>);
            if let Some(c) = self.child {
                let _ = ShowWindow(c, SW_HIDE);
            }
        }
        self.attached = false;
        self.draw();
    }
}

fn gfx_for(hwnd: HWND, kind: EmbedKind, dpi: u32) -> Result<Gfx, String> {
    fn e(w: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |x| format!("{w}: {x}")
    }
    unsafe {
        let (d3d, _warp) = gpu::d3d11::d3d::create_ui_device()?;
        let dxgi: IDXGIDevice = d3d.cast().map_err(e("IDXGIDevice"))?;
        let d2f: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(e("D2D1CreateFactory"))?;
        let d2d = d2f.CreateDevice(&dxgi).map_err(e("ID2D1Device"))?;
        let dc: IDCompositionDesktopDevice = DCompositionCreateDevice2(&d2d).map_err(e("DCompositionCreateDevice2"))?;
        // topmost: the chrome goes above a child window's swap chain
        let target = dc.CreateTargetForHwnd(hwnd, kind == EmbedKind::ChildHwnd).map_err(e("CreateTargetForHwnd"))?;
        let root = dc.CreateVisual().map_err(e("visual"))?;
        let video = dc.CreateVisual().map_err(e("visual"))?;
        let chrome = dc.CreateVisual().map_err(e("visual"))?;
        root.AddVisual(&video, false, None::<&IDCompositionVisual>).map_err(e("AddVisual"))?;
        root.AddVisual(&chrome, true, &video).map_err(e("AddVisual"))?;
        let clip = dc.CreateRectangleClip().map_err(e("clip"))?;
        video.SetClip(&clip).map_err(e("SetClip"))?;
        target.SetRoot(&root).map_err(e("SetRoot"))?;
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(e("DWriteCreateFactory"))?;
        let fmt = |size: f32| -> Result<IDWriteTextFormat, String> {
            let f = dwrite
                .CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, dip(dpi, size), w!(""))
                .map_err(e("CreateTextFormat"))?;
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            Ok(f)
        };
        Ok(Gfx { text: fmt(15.0)?, small: fmt(12.5)?, dwrite, d2f, dc, _target: target, root, video, chrome, clip, surface: None })
    }
}

fn ui_thread(sh: Arc<Shared>, title: String, events: Arc<dyn Events>, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("TetherlyMirrorWindow");
        let icon = LoadIconW(Some(inst.into()), PCWSTR(32512 as *const u16)).ok();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: icon.unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let child_class = w!("TetherlyMirrorVideo");
        let cc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(child_proc),
            hInstance: inst.into(),
            lpszClassName: child_class,
            ..Default::default()
        };
        RegisterClassExW(&cc);

        // the monitor under the cursor
        let mut cur = POINT::default();
        let _ = GetCursorPos(&mut cur);
        let mon = MonitorFromPoint(cur, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let dpi = dx.max(96);
        let model = sh.ui().model;
        let o = model.outline();
        let s = clamp_scale(model, &o, false, Layout::scale_for_height(&o, false, (work.bottom - work.top) as f32 * 0.82), dpi);
        let layout = Layout::new(&o, false, s, bar(dpi));
        let (x, y) = (
            work.left + ((work.right - work.left) - layout.width as i32) / 2,
            work.top + ((work.bottom - work.top) - layout.height as i32) / 2,
        );
        let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let hwnd = match CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
            class,
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_SYSMENU,
            x,
            y,
            layout.width as i32,
            layout.height as i32,
            None,
            None,
            Some(inst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(format!("CreateWindowEx: {e}")));
                return;
            }
        };
        let dpi = GetDpiForWindow(hwnd).max(96);
        // no Windows 11 rounding or border: the outline is the window
        let round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
        let none: u32 = 0xFFFF_FFFE;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as _, 4);
        let child = if sh.kind == EmbedKind::ChildHwnd {
            CreateWindowExW(WINDOW_EX_STYLE(0), child_class, w!(""), WS_CHILD | WS_CLIPSIBLINGS, 0, 0, 1, 1, Some(hwnd), None, Some(inst.into()), None).ok()
        } else {
            None
        };
        if let Some(c) = child {
            sh.child.store(c.0 as isize, Ordering::SeqCst);
        }
        let gfx = match gfx_for(hwnd, sh.kind, dpi) {
            Ok(g) => g,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err(e));
                return;
            }
        };
        let mut win = Box::new(Win {
            sh: sh.clone(),
            events,
            hwnd,
            child,
            dpi,
            layout,
            gfx,
            hover: None,
            pressed: None,
            tip: None,
            tracking: false,
            attached: false,
            locked: false,
        });
        win.relayout(s, true);
        let _ = win.gfx.root.SetOffsetX2(0.0);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *win as *mut Win as isize);
        sh.hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
        sh.alive.store(true, Ordering::SeqCst);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = ready.send(Ok(()));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        sh.alive.store(false, Ordering::SeqCst);
        sh.hwnd.store(0, Ordering::SeqCst);
        drop(win);
    }
}

unsafe extern "system" fn child_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => LRESULT(1), // never let GDI paint over the swap chain
        // clicks and the cursor belong to the window under it
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => unsafe { DefWindowProcW(h, m, w, l) },
    }
}

fn xy(l: LPARAM) -> (f32, f32) {
    ((l.0 & 0xFFFF) as i16 as f32, ((l.0 >> 16) & 0xFFFF) as i16 as f32)
}

unsafe extern "system" fn wnd_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let p = unsafe { GetWindowLongPtrW(h, GWLP_USERDATA) } as *mut Win;
    let Some(win) = (unsafe { p.as_mut() }) else {
        if m == WM_NCCALCSIZE && wp.0 != 0 {
            return LRESULT(0);
        }
        return unsafe { DefWindowProcW(h, m, wp, lp) };
    };
    unsafe {
        match m {
            // the whole window is client: no frame
            WM_NCCALCSIZE if wp.0 != 0 => return LRESULT(0),
            WM_ACTIVATE if win.locked && (wp.0 & 0xFFFF) as u32 != WA_INACTIVE => {
                win.events.refocused();
            }
            WM_NCHITTEST => {
                let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
                let _ = ScreenToClient(h, &mut pt);
                return LRESULT(win.hit(pt.x as f32, pt.y as f32) as isize);
            }
            // a double click on the bezel would maximize
            WM_NCLBUTTONDBLCLK => return LRESULT(0),
            WM_SETCURSOR => {
                if win.locked {
                    SetCursor(None);
                    return LRESULT(1);
                }
            }
            WM_GETMINMAXINFO => {
                let mm = &mut *(lp.0 as *mut MINMAXINFO);
                let (m, o) = (win.model(), win.outline());
                let land = win.landscape();
                let s = clamp_scale(m, &o, land, 0.0, win.dpi);
                let l = Layout::new(&o, land, s, bar(win.dpi));
                mm.ptMinTrackSize = POINT { x: l.width as i32, y: l.height as i32 };
                return LRESULT(0);
            }
            WM_SIZING => {
                let r = &mut *(lp.0 as *mut RECT);
                let (m, o) = (win.model(), win.outline());
                let land = win.landscape();
                let b = bar(win.dpi);
                let edge = wp.0 as u32;
                let s = if edge == WMSZ_LEFT || edge == WMSZ_RIGHT {
                    Layout::scale_for_width(&o, land, (r.right - r.left) as f32, b)
                } else {
                    Layout::scale_for_height(&o, land, (r.bottom - r.top) as f32)
                };
                let l = Layout::new(&o, land, clamp_scale(m, &o, land, s, win.dpi), b);
                let (w, hh) = (l.width as i32, l.height as i32);
                if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
                    r.left = r.right - w;
                } else {
                    r.right = r.left + w;
                }
                if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
                    r.top = r.bottom - hh;
                } else {
                    r.bottom = r.top + hh;
                }
                return LRESULT(1);
            }
            WM_SIZE => {
                let (cw, ch) = ((lp.0 & 0xFFFF) as u32, ((lp.0 >> 16) & 0xFFFF) as u32);
                if wp.0 as u32 != SIZE_MINIMIZED && cw > 0 && (cw != win.layout.width || ch != win.layout.height) {
                    let o = win.outline();
                    let land = win.landscape();
                    let s = Layout::scale_for_height(&o, land, ch as f32)
                        .min(Layout::scale_for_width(&o, land, cw as f32, bar(win.dpi)));
                    win.relayout(s, false);
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                win.dpi = ((wp.0 & 0xFFFF) as u32).max(96);
                let r = &*(lp.0 as *const RECT);
                if let Ok(g) = gfx_for_dpi(win) {
                    win.gfx.text = g.0;
                    win.gfx.small = g.1;
                }
                let s = win.layout.scale;
                let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                win.relayout(s, true);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                if !win.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                    let _ = TrackMouseEvent(&mut t);
                    win.tracking = true;
                }
                let (x, y) = xy(lp);
                let b = win.button_at(x, y);
                win.set_hover(b);
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                win.tracking = false;
                win.pressed = None;
                win.set_hover(None);
                return LRESULT(0);
            }
            WM_NCMOUSEMOVE => {
                win.set_hover(None);
            }
            // the mouse hook swallows all of these while remote control has the input: one here
            // means it is gone, and a hidden, clipped cursor nobody drives would trap the user
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
                if win.locked =>
            {
                win.lose_lock();
                return LRESULT(0);
            }
            // keys never let go here (only a held Escape does, in the capture layer; the capture layer forwards keys
            // its hook missed), and Alt or F10 must not open the menu
            WM_KEYDOWN | WM_SYSKEYDOWN if win.locked => {
                win.events.key_reached(m, wp.0);
                return LRESULT(0);
            }
            WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR if win.locked => {
                return LRESULT(0);
            }
            WM_SYSCOMMAND if win.locked && (wp.0 & 0xFFF0) as u32 == SC_KEYMENU => return LRESULT(0),
            WM_LBUTTONDOWN => {
                let (x, y) = xy(lp);
                win.pressed = win.button_at(x, y);
                if win.pressed.is_some() {
                    SetCapture(h);
                    win.draw();
                }
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let (x, y) = xy(lp);
                let was = win.pressed.take();
                let _ = ReleaseCapture();
                if was.is_some() && was == win.button_at(x, y) {
                    win.tip = None;
                    let ev = win.events.clone();
                    match was {
                        // dimmed: the click shows why instead
                        Some(Btn::Remote) if remote_inert(&win.sh.ui()) => win.tip = Some(Btn::Remote),
                        Some(Btn::Remote) => ev.remote(),
                        Some(Btn::Audio) => ev.audio(),
                        Some(Btn::Keys) => win.on_keys_button(),
                        Some(Btn::Close) => {
                            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                        Some(b) => win.on_mode_button(b),
                        None => {}
                    }
                }
                win.draw();
                return LRESULT(0);
            }
            WM_TIMER => {
                match wp.0 {
                    TIMER_TIP => {
                        let _ = KillTimer(Some(h), TIMER_TIP);
                        win.tip = win.hover;
                        win.draw();
                    }
                    TIMER_HINT => {
                        let _ = KillTimer(Some(h), TIMER_HINT);
                        let mut u = win.sh.ui();
                        if u.hint.as_ref().is_some_and(|x| x.1) {
                            u.hint = None;
                        }
                        drop(u);
                        win.draw();
                    }
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_REFRESH => {
                if win.sh.ui().hint.as_ref().is_some_and(|x| x.1) {
                    SetTimer(Some(h), TIMER_HINT, 3000, None);
                }
                win.draw();
                return LRESULT(0);
            }
            WM_REMOTE => {
                win.apply_lock();
                return LRESULT(0);
            }
            WM_CLAIM => {
                win.on_claim();
                return LRESULT(0);
            }
            WM_ATTACH => {
                win.on_attach();
                return LRESULT(0);
            }
            WM_DETACH => {
                win.on_detach();
                return LRESULT(0);
            }
            WM_VIDEO => {
                // a turn keeps the phone's size: the same pixels per point
                let s = win.layout.scale;
                win.relayout(s, true);
                return LRESULT(0);
            }
            WM_FOCUS => {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
                return LRESULT(0);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_DESTROY => {
                let _ = ClipCursor(None);
                win.sh.alive.store(false, Ordering::SeqCst);
                win.events.closed();
                SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(h, m, wp, lp)
    }
}

fn gfx_for_dpi(win: &Win) -> Result<(IDWriteTextFormat, IDWriteTextFormat), String> {
    unsafe {
        let mk = |size: f32| -> Result<IDWriteTextFormat, String> {
            let f = win
                .gfx
                .dwrite
                .CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, dip(win.dpi, size), w!(""))
                .map_err(|e| e.to_string())?;
            let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            Ok(f)
        };
        Ok((mk(15.0)?, mk(12.5)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ui(route: Option<Route>, cable: bool, wifi: bool) -> Ui {
        Ui {
            status: None,
            remote: Remote::Off,
            audio: false,
            model: &crate::outline::GENERIC,
            hint: None,
            remote_blocked: None,
            route,
            cable,
            wifi,
            shortcuts: false,
        }
    }

    #[test]
    fn mode_buttons_show_only_when_the_other_mode_can_run() {
        // AirPlay mode: "Use wired mode" needs the cable
        assert!(panel_shown(&ui(Some(Route::Airplay), true, false), false));
        assert!(!panel_shown(&ui(Some(Route::Airplay), false, true), false));
        // wired mode: "Use AirPlay mode" needs Wi-Fi
        assert!(panel_shown(&ui(Some(Route::Wired), false, true), false));
        assert!(!panel_shown(&ui(Some(Route::Wired), true, false), false));
        // never over a picture, with no route, or while input is taken
        assert!(!panel_shown(&ui(Some(Route::Airplay), true, true), true));
        assert!(!panel_shown(&ui(None, true, true), false));
        let mut u = ui(Some(Route::Wired), true, true);
        u.remote = Remote::Locked;
        assert!(!panel_shown(&u, false));
    }

    #[test]
    fn the_side_bar_has_key_translation_not_a_mode_button() {
        assert_eq!(BUTTONS, [Btn::Remote, Btn::Audio, Btn::Keys, Btn::Close]);
        let mut u = ui(None, false, false);
        let off = tip_text(Btn::Keys, &u).to_string();
        u.shortcuts = true;
        let on = tip_text(Btn::Keys, &u);
        assert!(off.contains("off") && on.contains("on"));
        for t in [off.as_str(), on] {
            assert!(!t.contains('\u{2014}') && !t.contains('\u{2013}') && !t.contains(" - "), "{t}");
        }
    }
}
