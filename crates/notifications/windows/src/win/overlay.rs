//! Our own notification popup (`presenter = "overlay"`): layered, topmost,
//! non-activating cards with no slide-in, where toasts spend 100 to 300 ms
//! sliding in. One thread owns every card window; callers use [`OverlayHandle`].

use image::RgbaImage;
use std::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickAction {
    /// The negative action (Clear), as the toast body does.
    Negative,
    Dismiss,
}

/// The silent toast copy, removed when the user closes the card.
#[derive(Clone, Debug)]
pub struct HistoryRef {
    pub tag: String,
    pub group: String,
    pub aumid: String,
}

#[derive(Clone, Debug)]
pub struct Card {
    pub uid: u32,
    pub app: String,
    pub title: String,
    pub subtitle: String,
    pub message: String,
    pub icon: Option<String>,
    pub click: ClickAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayEvent {
    Clicked { uid: u32, action: ClickAction },
    Dismissed { uid: u32 },
    TimedOut { uid: u32 },
}

#[derive(Clone, Copy, Debug)]
pub struct OverlayConfig {
    pub timeout_ms: u32,
    /// Cards ignore the mouse and only time out.
    pub click_through: bool,
    pub max_visible: usize,
}

enum Msg {
    Show(Card),
    Icon(u32, Option<String>),
    History(u32, HistoryRef),
    Remove(u32),
}

/// `state` is the SHQueryUserNotificationState value.
pub fn blocked_by_state(state: i32, over_fullscreen: bool) -> bool {
    match state {
        // QUNS_NOT_PRESENT (locked, screen saver)
        1 => true,
        // QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, QUNS_PRESENTATION_MODE, QUNS_APP
        2 | 3 | 4 | 7 => !over_fullscreen,
        _ => false,
    }
}

/// Physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub width: i32,
    pub pad: i32,
    pub icon: i32,
    pub icon_gap: i32,
    pub app_line: i32,
    pub title_line: i32,
    pub body_line: i32,
    pub max_body_lines: i32,
    pub radius: f32,
    pub margin: i32,
    pub gap: i32,
    pub app_px: i32,
    pub title_px: i32,
    pub body_px: i32,
}

impl Metrics {
    pub fn for_scale(s: f32) -> Self {
        let px = |v: f32| (v * s).round() as i32;
        Metrics {
            width: px(364.0),
            pad: px(16.0),
            icon: px(40.0),
            icon_gap: px(12.0),
            app_line: px(18.0),
            title_line: px(21.0),
            body_line: px(20.0),
            max_body_lines: 4,
            radius: 8.0 * s,
            margin: px(12.0),
            gap: px(8.0),
            app_px: px(12.0),
            title_px: px(14.0),
            body_px: px(14.0),
        }
    }

    pub fn text_x(&self) -> i32 {
        self.pad + self.icon + self.icon_gap
    }

    pub fn text_w(&self) -> i32 {
        (self.width - self.text_x() - self.pad).max(1)
    }

    pub fn height(&self, has_subtitle: bool, body_h: i32) -> i32 {
        let body = body_h.clamp(0, self.body_line * self.max_body_lines);
        let text =
            self.app_line + self.title_line + if has_subtitle { self.title_line } else { 0 } + body;
        (text.max(self.icon) + 2 * self.pad).max(1)
    }
}

/// Heights oldest first; stacked up from the bottom-right of `work` (l, t, r, b).
pub fn stack_positions(
    work: (i32, i32, i32, i32),
    width: i32,
    heights: &[i32],
    m: &Metrics,
) -> Vec<(i32, i32)> {
    let x = work.2 - m.margin - width;
    let mut bottom = work.3 - m.margin;
    let mut out = vec![(0, 0); heights.len()];
    for (i, h) in heights.iter().enumerate().rev() {
        let y = bottom - h;
        out[i] = (x, y);
        bottom = y - m.gap;
    }
    out
}

fn coverage(x: u32, y: u32, w: u32, h: u32, r: f32, inset: f32) -> f32 {
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let (l, t, rr, b) = (inset, inset, w as f32 - inset, h as f32 - inset);
    let r = (r - inset).max(0.0);
    if px < l || py < t || px > rr || py > b {
        return 0.0;
    }
    let cx = if px < l + r {
        l + r - px
    } else if px > rr - r {
        px - (rr - r)
    } else {
        0.0
    };
    let cy = if py < t + r {
        t + r - py
    } else if py > b - r {
        py - (b - r)
    } else {
        0.0
    };
    if cx == 0.0 || cy == 0.0 {
        // straight edge: feather the outermost half pixel
        let d = (px - l).min(rr - px).min(py - t).min(b - py);
        return (d + 0.5).clamp(0.0, 1.0);
    }
    (r + 0.5 - (cx * cx + cy * cy).sqrt()).clamp(0.0, 1.0)
}

/// Opaque 0x00RRGGBB in, premultiplied BGRA with rounded corners and border out.
pub fn finish_pixels(bits: &mut [u32], w: u32, h: u32, radius: f32, border: u32) {
    let (br, bg, bb) = ((border >> 16) & 0xFF, (border >> 8) & 0xFF, border & 0xFF);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            let outer = coverage(x, y, w, h, radius, 0.0);
            if outer <= 0.0 {
                bits[i] = 0;
                continue;
            }
            let inner = coverage(x, y, w, h, radius, 1.0);
            let ring = (outer - inner).max(0.0);
            let p = bits[i];
            let mix = |c: u32, bc: u32| -> u32 {
                ((c as f32 * inner + bc as f32 * ring).round() as u32).min(255)
            };
            let r = mix((p >> 16) & 0xFF, br);
            let g = mix((p >> 8) & 0xFF, bg);
            let b = mix(p & 0xFF, bb);
            let a = (outer * 255.0).round() as u32;
            bits[i] = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }
}

/// `icon` is straight (not premultiplied) RGBA.
pub fn blend_icon(bits: &mut [u32], w: u32, h: u32, x: i32, y: i32, icon: &RgbaImage) {
    for (ix, iy, px) in icon.enumerate_pixels() {
        let (dx, dy) = (x + ix as i32, y + iy as i32);
        if dx < 0 || dy < 0 || dx as u32 >= w || dy as u32 >= h {
            continue;
        }
        let a = px[3] as u32;
        if a == 0 {
            continue;
        }
        let i = (dy as u32 * w + dx as u32) as usize;
        let d = bits[i];
        let ch = |s: u8, d: u32| (s as u32 * a + d * (255 - a) + 127) / 255;
        let r = ch(px[0], (d >> 16) & 0xFF);
        let g = ch(px[1], (d >> 8) & 0xFF);
        let b = ch(px[2], d & 0xFF);
        bits[i] = (r << 16) | (g << 8) | b;
    }
}

/// Open cards, oldest first.
#[derive(Debug, Default)]
pub struct Stack {
    order: Vec<u32>,
}

impl Stack {
    /// An open `uid` keeps its place. Returns the cards to close to stay within `max`.
    pub fn push(&mut self, uid: u32, max: usize) -> Vec<u32> {
        if self.order.contains(&uid) {
            return Vec::new();
        }
        self.order.push(uid);
        let max = max.max(1);
        let over = self.order.len().saturating_sub(max);
        self.order.drain(..over).collect()
    }

    pub fn remove(&mut self, uid: u32) -> bool {
        let before = self.order.len();
        self.order.retain(|u| *u != uid);
        self.order.len() != before
    }

    pub fn order(&self) -> &[u32] {
        &self.order
    }
}

#[derive(Clone)]
pub struct OverlayHandle {
    tx: mpsc::Sender<Msg>,
    thread_id: u32,
}

impl OverlayHandle {
    fn send(&self, m: Msg) -> bool {
        if self.tx.send(m).is_err() {
            return false;
        }
        imp::wake(self.thread_id)
    }

    pub fn show(&self, card: Card) -> bool {
        self.send(Msg::Show(card))
    }

    pub fn set_icon(&self, uid: u32, icon: Option<String>) {
        self.send(Msg::Icon(uid, icon));
    }

    pub fn set_history(&self, uid: u32, h: HistoryRef) {
        self.send(Msg::History(uid, h));
    }

    pub fn remove(&self, uid: u32) {
        self.send(Msg::Remove(uid));
    }
}

/// Dropping it closes every card and joins the thread.
pub struct Overlay {
    handle: OverlayHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Overlay {
    pub fn start(
        cfg: OverlayConfig,
        on_event: Box<dyn Fn(OverlayEvent) + Send>,
    ) -> Result<Overlay, String> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("ancs-overlay".into())
            .spawn(move || imp::run(cfg, rx, on_event, ready_tx))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Overlay {
                handle: OverlayHandle { tx, thread_id },
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err("overlay thread ended during start".into())
            }
        }
    }

    pub fn handle(&self) -> OverlayHandle {
        self.handle.clone()
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        imp::quit(self.handle.thread_id);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn blocked_now(over_fullscreen: bool) -> bool {
    // SAFETY: plain query.
    match unsafe { windows::Win32::UI::Shell::SHQueryUserNotificationState() } {
        Ok(s) => blocked_by_state(s.0, over_fullscreen),
        Err(_) => false,
    }
}

mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED};
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC, SND_NODEFAULT};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::HiDpi::{
        GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        MDT_EFFECTIVE_DPI,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    const CLASS: PCWSTR = w!("AncsBridgeOverlayCard");
    const WM_APP_WAKE: u32 = WM_APP + 0x40;
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const TIMER_ID: usize = 1;

    pub fn wake(thread_id: u32) -> bool {
        // SAFETY: posting to a thread that has a message queue.
        unsafe { PostThreadMessageW(thread_id, WM_APP_WAKE, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    pub fn quit(thread_id: u32) {
        // SAFETY: as above; WM_QUIT ends the loop.
        let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }

    #[derive(Clone, Copy)]
    enum Pending {
        Click(isize),
        RightClick(isize),
        Timer(isize),
        Hover(isize),
        Leave(isize),
    }

    // the wndproc only records; the loop acts afterwards, so no state is borrowed re-entrantly
    thread_local! {
        static PENDING: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
    }

    fn record(p: Pending) {
        let _ = PENDING.try_with(|v| v.borrow_mut().push(p));
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let h = hwnd.0 as isize;
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_LBUTTONUP => {
                record(Pending::Click(h));
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                record(Pending::RightClick(h));
                LRESULT(0)
            }
            WM_TIMER => {
                record(Pending::Timer(h));
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                record(Pending::Hover(h));
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                record(Pending::Leave(h));
                LRESULT(0)
            }
            // SAFETY: default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    struct Theme {
        bg: u32,
        title: u32,
        body: u32,
        app: u32,
        border: u32,
        placeholder: u32,
    }

    fn theme() -> Theme {
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let mut v: u32 = 0;
        let mut n = 4u32;
        // SAFETY: reads one DWORD into a local.
        let ok = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                w!("SystemUsesLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some(&mut v as *mut u32 as *mut _),
                Some(&mut n),
            )
        }
        .is_ok();
        if ok && v != 0 {
            Theme {
                bg: 0xF9F9F9,
                title: 0x1A1A1A,
                body: 0x404040,
                app: 0x6B6B6B,
                border: 0xDCDCDC,
                placeholder: 0xD6D6D6,
            }
        } else {
            Theme {
                bg: 0x2B2B2B,
                title: 0xFFFFFF,
                body: 0xD0D0D0,
                app: 0xA0A0A0,
                border: 0x3F3F3F,
                placeholder: 0x4A4A4A,
            }
        }
    }

    /// 0x00RRGGBB to COLORREF (0x00BBGGRR).
    fn cref(c: u32) -> COLORREF {
        COLORREF(((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF))
    }

    struct Fonts {
        scale: f32,
        app: HFONT,
        title: HFONT,
        body: HFONT,
        letter: HFONT,
    }

    impl Fonts {
        fn new(scale: f32, m: &Metrics) -> Self {
            let mk = |px: i32, weight: i32| {
                // SAFETY: plain font creation; deleted in Drop.
                unsafe {
                    CreateFontW(
                        -px,
                        0,
                        0,
                        0,
                        weight,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET,
                        OUT_DEFAULT_PRECIS,
                        CLIP_DEFAULT_PRECIS,
                        CLEARTYPE_QUALITY,
                        0,
                        w!("Segoe UI"),
                    )
                }
            };
            Fonts {
                scale,
                app: mk(m.app_px, 400),
                title: mk(m.title_px, 600),
                body: mk(m.body_px, 400),
                letter: mk(m.icon / 2, 600),
            }
        }
    }

    impl Drop for Fonts {
        fn drop(&mut self) {
            for f in [self.app, self.title, self.body, self.letter] {
                // SAFETY: fonts we created and no DC still selects.
                let _ = unsafe { DeleteObject(f.into()) };
            }
        }
    }

    struct Bitmap {
        dc: HDC,
        bmp: HBITMAP,
        old: HGDIOBJ,
        w: i32,
        h: i32,
    }

    impl Drop for Bitmap {
        fn drop(&mut self) {
            // SAFETY: our own DC and bitmap.
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bmp.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// Returns the height DT_CALCRECT gives when `fmt` contains it.
    unsafe fn text(
        dc: HDC,
        font: HFONT,
        color: u32,
        s: &str,
        rc: &mut RECT,
        fmt: DRAW_TEXT_FORMAT,
    ) -> i32 {
        if s.is_empty() {
            return 0;
        }
        let mut buf = wide(s);
        unsafe {
            SelectObject(dc, font.into());
            SetTextColor(dc, cref(color));
            DrawTextW(dc, &mut buf, rc, fmt | DT_NOPREFIX)
        }
    }

    fn render(
        card: &Card,
        icon: Option<&RgbaImage>,
        m: &Metrics,
        fonts: &Fonts,
        th: &Theme,
    ) -> Option<Bitmap> {
        // SAFETY: memory DC and DIB section we own; `bits` holds w*h u32, flushed before direct access.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let tx = m.text_x();
            let tw = m.text_w();
            let mut calc = RECT {
                left: 0,
                top: 0,
                right: tw,
                bottom: 0,
            };
            let body_h = text(
                dc,
                fonts.body,
                th.body,
                &card.message,
                &mut calc,
                DT_CALCRECT | DT_WORDBREAK | DT_EDITCONTROL,
            );
            let has_sub = !card.subtitle.is_empty();
            let (w, h) = (m.width, m.height(has_sub, body_h));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) if !bits.is_null() => b,
                _ => {
                    let _ = DeleteDC(dc);
                    return None;
                }
            };
            let old = SelectObject(dc, bmp.into());
            let bm = Bitmap { dc, bmp, old, w, h };
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
            px.fill(th.bg);

            // placeholder until the real icon lands, so the layout never moves
            let (ix, iy) = (m.pad, m.pad);
            if icon.is_none() {
                for y in iy..(iy + m.icon).min(h) {
                    for x in ix..(ix + m.icon).min(w) {
                        px[(y * w + x) as usize] = th.placeholder;
                    }
                }
            }

            SetBkMode(dc, TRANSPARENT);
            if icon.is_none() {
                let c = crate::win::toast_identity::placeholder_letter(&card.app);
                let mut rc = RECT {
                    left: ix,
                    top: iy,
                    right: ix + m.icon,
                    bottom: iy + m.icon,
                };
                text(
                    dc,
                    fonts.letter,
                    th.title,
                    &c.to_string(),
                    &mut rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
            let line = DT_SINGLELINE | DT_END_ELLIPSIS | DT_VCENTER;
            let mut y = m.pad;
            let mut rc = RECT {
                left: tx,
                top: y,
                right: tx + tw,
                bottom: y + m.app_line,
            };
            text(dc, fonts.app, th.app, &card.app, &mut rc, line);
            y += m.app_line;
            let mut rc = RECT {
                left: tx,
                top: y,
                right: tx + tw,
                bottom: y + m.title_line,
            };
            text(dc, fonts.title, th.title, &card.title, &mut rc, line);
            y += m.title_line;
            if has_sub {
                let mut rc = RECT {
                    left: tx,
                    top: y,
                    right: tx + tw,
                    bottom: y + m.title_line,
                };
                text(dc, fonts.title, th.body, &card.subtitle, &mut rc, line);
                y += m.title_line;
            }
            let body_max = m.body_line * m.max_body_lines;
            let mut rc = RECT {
                left: tx,
                top: y,
                right: tx + tw,
                bottom: y + body_h.min(body_max),
            };
            text(
                dc,
                fonts.body,
                th.body,
                &card.message,
                &mut rc,
                DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
            );
            let _ = GdiFlush();

            if let Some(icon) = icon {
                blend_icon(px, w as u32, h as u32, ix, iy, icon);
            }
            finish_pixels(px, w as u32, h as u32, m.radius, th.border);
            Some(bm)
        }
    }

    struct Open {
        uid: u32,
        hwnd: HWND,
        card: Card,
        bitmap: Option<Bitmap>,
        hovered: bool,
        history: Option<HistoryRef>,
    }

    struct State {
        cfg: OverlayConfig,
        stack: Stack,
        open: HashMap<u32, Open>,
        icons: HashMap<String, Option<RgbaImage>>,
        fonts: Option<Fonts>,
        theme: Theme,
        on_event: Box<dyn Fn(OverlayEvent) + Send>,
    }

    fn primary() -> ((i32, i32, i32, i32), f32) {
        // SAFETY: plain queries into locals.
        unsafe {
            let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let work = if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let r = mi.rcWork;
                (r.left, r.top, r.right, r.bottom)
            } else {
                (0, 0, 1920, 1040)
            };
            let (mut dx, mut dy) = (96u32, 96u32);
            let scale = if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() {
                dx as f32 / 96.0
            } else {
                1.0
            };
            (work, scale)
        }
    }

    impl State {
        fn icon_image(&mut self, path: &str, size: i32) -> Option<&RgbaImage> {
            let key = format!("{path}|{size}");
            if !self.icons.contains_key(&key) {
                let img = image::ImageReader::open(path)
                    .ok()
                    .and_then(|r| r.with_guessed_format().ok())
                    .and_then(|r| r.decode().ok())
                    .map(|i| {
                        image::imageops::resize(
                            &i.to_rgba8(),
                            size as u32,
                            size as u32,
                            image::imageops::FilterType::Triangle,
                        )
                    });
                if self.icons.len() > 64 {
                    self.icons.clear();
                }
                self.icons.insert(key.clone(), img);
            }
            self.icons.get(&key).and_then(|o| o.as_ref())
        }

        fn metrics(&mut self) -> ((i32, i32, i32, i32), Metrics) {
            let (work, scale) = primary();
            let m = Metrics::for_scale(scale);
            if self.fonts.as_ref().map(|f| f.scale) != Some(scale) {
                self.fonts = Some(Fonts::new(scale, &m));
            }
            (work, m)
        }

        fn draw(&mut self, uid: u32, m: &Metrics) {
            let Some(card) = self.open.get(&uid).map(|o| o.card.clone()) else {
                return;
            };
            let icon = card
                .icon
                .as_deref()
                .and_then(|p| self.icon_image(p, m.icon).cloned());
            let fonts = self.fonts.as_ref().expect("fonts made in metrics()");
            let bm = render(&card, icon.as_ref(), m, fonts, &self.theme);
            if let Some(o) = self.open.get_mut(&uid) {
                o.bitmap = bm;
            }
        }

        fn place(&mut self, work: (i32, i32, i32, i32), m: &Metrics, fresh: Option<u32>) {
            let order: Vec<u32> = self.stack.order().to_vec();
            let heights: Vec<i32> = order
                .iter()
                .map(|u| {
                    self.open
                        .get(u)
                        .and_then(|o| o.bitmap.as_ref())
                        .map_or(1, |b| b.h)
                })
                .collect();
            let pos = stack_positions(work, m.width, &heights, m);
            // older cards first, so the new one never overlaps one not yet moved
            for (uid, (x, y)) in order.iter().zip(pos) {
                let Some(o) = self.open.get(uid) else {
                    continue;
                };
                let Some(b) = o.bitmap.as_ref() else { continue };
                if Some(*uid) == fresh {
                    continue;
                }
                update_layered(o.hwnd, b, Some((x, y)));
            }
            if let Some(uid) = fresh {
                if let Some(i) = order.iter().position(|u| *u == uid) {
                    let (x, y) = stack_positions(work, m.width, &heights, m)[i];
                    if let Some(o) = self.open.get(&uid) {
                        if let Some(b) = o.bitmap.as_ref() {
                            update_layered(o.hwnd, b, Some((x, y)));
                            // SAFETY: our own window; shown without activation.
                            unsafe {
                                let _ = ShowWindow(o.hwnd, SW_SHOWNOACTIVATE);
                                let _ = SetWindowPos(
                                    o.hwnd,
                                    Some(HWND_TOPMOST),
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                            }
                        }
                    }
                }
            }
        }

        fn show(&mut self, card: Card) {
            let uid = card.uid;
            let (work, m) = self.metrics();
            if let Some(o) = self.open.get_mut(&uid) {
                o.card = card;
                restart_timer(o.hwnd, self.cfg.timeout_ms);
                self.draw(uid, &m);
                self.place(work, &m, None);
                return;
            }
            for old in self.stack.push(uid, self.cfg.max_visible) {
                self.close(old, Some(OverlayEvent::TimedOut { uid: old }));
            }
            let Some(hwnd) = create_card(self.cfg.click_through) else {
                self.stack.remove(uid);
                return;
            };
            self.open.insert(
                uid,
                Open {
                    uid,
                    hwnd,
                    card,
                    bitmap: None,
                    hovered: false,
                    history: None,
                },
            );
            self.draw(uid, &m);
            self.place(work, &m, Some(uid));
            restart_timer(hwnd, self.cfg.timeout_ms);
            // SAFETY: async system sound; returns at once.
            unsafe {
                let _ = PlaySoundW(
                    w!("Notification.Default"),
                    None,
                    SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
                );
            }
        }

        fn close(&mut self, uid: u32, event: Option<OverlayEvent>) {
            self.stack.remove(uid);
            if let Some(o) = self.open.remove(&uid) {
                // SAFETY: our own window on this thread.
                unsafe {
                    let _ = KillTimer(Some(o.hwnd), TIMER_ID);
                    let _ = DestroyWindow(o.hwnd);
                }
                let user = matches!(
                    event,
                    Some(OverlayEvent::Clicked { .. } | OverlayEvent::Dismissed { .. })
                );
                if user {
                    if let Some(h) = &o.history {
                        remove_history(h);
                    }
                }
                let _ = o.uid;
            }
            if let Some(e) = event {
                (self.on_event)(e);
            }
            if !self.open.is_empty() {
                let (work, m) = self.metrics();
                self.place(work, &m, None);
            }
        }

        fn by_hwnd(&self, h: isize) -> Option<u32> {
            self.open
                .values()
                .find(|o| o.hwnd.0 as isize == h)
                .map(|o| o.uid)
        }

        fn handle(&mut self, p: Pending) {
            match p {
                Pending::Click(h) => {
                    if let Some(uid) = self.by_hwnd(h) {
                        let action = self.open[&uid].card.click;
                        self.close(uid, Some(OverlayEvent::Clicked { uid, action }));
                    }
                }
                Pending::RightClick(h) => {
                    if let Some(uid) = self.by_hwnd(h) {
                        self.close(uid, Some(OverlayEvent::Dismissed { uid }));
                    }
                }
                Pending::Timer(h) => {
                    if let Some(uid) = self.by_hwnd(h) {
                        if !self.open[&uid].hovered {
                            self.close(uid, Some(OverlayEvent::TimedOut { uid }));
                        }
                    }
                }
                Pending::Hover(h) => {
                    if let Some(uid) = self.by_hwnd(h) {
                        let o = self.open.get_mut(&uid).expect("found above");
                        if !o.hovered {
                            o.hovered = true;
                            let mut t = TRACKMOUSEEVENT {
                                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: o.hwnd,
                                dwHoverTime: 0,
                            };
                            // SAFETY: our own window.
                            unsafe {
                                let _ = KillTimer(Some(o.hwnd), TIMER_ID);
                                let _ = TrackMouseEvent(&mut t);
                            }
                        }
                    }
                }
                Pending::Leave(h) => {
                    if let Some(uid) = self.by_hwnd(h) {
                        let o = self.open.get_mut(&uid).expect("found above");
                        o.hovered = false;
                        restart_timer(o.hwnd, self.cfg.timeout_ms);
                    }
                }
            }
        }

        fn apply(&mut self, msg: Msg) {
            match msg {
                Msg::Show(c) => self.show(c),
                Msg::Icon(uid, icon) => {
                    if icon.is_none() {
                        return;
                    }
                    let (work, m) = self.metrics();
                    if let Some(o) = self.open.get_mut(&uid) {
                        o.card.icon = icon;
                    } else {
                        return;
                    }
                    self.draw(uid, &m);
                    self.place(work, &m, None);
                }
                Msg::History(uid, h) => {
                    if let Some(o) = self.open.get_mut(&uid) {
                        o.history = Some(h);
                    }
                }
                Msg::Remove(uid) => self.close(uid, None),
            }
        }
    }

    fn remove_history(h: &HistoryRef) {
        use crate::win::util::hs;
        if let Ok(history) = windows::UI::Notifications::ToastNotificationManager::History() {
            let _ = history.RemoveGroupedTagWithId(&hs(&h.tag), &hs(&h.group), &hs(&h.aumid));
        }
    }

    fn restart_timer(hwnd: HWND, ms: u32) {
        // SAFETY: timer on our own window.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_ID);
            SetTimer(Some(hwnd), TIMER_ID, ms, None);
        }
    }

    fn update_layered(hwnd: HWND, b: &Bitmap, pos: Option<(i32, i32)>) {
        let size = SIZE { cx: b.w, cy: b.h };
        let src = POINT { x: 0, y: 0 };
        let dst = pos.map(|(x, y)| POINT { x, y });
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: our window and bitmap DC; pointers to locals.
        unsafe {
            let screen = GetDC(None);
            let _ = UpdateLayeredWindow(
                hwnd,
                Some(screen),
                dst.as_ref().map(|p| p as *const POINT),
                Some(&size),
                Some(b.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            ReleaseDC(None, screen);
        }
    }

    fn register_class() {
        // SAFETY: class registration; fails harmlessly once it exists.
        unsafe {
            let Ok(hinstance) = GetModuleHandleW(None) else {
                return;
            };
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance.into(),
                hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassExW(&class);
        }
    }

    fn create_card(click_through: bool) -> Option<HWND> {
        let mut ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        if click_through {
            ex |= WS_EX_TRANSPARENT;
        }
        // SAFETY: window creation on this thread; destroyed in `close`.
        unsafe {
            let hinstance = GetModuleHandleW(None).ok()?;
            let hwnd = CreateWindowExW(
                ex,
                CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .ok()?;
            let off: i32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                &off as *const i32 as *const _,
                4,
            );
            Some(hwnd)
        }
    }

    pub fn run(
        cfg: OverlayConfig,
        rx: mpsc::Receiver<Msg>,
        on_event: Box<dyn Fn(OverlayEvent) + Send>,
        ready: mpsc::Sender<Result<u32, String>>,
    ) {
        // history removal is WinRT; the MTA is pinned, so CoUninitialize below balances
        let com = crate::win::util::init_mta().is_ok();
        let _hot = tetherly_windows::thread::hot(&tetherly_windows::thread::HotThread {
            mmcss: tetherly_windows::thread::Mmcss::None,
            critical: false,
            fallback_priority: Some(1),
            power_throttling_off: true,
            cpus: Vec::new(),
        });
        // SAFETY: thread-level DPI context for the windows made here only.
        let old_dpi =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        // SAFETY: forces this thread's message queue into existence.
        unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        }
        register_class();
        // SAFETY: plain call.
        let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

        let mut st = State {
            cfg,
            stack: Stack::default(),
            open: HashMap::new(),
            icons: HashMap::new(),
            fonts: None,
            theme: theme(),
            on_event,
        };
        // the first font, DPI and layout calls cost tens of ms; pay them now
        let (_, m) = st.metrics();
        if let Some(f) = st.fonts.as_ref() {
            let warm = Card {
                uid: 0,
                app: "a".into(),
                title: "Ag".into(),
                subtitle: "Ag".into(),
                message: "Ag Ag".into(),
                icon: None,
                click: ClickAction::Dismiss,
            };
            drop(render(&warm, None, &m, f, &st.theme));
        }
        // SAFETY: standard message loop on the thread that owns the windows.
        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.hwnd.is_invalid() && msg.message == WM_APP_WAKE {
                    while let Ok(m) = rx.try_recv() {
                        st.apply(m);
                    }
                } else {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let pending: Vec<Pending> = PENDING.with(|v| std::mem::take(&mut *v.borrow_mut()));
                for p in pending {
                    st.handle(p);
                }
            }
        }
        let uids: Vec<u32> = st.open.keys().copied().collect();
        for uid in uids {
            st.close(uid, None);
        }
        st.fonts = None;
        // SAFETY: restores what this thread had before.
        unsafe {
            SetThreadDpiAwarenessContext(old_dpi);
        }
        drop(_hot);
        if com {
            // SAFETY: balances init_mta above.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "shows a real popup for about a second; run manually"]
    fn overlay_live_smoke() {
        use std::time::{Duration, Instant};
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            FindWindowW, GetForegroundWindow, GetWindowLongPtrW, IsWindowVisible, GWL_EXSTYLE,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOPMOST,
        };
        // SAFETY: plain queries.
        let fg_before = unsafe { GetForegroundWindow() };
        let (tx, rx) = mpsc::channel();
        let o = Overlay::start(
            OverlayConfig {
                timeout_ms: 800,
                click_through: false,
                max_visible: 3,
            },
            Box::new(move |e| {
                let _ = tx.send(e);
            }),
        )
        .unwrap();
        let t0 = Instant::now();
        assert!(o.handle().show(Card {
            uid: 1,
            app: "ancs-bridge test".into(),
            title: "Overlay smoke test".into(),
            subtitle: String::new(),
            message: "This closes by itself in under a second.".into(),
            icon: None,
            click: ClickAction::Dismiss,
        }));
        let mut found = None;
        while t0.elapsed() < Duration::from_secs(2) {
            // SAFETY: plain queries.
            if let Ok(h) = unsafe { FindWindowW(w!("AncsBridgeOverlayCard"), None) } {
                if unsafe { IsWindowVisible(h) }.as_bool() {
                    found = Some(h);
                    break;
                }
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        let visible_after = t0.elapsed();
        let h = found.expect("card window visible");
        // SAFETY: plain queries.
        let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32;
        for f in [WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOPMOST] {
            assert!(ex & f.0 != 0, "ex style {ex:#x} lacks {:#x}", f.0);
        }
        assert_eq!(unsafe { GetForegroundWindow() }, fg_before, "took focus");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(OverlayEvent::TimedOut { uid: 1 })
        );
        let t1 = Instant::now();
        assert!(o.handle().show(Card {
            uid: 2,
            app: "ancs-bridge test".into(),
            title: "Second card".into(),
            subtitle: "Subtitle".into(),
            message: "Warm path.".into(),
            icon: None,
            click: ClickAction::Dismiss,
        }));
        let mut second = None;
        while t1.elapsed() < Duration::from_secs(2) {
            // SAFETY: plain queries.
            if let Ok(h) = unsafe { FindWindowW(w!("AncsBridgeOverlayCard"), None) } {
                if unsafe { IsWindowVisible(h) }.as_bool() {
                    second = Some(t1.elapsed());
                    break;
                }
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(second.is_some());
        drop(o);
        eprintln!("card visible {visible_after:?} after show(), warm {second:?}");
    }

    #[test]
    fn fullscreen_states_block_unless_allowed() {
        for s in [2, 3, 4, 7] {
            assert!(blocked_by_state(s, false));
            assert!(!blocked_by_state(s, true));
        }
        assert!(blocked_by_state(1, true), "never on the lock screen");
        assert!(!blocked_by_state(5, false));
        assert!(!blocked_by_state(6, false));
    }

    #[test]
    fn stack_grows_up_from_the_corner_newest_at_bottom() {
        let m = Metrics::for_scale(1.0);
        let work = (0, 0, 1920, 1040);
        let p = stack_positions(work, m.width, &[100, 80, 60], &m);
        let x = 1920 - 12 - 364;
        assert_eq!(p[2], (x, 1040 - 12 - 60));
        assert_eq!(p[1], (x, 1040 - 12 - 60 - 8 - 80));
        assert_eq!(p[0], (x, p[1].1 - 8 - 100));
    }

    #[test]
    fn stack_evicts_oldest_beyond_max() {
        let mut s = Stack::default();
        assert!(s.push(1, 3).is_empty());
        assert!(s.push(2, 3).is_empty());
        assert!(s.push(3, 3).is_empty());
        assert!(s.push(2, 3).is_empty(), "an update keeps its place");
        assert_eq!(s.push(4, 3), vec![1]);
        assert_eq!(s.order(), &[2, 3, 4]);
        assert!(s.remove(3));
        assert!(!s.remove(3));
        assert_eq!(s.order(), &[2, 4]);
    }

    #[test]
    fn height_reserves_icon_and_caps_body() {
        let m = Metrics::for_scale(1.0);
        let short = m.height(false, 0);
        assert_eq!(short, (m.app_line + m.title_line).max(m.icon) + 2 * m.pad);
        let capped = m.height(true, 10_000);
        assert_eq!(
            capped,
            m.app_line + 2 * m.title_line + 4 * m.body_line + 2 * m.pad
        );
        let m2 = Metrics::for_scale(2.0);
        assert_eq!(m2.width, 728);
    }

    #[test]
    fn pixels_get_rounded_corners_border_and_premultiplied_alpha() {
        let (w, h) = (40u32, 30u32);
        let mut px = vec![0x00_20_40_60u32; (w * h) as usize];
        finish_pixels(&mut px, w, h, 8.0, 0x00FF_FFFF);
        assert_eq!(px[0], 0);
        assert_eq!(px[(15 * w + 20) as usize], 0xFF_20_40_60);
        let edge = px[(15 * w) as usize];
        assert_eq!(edge >> 24, 0xFF);
        assert!(((edge >> 16) & 0xFF) > 0xF0);
        // premultiplied: no channel above alpha
        for p in px {
            let a = p >> 24;
            assert!(((p >> 16) & 0xFF) <= a && ((p >> 8) & 0xFF) <= a && (p & 0xFF) <= a);
        }
    }

    #[test]
    fn icon_blends_with_alpha_and_clips() {
        let (w, h) = (4u32, 4u32);
        let mut px = vec![0x00_00_00_00u32; 16];
        let mut icon = RgbaImage::new(3, 3);
        icon.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        icon.put_pixel(1, 0, image::Rgba([0, 0, 255, 128]));
        icon.put_pixel(2, 2, image::Rgba([0, 255, 0, 255]));
        blend_icon(&mut px, w, h, 2, 2, &icon);
        assert_eq!(px[(2 * w + 2) as usize], 0x00FF_0000);
        assert_eq!(px[(2 * w + 3) as usize], 0x0000_0080);
        // icon (2,2) lands at (4,4): clipped
        assert_eq!(px.iter().filter(|p| **p != 0).count(), 2);
    }
}
