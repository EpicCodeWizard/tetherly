//! The window manager: core's window intents (`tetherly_core::ui::WindowIntents`) on GPUI windows,
//! one per label (`uiwin::MAIN`, `PHONE`, `PHOTOS`, `CAMERA_SETTINGS`, `MIC_SETTINGS`; `MIRROR` is
//! core's own native window and never comes here).
//!
//! - Each view module registers a factory for its label ([`register`]); `build` opens the window
//!   hidden with that view inside a [`WindowRoot`] (base font, colours, theme tracking).
//! - Windows open hidden (`show: false`), then tell core `ui_ready`; core decides when to show
//!   (the main window waits for the startup admin step, Phone and Photos are prewarmed hidden).
//! - Close requests go through core: Phone and Photos hide (`uiwin::hide_on_close`), the main
//!   window hides to the tray, the settings windows close for real.
//! - Hidden windows cost nothing: gpui-fast parks a hidden window's frames.
//! - Live windows (phone calls, photos video, camera and mic previews) keep full frame rate when
//!   unfocused; the main window keeps gpui-fast's 30 fps idle throttle (gpui-fastest.md, section 3).
//!
//! `exists`, `is_visible` and `hwnd` answer from any thread; everything else runs on the UI thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use gpui_kit::*;
use tetherly_core::uiwin::{self, CAMERA_SETTINGS, MAIN, MIC_SETTINGS, PHONE, PHOTOS};
use tetherly_core::winstate;

use crate::shell::{self, on_ui, with_ui};
use crate::theme::{self, Scope};
use crate::{core, fonts};

/// Builds a window's content view.
pub type ViewFactory = fn(&mut Window, &mut App) -> AnyView;

/// What a label's window is like.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub scope: Scope,
    /// Full frame rate when unfocused or on battery saver (video, calls, meters).
    pub live: bool,
    pub resizable: bool,
}

pub fn kind(label: &str) -> Kind {
    match label {
        PHONE => Kind { scope: Scope::IPhone, live: true, resizable: true },
        PHOTOS => Kind { scope: Scope::IPhone, live: true, resizable: true },
        CAMERA_SETTINGS | MIC_SETTINGS => Kind { scope: Scope::Av, live: true, resizable: true },
        _ => Kind { scope: Scope::Main, live: false, resizable: true },
    }
}

const LABELS: [&str; 5] = [MAIN, PHONE, PHOTOS, CAMERA_SETTINGS, MIC_SETTINGS];

fn static_label(label: &str) -> Option<&'static str> {
    LABELS.iter().copied().find(|l| *l == label)
}

static FACTORIES: Mutex<Vec<(&'static str, ViewFactory)>> = Mutex::new(Vec::new());

/// From a view module's `register()`, before the app runs.
pub fn register(label: &'static str, f: ViewFactory) {
    let mut v = FACTORIES.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|(l, _)| *l != label);
    v.push((label, f));
}

fn factory(label: &str) -> Option<ViewFactory> {
    FACTORIES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(l, _)| *l == label).map(|(_, f)| *f)
}

/// What any thread may ask about a window.
#[derive(Default)]
struct Info {
    visible: bool,
    hwnd: Option<isize>,
    /// The GPUI window exists (opening is async).
    ready: bool,
    /// A show came before the window was ready.
    pending_show: bool,
    /// Tells this window's entry from a later window with the same label.
    generation: u64,
}

static INFO: Mutex<Option<HashMap<&'static str, Info>>> = Mutex::new(None);
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn info<R>(f: impl FnOnce(&mut HashMap<&'static str, Info>) -> R) -> R {
    let mut g = INFO.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

thread_local! {
    static HANDLES: RefCell<HashMap<&'static str, AnyWindowHandle>> = RefCell::new(HashMap::new());
}

fn handle(label: &str) -> Option<AnyWindowHandle> {
    HANDLES.with(|h| h.borrow().get(label).copied())
}

/// Runs `f` on the label's window, on the UI thread.
fn with_window(label: &'static str, f: impl FnOnce(&mut Window, &mut App) + Send + 'static) {
    on_ui(move |cx| {
        if let Some(h) = handle(label) {
            let _ = cx.update(|cx| h.update(cx, |_, window, cx| f(window, cx)));
        }
    });
}

pub fn exists(label: &str) -> bool {
    info(|m| m.contains_key(label))
}

pub fn is_visible(label: &str) -> bool {
    info(|m| m.get(label).is_some_and(|i| i.visible))
}

pub fn hwnd(label: &str) -> Option<isize> {
    info(|m| m.get(label).and_then(|i| i.hwnd))
}

/// Opens the label's window hidden. Core calls it on the UI thread.
pub fn build(label: &str) -> Result<(), String> {
    let label = static_label(label).ok_or_else(|| format!("unknown window {label}"))?;
    if exists(label) {
        return Ok(());
    }
    let f = factory(label).ok_or_else(|| format!("the {label} window is not in the GPUI app yet"))?;
    let spec = uiwin::spec(label).ok_or_else(|| format!("unknown window {label}"))?;
    let cx = shell::current().ok_or("not on the UI thread")?;
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    info(|m| m.insert(label, Info { generation, ..Default::default() }));
    let task = cx.update(|cx| {
        let options = options(label, &spec, cx);
        cx.open_window(options, move |window, cx| {
            theme::set_window_scope(window.window_handle().window_id(), kind(label).scope, cx);
            let hwnd = native::hwnd(window);
            if let Some(h) = hwnd {
                native::tao_frame(h);
                // only the main window gets a saved place; the others open where
                // Windows puts a new window (CW_USEDEFAULT)
                if label != MAIN {
                    native::os_default_place(h);
                }
            }
            info(|m| {
                if let Some(i) = m.get_mut(label).filter(|i| i.generation == generation) {
                    i.hwnd = hwnd;
                }
            });
            window.on_window_should_close(cx, move |window, cx| close_request(label, window, cx));
            if label == MAIN {
                tetherly_core::boottrace::mark("main window opened");
            }
            let content = f(window, cx);
            cx.new(|cx| WindowRoot::new(label, generation, content, window, cx))
        })
    });
    cx.spawn(async move |cx| match task.await {
        Ok(h) => {
            HANDLES.with(|m| m.borrow_mut().insert(label, h.into()));
            let show = info(|m| match m.get_mut(label).filter(|i| i.generation == generation) {
                Some(i) => {
                    i.ready = true;
                    std::mem::take(&mut i.pending_show)
                }
                None => false,
            });
            if show {
                show_now(label, cx);
            }
            if label == MAIN {
                tetherly_core::boottrace::mark("main window built");
            }
            // the view is built and lays out on its first frame: core shows it now if it may
            with_ui(cx, || {
                uiwin::ui_ready(core::app(), label);
            });
        }
        Err(e) => {
            info(|m| m.remove(label));
            eprintln!("{label} window: {e}");
        }
    })
    .detach();
    Ok(())
}

fn options(label: &'static str, spec: &uiwin::WinSpec, cx: &App) -> WindowOptions {
    let k = kind(label);
    let size = size(px(spec.w as f32), px(spec.h as f32));
    let (bounds, display_id) =
        if label == MAIN { main_bounds(spec, cx) } else { (WindowBounds::Windowed(Bounds::centered(None, size, cx)), None) };
    let defaults = WindowOptions::default();
    WindowOptions {
        window_bounds: Some(bounds),
        display_id,
        titlebar: Some(TitlebarOptions { title: Some(spec.title.into()), appears_transparent: true, traffic_light_position: None }),
        focus: false,
        show: false,
        is_resizable: k.resizable,
        window_min_size: Some(gpui_kit::size(px(spec.min_w as f32), px(spec.min_h as f32))),
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("Tetherly".into()),
        inactive_frame_interval: if k.live { None } else { defaults.inactive_frame_interval },
        low_power_frame_interval: if k.live { None } else { defaults.low_power_frame_interval },
        ..defaults
    }
}

/// The main window where it was last, if that is still on a monitor, on that monitor (full screen
/// goes to the window's monitor as GPUI knows it, which is the primary one unless told).
///
/// `window-main.json` keeps the format of earlier releases, so it stays compatible with them: the
/// outer position (the window rect, with its invisible resize border and the 1 px top frame) and
/// the inner size.
fn main_bounds(spec: &uiwin::WinSpec, cx: &App) -> (WindowBounds, Option<DisplayId>) {
    let normal = Bounds::centered(None, size(px(spec.w as f32), px(spec.h as f32)), cx);
    let Some(p) = winstate::load() else { return (WindowBounds::Windowed(normal), None) };
    let displays = cx.displays();
    let areas: Vec<winstate::Area> = displays
        .iter()
        .map(|d| {
            let b = d.visible_bounds();
            (f32::from(b.origin.x) as f64, f32::from(b.origin.y) as f64, f32::from(b.size.width) as f64, f32::from(b.size.height) as f64)
        })
        .collect();
    if !winstate::on_screen(&p, &areas, (spec.min_w, spec.min_h)) {
        return (WindowBounds::Windowed(normal), None);
    }
    let (cx_, cy_) = (p.x + p.w / 2., p.y + p.h / 2.);
    let display = displays
        .iter()
        .find(|d| {
            let b = d.bounds();
            let (x, y, w, h) =
                (f32::from(b.origin.x) as f64, f32::from(b.origin.y) as f64, f32::from(b.size.width) as f64, f32::from(b.size.height) as f64);
            cx_ >= x && cx_ < x + w && cy_ >= y && cy_ < y + h
        })
        .map(|d| d.id());
    let (dx, dy) = native::outer_to_client(p.x, p.y);
    let b = Bounds::new(point(px((p.x + dx) as f32), px((p.y + dy) as f32)), size(px(p.w as f32), px(p.h as f32)));
    // built full screen at once, as tao's builder does (no windowed frame first)
    let bounds = if p.fullscreen {
        WindowBounds::Fullscreen(b)
    } else if p.maximized {
        WindowBounds::Maximized(b)
    } else {
        WindowBounds::Windowed(b)
    };
    (bounds, display)
}

fn save_place(window: &Window) {
    // outer position and inner size, compatible with earlier releases
    let rect = native::hwnd(window).and_then(native::outer_and_inner).or_else(|| {
        let b = window.window_bounds().get_bounds();
        Some((
            f32::from(b.origin.x) as f64,
            f32::from(b.origin.y) as f64,
            f32::from(b.size.width) as f64,
            f32::from(b.size.height) as f64,
        ))
    });
    winstate::save(winstate::Observed {
        minimized: false,
        visible: true,
        maximized: window.is_maximized(),
        fullscreen: window.is_fullscreen(),
        rect,
    });
}

/// Restore, show and focus. From any thread.
pub fn show(label: &str) {
    let Some(label) = static_label(label) else { return };
    let ready = info(|m| match m.get_mut(label) {
        Some(i) => {
            i.visible = true;
            if !i.ready {
                i.pending_show = true;
            }
            i.ready
        }
        None => false,
    });
    if ready {
        on_ui(move |cx| show_now(label, cx));
    }
}

fn show_now(label: &'static str, cx: &AsyncApp) {
    if let Some(h) = handle(label) {
        let _ = cx.update(|cx| {
            h.update(cx, |_, window, _| {
                native::show(window);
                window.activate_window();
                window.refresh();
                if label == MAIN {
                    first_frame_mark(window);
                }
            })
        });
    }
}

/// The main window's first frame on screen: the frame after the first one drawn while visible
/// starts once that one was presented.
fn first_frame_mark(window: &mut Window) {
    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tetherly_core::boottrace::mark("main window shown");
    window.on_next_frame(|window, _| {
        window.on_next_frame(|_, _| tetherly_core::app::first_frame());
        window.refresh();
    });
}

/// Hides a kept window (it stays built). From any thread.
pub fn hide(label: &str) {
    let Some(label) = static_label(label) else { return };
    info(|m| {
        if let Some(i) = m.get_mut(label) {
            i.visible = false;
            i.pending_show = false;
        }
    });
    with_window(label, move |window, _| {
        if label == MAIN {
            save_place(window);
        }
        native::hide(window);
    });
}

/// A close as if the user clicked the close button.
pub fn close(label: &str) {
    let Some(label) = static_label(label) else { return };
    with_window(label, move |window, cx| {
        if close_request(label, window, cx) {
            window.remove_window();
        }
    });
}

/// Gone at once, without a close request.
pub fn destroy(label: &str) {
    let Some(label) = static_label(label) else { return };
    info(|m| {
        if let Some(i) = m.get_mut(label) {
            i.visible = false;
        }
    });
    with_window(label, |window, _| window.remove_window());
}

/// True when the window may close; otherwise core hid it (Phone, Photos) or it went to the tray.
fn close_request(label: &'static str, window: &mut Window, _cx: &mut App) -> bool {
    if tetherly_core::app::shutting_down() {
        return true;
    }
    let app = core::app();
    if uiwin::hide_on_close(app, label) {
        return false;
    }
    if label == MAIN && !TRAY.load(std::sync::atomic::Ordering::SeqCst) {
        // no tray to come back from: closing the window ends the app, features first
        tetherly_core::app::begin_shutdown(app);
        return false;
    }
    if label == MAIN {
        // the tray keeps the app; hidden rather than destroyed, so it opens again at once
        save_place(window);
        info(|m| {
            if let Some(i) = m.get_mut(MAIN) {
                i.visible = false;
            }
        });
        native::hide(window);
        uiwin::destroyed(app, MAIN);
        return false;
    }
    true
}

static TRAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The tray icon is up (shell's tray module): closing the main window hides it to the tray
/// instead of ending the app.
pub fn set_tray_present(on: bool) {
    TRAY.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// Every window's root: the window's base text style and background, light and dark tracking,
/// the main window's place, and core told when the window is gone.
pub struct WindowRoot {
    label: &'static str,
    content: AnyView,
    save: Option<Task<()>>,
    /// redraws the caption buttons when maximize flips
    maximized: bool,
    _subs: Vec<Subscription>,
}

impl WindowRoot {
    fn new(label: &'static str, generation: u64, content: AnyView, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subs = vec![
            cx.observe_window_appearance(window, |_, window, cx| {
                theme::set_dark(theme::is_dark(window.appearance()), cx);
            }),
            cx.on_release(move |_, cx| released(label, generation, cx)),
            cx.observe_window_bounds(window, |this: &mut Self, window, cx| {
                let m = window.is_maximized();
                if m != this.maximized {
                    this.maximized = m;
                    cx.notify();
                }
            }),
        ];
        if label == MAIN {
            subs.push(cx.observe_window_bounds(window, |this: &mut Self, window, cx| {
                if !window.is_visible() {
                    return;
                }
                // a drag sends a bounds change per step: saved once it rests
                this.save = Some(cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(Duration::from_millis(400)).await;
                    let _ = cx.update(|window, _| save_place(window));
                }));
            }));
        }
        WindowRoot { label, content, save: None, maximized: window.is_maximized(), _subs: subs }
    }
}

fn released(label: &'static str, generation: u64, cx: &mut App) {
    let mine = info(|m| {
        if m.get(label).is_some_and(|i| i.generation == generation) {
            m.remove(label);
            true
        } else {
            false
        }
    });
    if mine {
        HANDLES.with(|h| h.borrow_mut().remove(label));
        uiwin::destroyed(core::app(), label);
    }
    let _ = cx;
}

impl Render for WindowRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = theme::colors(window, cx);
        let _ = self.label;
        div()
            .id("window-root")
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .font_family(fonts::TEXT)
            .text_size(c.font_size)
            .line_height(c.line_height)
            .text_color(c.fg)
            .bg(c.bg)
            .child(self.content.clone())
    }
}

#[cfg(windows)]
mod native {
    use gpui_kit::Window;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DestroyWindow, GWL_STYLE, GetClientRect, GetWindowLongPtrW, GetWindowPlacement,
        GetWindowRect, IsIconic, IsZoomed, NCCALCSIZE_PARAMS, SM_CXFRAME, SM_CXPADDEDBORDER, SW_HIDE, SW_RESTORE, SW_SHOW,
        SWP_NOSIZE, SetWindowPlacement, ShowWindow, WINDOW_EX_STYLE, WINDOWPLACEMENT, WINDOWPOS, WM_NCCALCSIZE, WM_WINDOWPOSCHANGING,
        WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
    };
    use windows::core::w;

    pub fn hwnd(window: &Window) -> Option<isize> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        }
    }

    pub fn show(window: &Window) {
        if let Some(h) = hwnd(window) {
            let h = HWND(h as *mut _);
            unsafe {
                let cmd = if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW };
                let _ = ShowWindow(h, cmd);
            }
        }
    }

    pub fn hide(window: &Window) {
        if let Some(h) = hwnd(window) {
            unsafe {
                let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
            }
        }
    }

    fn win11() -> bool {
        static B: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *B.get_or_init(|| tetherly_core::compat::os_version().2 >= 22000)
    }

    /// tao's top frame on windows 11: round(dpi / 96) px, so the border dwm draws there does not
    /// cover the bar's top rows (tao calculate_insets_for_dpi)
    fn top_inset(dpi: u32) -> i32 {
        if win11() { (dpi as f32 / 96.).round() as i32 } else { 0 }
    }

    const SUBCLASS_ID: usize = 0x7465_7468;

    thread_local! {
        /// windows opened full screen: GPUI's windowed rect for them has no top frame yet
        static GROW: std::cell::RefCell<std::collections::HashSet<isize>> = Default::default();
    }

    fn framed(h: HWND) -> bool {
        unsafe { GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_THICKFRAME.0 != 0 }
    }

    unsafe extern "system" fn frame_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg == WM_WINDOWPOSCHANGING && lp.0 != 0 && framed(h) {
            // leaving the full screen it opened in: the windowed rect gains the top frame
            unsafe {
                let pos = &mut *(lp.0 as *mut WINDOWPOS);
                if pos.flags.0 & SWP_NOSIZE.0 == 0 && GROW.with(|g| g.borrow_mut().remove(&(h.0 as isize))) {
                    let inset = top_inset(GetDpiForWindow(h));
                    pos.y -= inset;
                    pos.cy += inset;
                }
            }
        }
        let r = unsafe { DefSubclassProc(h, msg, wp, lp) };
        if msg == WM_NCCALCSIZE && lp.0 != 0 {
            unsafe {
                // full screen drops the frame styles; maximized already keeps the frame
                if framed(h) && !IsZoomed(h).as_bool() {
                    let rect = if wp.0 == 0 { &mut *(lp.0 as *mut RECT) } else { &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0] };
                    rect.top += top_inset(GetDpiForWindow(h));
                }
            }
        }
        r
    }

    /// Gives a new (hidden) window tao's frame and grows its normal rect upward by the same amount,
    /// so the client area keeps the place and size it was opened with.
    pub fn tao_frame(h: isize) {
        let h = HWND(h as *mut _);
        unsafe {
            let inset = top_inset(GetDpiForWindow(h));
            if inset == 0 || !SetWindowSubclass(h, Some(frame_proc), SUBCLASS_ID, 0).as_bool() {
                return;
            }
            if !framed(h) {
                // opened full screen: the frame comes when it leaves full screen
                GROW.with(|g| g.borrow_mut().insert(h.0 as isize));
                return;
            }
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(h, &mut wp).is_ok() {
                wp.rcNormalPosition.top -= inset;
                // still hidden: the placement must not show it
                wp.showCmd = SW_HIDE.0 as u32;
                let _ = SetWindowPlacement(h, &wp);
            }
        }
    }

    /// Moves a new (hidden) window's outer top-left to where Windows would open a window created
    /// with CW_USEDEFAULT, as tao does for a window with no position. Windows keeps the cascade, so
    /// a throwaway window asks for the next spot.
    pub fn os_default_place(h: isize) {
        let h = HWND(h as *mut _);
        unsafe {
            let Ok(probe) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                None,
                None,
                None,
                None,
            ) else {
                return;
            };
            let mut at = RECT::default();
            let got = GetWindowRect(probe, &mut at).is_ok();
            let _ = DestroyWindow(probe);
            if !got {
                return;
            }
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(h, &mut wp).is_ok() {
                let r = &mut wp.rcNormalPosition;
                let (w, ht) = (r.right - r.left, r.bottom - r.top);
                *r = RECT { left: at.left, top: at.top, right: at.left + w, bottom: at.top + ht };
                wp.showCmd = SW_HIDE.0 as u32;
                let _ = SetWindowPlacement(h, &wp);
            }
        }
    }

    /// Logical offset from tao's outer position to the client origin, at the dpi of the monitor
    /// under that position.
    pub fn outer_to_client(x: f64, y: f64) -> (f64, f64) {
        unsafe {
            let mon = MonitorFromPoint(POINT { x: x as i32, y: y as i32 }, MONITOR_DEFAULTTONEAREST);
            let (mut dx, mut dy) = (0u32, 0u32);
            let dpi = if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 { dx } else { GetDpiForSystem() };
            let s = dpi as f64 / 96.;
            let frame = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            (frame as f64 / s, top_inset(dpi) as f64 / s)
        }
    }

    /// The window's outer position and inner size in logical pixels, as tao reports them.
    pub fn outer_and_inner(h: isize) -> Option<(f64, f64, f64, f64)> {
        let h = HWND(h as *mut _);
        unsafe {
            let s = GetDpiForWindow(h) as f64 / 96.;
            let mut wr = RECT::default();
            let mut cr = RECT::default();
            GetWindowRect(h, &mut wr).ok()?;
            GetClientRect(h, &mut cr).ok()?;
            Some((wr.left as f64 / s, wr.top as f64 / s, (cr.right - cr.left) as f64 / s, (cr.bottom - cr.top) as f64 / s))
        }
    }
}

#[cfg(not(windows))]
mod native {
    use gpui_kit::Window;
    pub fn hwnd(_: &Window) -> Option<isize> {
        None
    }
    pub fn tao_frame(_: isize) {}
    pub fn os_default_place(_: isize) {}
    pub fn outer_to_client(_: f64, _: f64) -> (f64, f64) {
        (0., 0.)
    }
    pub fn outer_and_inner(_: isize) -> Option<(f64, f64, f64, f64)> {
        None
    }
    pub fn show(_: &Window) {}
    pub fn hide(_: &Window) {}
}
