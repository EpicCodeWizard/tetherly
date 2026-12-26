//! The notification-area icon. Closing the main window leaves Tetherly running here; a left click
//! (or Enter on the icon) opens the window again, a right click (or the menu key) shows Windows'
//! own menu with Open window and a red Close (`tetherly_core::traymenu_win`).
//!
//! Plain Shell_NotifyIcon on a hidden window of the UI thread: GPUI's loop dispatches every
//! message of the thread, so the icon needs no thread or crate of its own.

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

use gpui_kit::App;
use tetherly_core::uiwin;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, CreateWindowExW, DefWindowProcW, DestroyIcon, HICON, LR_DEFAULTCOLOR, RegisterClassW,
    RegisterWindowMessageW, SM_CXSMICON, SW_HIDE, ShowWindow, WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WNDCLASSW,
    WS_POPUP,
};
use windows::core::w;

use crate::{assets, core, i18n, windows as wins};

const CALLBACK: u32 = WM_APP + 1;
const ID: u32 = 1;
// NIN_SELECT | NINF_KEY: Enter or Space on the focused icon
const NIN_KEYSELECT: u32 = NIN_SELECT | 0x1;

static HWND_: AtomicIsize = AtomicIsize::new(0);
static ICON: AtomicIsize = AtomicIsize::new(0);
/// Explorer's broadcast after it restarts (or the taskbar's DPI changes): the icon is gone then.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// On the UI thread, once, before core starts (with `--background` the icon is the only UI).
pub fn init(cx: &mut App) {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("TetherlyTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc_),
            hInstance: inst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::SeqCst);
        // a hidden top-level window, not a message-only one: only these get TaskbarCreated
        let Ok(h) = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst.into()), None)
        else {
            eprintln!("no tray icon: no window");
            return;
        };
        HWND_.store(h.0 as isize, Ordering::SeqCst);
    }
    if add() {
        wins::set_tray_present(true);
    }
    // the icon must not outlive the process (a ghost stays until the pointer crosses it)
    cx.on_app_quit(|_| async { remove() }).detach();
}

/// Removes the icon. From any thread; safe to call twice.
pub fn remove() {
    let h = HWND_.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    let mut nid = base(HWND(h as *mut _));
    nid.uFlags = Default::default();
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn base(h: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: h,
        uID: ID,
        ..Default::default()
    }
}

fn add() -> bool {
    let h = HWND_.load(Ordering::SeqCst);
    if h == 0 {
        return false;
    }
    let icon = load_icon();
    let mut nid = base(HWND(h as *mut _));
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = CALLBACK;
    nid.hIcon = icon;
    let tip = i18n::t("main.brand");
    for (d, c) in nid.szTip.iter_mut().zip(tip.encode_utf16().take(127)) {
        *d = c;
    }
    unsafe {
        if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            eprintln!("no tray icon: the shell refused it");
            return false;
        }
        // version 4: NIN_SELECT on a click, WM_CONTEXTMENU with the anchor point in wparam
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
    }
    // the shell keeps its own copy
    let old = ICON.swap(icon.0 as isize, Ordering::SeqCst);
    if old != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(old as *mut _));
        }
    }
    true
}

/// The small-icon size at the system DPI, picked from the bundled .ico (PNG or DIB entries).
fn load_icon() -> HICON {
    let Some(ico) = assets::Assets::get("shell/tray.ico") else { return HICON::default() };
    let want = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) }.max(16);
    let Some(entry) = pick_entry(ico, want as u32) else { return HICON::default() };
    unsafe { CreateIconFromResourceEx(entry, true, 0x0003_0000, want, want, LR_DEFAULTCOLOR) }.unwrap_or_default()
}

/// The smallest entry at least `want` pixels wide, else the largest.
fn pick_entry(ico: &[u8], want: u32) -> Option<&[u8]> {
    let n = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    let mut largest: Option<(u32, &[u8])> = None;
    for i in 0..n {
        let e = ico.get(6 + 16 * i..22 + 16 * i)?;
        // 0 means 256
        let w = if e[0] == 0 { 256 } else { e[0] as u32 };
        let len = u32::from_le_bytes(e[8..12].try_into().ok()?) as usize;
        let off = u32::from_le_bytes(e[12..16].try_into().ok()?) as usize;
        let Some(bytes) = ico.get(off..off.checked_add(len)?) else { continue };
        if w >= want && best.is_none_or(|(bw, _)| w < bw) {
            best = Some((w, bytes));
        }
        if largest.is_none_or(|(lw, _)| w > lw) {
            largest = Some((w, bytes));
        }
    }
    best.or(largest).map(|(_, b)| b)
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == CALLBACK {
        // version 4: the event in lparam's low word, the anchor point in wparam
        match (lp.0 & 0xffff) as u32 {
            NIN_SELECT | NIN_KEYSELECT => tetherly_core::app::open_main(core::app()),
            WM_CONTEXTMENU => {
                let x = (wp.0 & 0xffff) as u16 as i16 as i32;
                let y = ((wp.0 >> 16) & 0xffff) as u16 as i16 as i32;
                menu(x, y);
            }
            _ => {}
        }
        return LRESULT(0);
    }
    let tc = TASKBAR_CREATED.load(Ordering::Relaxed);
    if tc != 0 && msg == tc {
        add();
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(h, msg, wp, lp) }
}

/// Runs inside the icon's message, where the menu's own loop runs until a choice.
fn menu(x: i32, y: i32) {
    use tetherly_core::traymenu_win::{Pick, show};
    match show(x, y, &i18n::t("tray.open"), &i18n::t("tray.close")) {
        Some(Pick::Open) => tetherly_core::app::open_main(core::app()),
        Some(Pick::Close) => close_now(),
        None => {}
    }
}

/// Close from the menu: everything Tetherly shows goes at once, then the features stop on core's
/// shutdown worker and the process exits (a few seconds the user no longer sees).
fn close_now() {
    remove();
    for label in [uiwin::MAIN, uiwin::PHONE, uiwin::PHOTOS, uiwin::CAMERA_SETTINGS, uiwin::MIC_SETTINGS] {
        if let Some(h) = wins::hwnd(label) {
            // this thread owns the windows: hidden before the menu's click returns
            unsafe {
                let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
            }
            wins::hide(label);
        }
    }
    tetherly_core::app::quit(core::app());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_bundled_icon_size() {
        let ico = assets::Assets::get("shell/tray.ico").expect("bundled");
        let e16 = pick_entry(ico, 16).unwrap();
        let e20 = pick_entry(ico, 20).unwrap();
        let e999 = pick_entry(ico, 999).unwrap();
        assert!(e16.len() < e20.len(), "20 px takes the 24 px entry");
        assert!(e999.len() >= e20.len(), "too big takes the largest");
        assert_eq!(&e16[..4], b"\x89PNG");
    }
}
