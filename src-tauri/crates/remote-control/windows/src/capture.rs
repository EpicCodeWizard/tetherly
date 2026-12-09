//! Capture thread: message-only window, low-level keyboard and mouse hooks (which can swallow
//! input), and raw mouse input for relative motion. Signals go out over the `signal` ring.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, SetWindowsHookExW, UnhookWindowsHookEx, UnregisterClassW,
    HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT, WNDCLASSW,
};

#[derive(Debug, Clone, Copy)]
pub struct CaptureOpts {
    pub hotkey: Hotkey,
    pub exclusive: bool,
    /// F1/F12 horizontal swipe magnitude (F1 = -units left, F12 = +units right).
    pub sidescroll_units: i32,
    /// Shift+F1/Shift+F12 vertical scroll magnitude (Shift+F1 up).
    pub scroll_units: i32,
    /// Run the hook thread at HIGHEST priority with power throttling off.
    pub boost: bool,
}

use crate::config::Hotkey;
use crate::error::{BleHidError, Result};
use crate::hid::events::InputEvent;
use crate::keyhook::{self, KeyState};
pub use crate::signal::{CaptureSignal, SignalRx, SignalTx};

struct CaptureState {
    tx: SignalTx,
    enabled: Arc<AtomicBool>,
    exclusive: Arc<AtomicBool>,
    keys: KeyState,
}

thread_local! {
    static STATE: RefCell<Option<CaptureState>> = const { RefCell::new(None) };
    static HOOKS: RefCell<(Option<HHOOK>, Option<HHOOK>)> = const { RefCell::new((None, None)) };
    static WINDOW: RefCell<Option<(HWND, HINSTANCE)>> = const { RefCell::new(None) };
}

const CLASS_NAME: windows::core::PCWSTR = w!("blehidCaptureWnd");

pub struct Capture {
    thread: Option<JoinHandle<()>>,
    enabled: Arc<AtomicBool>,
    exclusive: Arc<AtomicBool>,
    thread_id: u32,
}

impl Capture {
    pub fn start(opts: CaptureOpts) -> Result<(Self, SignalRx)> {
        let (tx, rx) = crate::signal::channel();
        let enabled = Arc::new(AtomicBool::new(false));
        let exclusive_flag = Arc::new(AtomicBool::new(opts.exclusive));

        let (init_tx, init_rx) = std_mpsc::channel::<std::result::Result<u32, String>>();

        let enabled_c = enabled.clone();
        let exclusive_c = exclusive_flag.clone();
        let thread = std::thread::Builder::new()
            .name("blehid-capture".into())
            .spawn(move || {
                capture_thread_main(tx, enabled_c, exclusive_c, opts, init_tx);
            })
            .map_err(|e| BleHidError::Capture(format!("spawn capture thread: {e}")))?;

        let thread_id = match init_rx.recv() {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => return Err(BleHidError::Capture(e)),
            Err(_) => return Err(BleHidError::Capture("capture thread died at startup".into())),
        };

        Ok((Self { thread: Some(thread), enabled, exclusive: exclusive_flag, thread_id }, rx))
    }

    pub fn set_capture(&self, on: bool) {
        self.enabled.store(on, Ordering::SeqCst);
    }
    pub fn is_capturing(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    pub fn set_exclusive(&self, on: bool) {
        self.exclusive.store(on, Ordering::SeqCst);
    }
    pub fn is_exclusive(&self) -> bool {
        self.exclusive.load(Ordering::SeqCst)
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.enabled.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = t.join();
        }
    }
}

/// Still unhooks when dropped without `stop`, so hooks never outlive their owner.
impl Drop for Capture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn capture_thread_main(
    tx: SignalTx,
    enabled: Arc<AtomicBool>,
    exclusive: Arc<AtomicBool>,
    opts: CaptureOpts,
    init_tx: std_mpsc::Sender<std::result::Result<u32, String>>,
) {
    // hooks run on this loop: a late wakeup delays every key, and Windows drops stalled hooks
    let _boost = crate::tuning::hot_thread(opts.boost);
    unsafe {
        let thread_id = windows::Win32::System::Threading::GetCurrentThreadId();

        STATE.with(|s| {
            *s.borrow_mut() = Some(CaptureState {
                tx,
                enabled,
                exclusive,
                keys: KeyState::new(opts.hotkey, opts.sidescroll_units, opts.scroll_units),
            });
        });

        if let Err(e) = install(thread_id, &init_tx) {
            teardown();
            let _ = init_tx.send(Err(e.to_string()));
            return;
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = DispatchMessageW(&msg);
        }

        teardown();
    }
}

/// Leaves nothing behind, so a later capture in the same process starts clean.
unsafe fn teardown() {
    HOOKS.with(|h| {
        let mut h = h.borrow_mut();
        let (k, m) = (h.0.take(), h.1.take());
        if let Some(k) = k {
            let _ = UnhookWindowsHookEx(k);
        }
        if let Some(m) = m {
            let _ = UnhookWindowsHookEx(m);
        }
    });
    if let Some((hwnd, hinst)) = WINDOW.with(|w| w.borrow_mut().take()) {
        let rid = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: HWND::default(),
        };
        let _ = RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(CLASS_NAME, Some(hinst));
    }
    STATE.with(|s| s.borrow_mut().take());
}

unsafe fn install(
    thread_id: u32,
    init_tx: &std_mpsc::Sender<std::result::Result<u32, String>>,
) -> Result<()> {
    let hmodule = GetModuleHandleW(None)?;
    let hinst: HINSTANCE = hmodule.into();

    let class_name = CLASS_NAME;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        lpszClassName: class_name,
        ..Default::default()
    };
    RegisterClassW(&wc);

    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class_name,
        w!("blehid"),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        Some(HWND_MESSAGE),
        None,
        Some(hinst),
        None,
    )?;
    WINDOW.with(|w| *w.borrow_mut() = Some((hwnd, hinst)));

    // raw input still sees motion while the hook suppresses it; INPUTSINK works without focus
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32)?;

    let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(hinst), 0)?;
    HOOKS.with(|h| h.borrow_mut().0 = Some(kbd));
    let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hinst), 0)?;
    HOOKS.with(|h| h.borrow_mut().1 = Some(mouse));

    let _ = init_tx.send(Ok(thread_id));
    Ok(())
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_INPUT {
            handle_raw_input(lparam);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

unsafe fn handle_raw_input(lparam: LPARAM) {
    // stack RAWINPUT, no size probe: hot path for a 1000 Hz mouse
    let mut raw: RAWINPUT = std::mem::zeroed();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let got = GetRawInputData(
        HRAWINPUT(lparam.0 as *mut _),
        RID_INPUT,
        Some((&mut raw as *mut RAWINPUT).cast()),
        &mut size,
        header_size,
    );
    if got == u32::MAX || got == 0 {
        return;
    }
    if raw.header.dwType == RIM_TYPEMOUSE.0 {
        let mouse = &raw.data.mouse;
        // MOUSE_MOVE_ABSOLUTE
        let absolute = (mouse.usFlags.0 & 0x0001) != 0;
        let (dx, dy) = (mouse.lLastX, mouse.lLastY);
        if !absolute && (dx != 0 || dy != 0) {
            emit_if_capturing(InputEvent::MouseMove { dx, dy });
        }
    }
}

// hook bodies: no allocation, no lock

extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let now = Instant::now();
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let extended = (info.flags.0 & 0x01) != 0; // LLKHF_EXTENDED
        let msg = wparam.0 as u32;

        let swallow = STATE.with(|s| {
            let mut b = s.borrow_mut();
            let Some(state) = b.as_mut() else { return false };
            let capturing = state.enabled.load(Ordering::Relaxed);
            let exclusive = state.exclusive.load(Ordering::Relaxed);
            let CaptureState { tx, keys, .. } = state;
            keys.on_key(info.vkCode as u16, info.scanCode, extended, msg, capturing, exclusive, now, &mut |sig| {
                tx.push(sig);
            })
        });

        if swallow {
            LRESULT(1)
        } else {
            CallNextHookEx(None, code, wparam, lparam)
        }
    }
}

extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let now = Instant::now();
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let msg = wparam.0 as u32;

        let swallow = STATE.with(|s| {
            let mut b = s.borrow_mut();
            let Some(state) = b.as_mut() else { return false };
            let capturing = state.enabled.load(Ordering::Relaxed);
            let exclusive = state.exclusive.load(Ordering::Relaxed);
            let tx = &mut state.tx;
            keyhook::on_mouse(msg, info.mouseData, capturing, exclusive, now, &mut |sig| {
                tx.push(sig);
            })
        });

        if swallow {
            LRESULT(1)
        } else {
            CallNextHookEx(None, code, wparam, lparam)
        }
    }
}

fn emit_if_capturing(ev: InputEvent) {
    let now = Instant::now();
    STATE.with(|s| {
        let mut b = s.borrow_mut();
        if let Some(state) = b.as_mut() {
            if state.enabled.load(Ordering::Relaxed) {
                state.tx.push(CaptureSignal::Input(ev, now));
            }
        }
    });
}
