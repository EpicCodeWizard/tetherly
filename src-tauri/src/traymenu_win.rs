//! The tray icon's right-click menu: Windows' own popup menu in the system's look (light or dark,
//! rounded, its own hover), with one change: Close is red. Windows menus have no per-item color,
//! and any item Windows asks the app to draw (owner-drawn, or an HBMMENU_CALLBACK image) turns
//! the whole menu into the old flat style. So each item stays a normal themed item with no text,
//! and its label is a ready-made 32-bit image of the text in the system menu font, in the menu's
//! own text color (red for Close), which themed menus show like any item icon.

use std::sync::OnceLock;
use windows::core::{w, PCSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DeleteDC, DeleteObject, DrawTextW, GetTextExtentPoint32W,
    SelectObject, SetBkColor, SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HBITMAP, HFONT,
};
use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, InsertMenuItemW, PostMessageW, RegisterClassW,
    SetForegroundWindow, TrackPopupMenuEx, MENUITEMINFOW, MIIM_BITMAP, MIIM_ID, NONCLIENTMETRICSW,
    SPI_GETNONCLIENTMETRICS, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_NULL,
    WNDCLASSW, WS_POPUP,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Open,
    Close,
}

const ID_OPEN: u32 = 1;
const ID_CLOSE: u32 = 2;

/// Shows the menu at screen point (x, y) in physical pixels and waits for the choice. Must run
/// on a thread with a message loop (the main thread).
pub fn show(x: i32, y: i32, open: &str, close: &str) -> Option<Pick> {
    let owner = owner()?;
    let dark = system_dark();
    unsafe {
        let dpi = GetDpiForWindow(owner).max(96);
        let font = menu_font(dpi)?;
        let fg = if dark { 0x00FF_FFFF } else { 0x0000_0000 };
        // the system's own critical red, lighter on dark menus
        let red = if dark { 0x0061_69FF } else { 0x0015_00C4 };
        // one width for both, so the labels line up; the indent and the space after it are a
        // plain menu's own (its check column, and room before its edge)
        let (lead, trail) = (28 * dpi as i32 / 96, 24 * dpi as i32 / 96);
        let width = [open, close].iter().map(|t| text_width(t, font)).max().unwrap_or(0) + lead + trail;
        let pics = [label_bitmap(open, fg, font, width, lead), label_bitmap(close, red, font, width, lead)];
        let _ = DeleteObject(font.into());
        let menu = CreatePopupMenu().ok()?;
        for (pos, (id, pic)) in [ID_OPEN, ID_CLOSE].into_iter().zip(pics).enumerate() {
            let mi = MENUITEMINFOW {
                cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_BITMAP,
                wID: id,
                hbmpItem: pic.unwrap_or_default(),
                ..Default::default()
            };
            let _ = InsertMenuItemW(menu, pos as u32, true, &mi);
        }
        // a tray menu must own the foreground, or it never closes on a click elsewhere
        let _ = SetForegroundWindow(owner);
        let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_RIGHTALIGN | TPM_BOTTOMALIGN).0, x, y, owner, None);
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        for p in pics.into_iter().flatten() {
            let _ = DeleteObject(p.into());
        }
        match cmd.0 as u32 {
            ID_OPEN => Some(Pick::Open),
            ID_CLOSE => Some(Pick::Close),
            _ => None,
        }
    }
}

/// `text` as a premultiplied 32-bit image in `color` (0x00BBGGRR): drawn white on black, its
/// gray levels become the alpha, so the edges blend into the menu like system text.
fn text_width(text: &str, font: HFONT) -> i32 {
    unsafe {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, font.into());
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide, &mut sz);
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        sz.cx
    }
}

unsafe fn label_bitmap(text: &str, color: u32, font: HFONT, w: i32, lead: i32) -> Option<HBITMAP> {
    unsafe {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let dc = CreateCompatibleDC(None);
        let old_font = SelectObject(dc, font.into());
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide, &mut sz);
        let h = sz.cy.max(1);
        let bi = BITMAPINFO {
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
        let bmp = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let old_bmp = SelectObject(dc, bmp.into());
        SetBkColor(dc, COLORREF(0));
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        let mut r = RECT { left: lead, top: 0, right: w, bottom: h };
        let mut s = wide.clone();
        windows::Win32::Graphics::Gdi::SetBkMode(dc, windows::Win32::Graphics::Gdi::OPAQUE);
        DrawTextW(dc, &mut s, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
        let (cr, cg, cb) = (color & 0xFF, (color >> 8) & 0xFF, (color >> 16) & 0xFF);
        for p in px.iter_mut() {
            // coverage: the brightest channel of the white-on-black text
            let c = ((*p >> 16) & 0xFF).max((*p >> 8) & 0xFF).max(*p & 0xFF);
            // a little gamma, so the strokes are as light as the system's own menu text
            let a = ((c as f32 / 255.0).powf(1.35) * 255.0).round() as u32;
            *p = (a << 24) | ((cr * a / 255) << 16) | ((cg * a / 255) << 8) | (cb * a / 255);
        }
        SelectObject(dc, old_bmp);
        SelectObject(dc, old_font);
        let _ = DeleteDC(dc);
        Some(bmp)
    }
}

/// The hidden window that owns the menu. Created once.
fn owner() -> Option<HWND> {
    static OWNER: OnceLock<isize> = OnceLock::new();
    let h = *OWNER.get_or_init(|| unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("TetherlyTrayMenu");
        let wc = WNDCLASSW { lpfnWndProc: Some(proc_), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst.into()), None);
        match hwnd {
            Ok(h) => {
                allow_dark(h);
                h.0 as isize
            }
            Err(_) => 0,
        }
    });
    // light or dark as Windows is now (the setting can change while Tetherly runs)
    menu_mode(system_dark());
    (h != 0).then_some(HWND(h as *mut _))
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, msg, wp, lp) }
}

/// Popup menus in Windows' light or dark look, as Explorer's own: through uxtheme's unnamed
/// exports SetPreferredAppMode (ForceDark or ForceLight; AllowDark alone left them light) and
/// FlushMenuThemes. Without them, menus stay light.
fn menu_mode(dark: bool) {
    unsafe {
        let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        if let Some(f) = GetProcAddress(ux, PCSTR(135 as *const u8)) {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set(if dark { 2 } else { 3 });
        }
        if let Some(f) = GetProcAddress(ux, PCSTR(136 as *const u8)) {
            let flush: extern "system" fn() = std::mem::transmute(f);
            flush();
        }
    }
}

fn allow_dark(h: HWND) {
    unsafe {
        let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        if let Some(f) = GetProcAddress(ux, PCSTR(133 as *const u8)) {
            let allow: extern "system" fn(HWND, i32) -> i32 = std::mem::transmute(f);
            allow(h, 1);
        }
    }
}

/// Whether apps use the dark theme (Settings > Personalization > Colors).
fn system_dark() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut v: u32 = 1;
    let mut n = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut n),
        )
    };
    r.is_ok() && v == 0
}

/// The system menu font at `dpi`, smoothed in gray (the image's alpha comes from it).
fn menu_font(dpi: u32) -> Option<HFONT> {
    unsafe {
        let mut m = NONCLIENTMETRICSW { cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS.0, m.cbSize, Some(&mut m as *mut _ as *mut _), 0, dpi).ok()?;
        m.lfMenuFont.lfQuality = ANTIALIASED_QUALITY;
        Some(CreateFontIndirectW(&m.lfMenuFont))
    }
}
