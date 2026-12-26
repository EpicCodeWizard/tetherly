//! Capture thread: message-only window, low-level keyboard and mouse hooks (which can swallow
//! input), and raw mouse input for relative motion. Signals go out over the `signal` ring.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, SetWindowsHookExW, UnhookWindowsHookEx, UnregisterClassW,
    HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_INPUT, WM_QUIT, WNDCLASSW, KillTimer, SetTimer, WM_TIMER,
    GetMessageTime, ClipCursor,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{EVENT_SYSTEM_DESKTOPSWITCH, WINEVENT_OUTOFCONTEXT};

#[derive(Debug, Clone, Copy)]
pub struct CaptureOpts {
    pub hotkey: Hotkey,
    pub exclusive: bool,
}

use crate::config::Hotkey;
use crate::error::{BleHidError, Result};
use crate::hid::events::InputEvent;
use crate::keyhook::{self, EscHold, HoldTimer, HookWatch, KeyState, Resync};
pub use crate::signal::{CaptureSignal, Note, SignalRx, SignalTx};

struct CaptureState {
    tx: SignalTx,
    enabled: Arc<AtomicBool>,
    exclusive: Arc<AtomicBool>,
    keys: KeyState,
    esc: EscHold,
}

thread_local! {
    static STATE: RefCell<Option<CaptureState>> = const { RefCell::new(None) };
    static HOOKS: RefCell<(Option<HHOOK>, Option<HHOOK>)> = const { RefCell::new((None, None)) };
    static WINDOW: RefCell<Option<(HWND, HINSTANCE)>> = const { RefCell::new(None) };
    /// The newest hook call's message time (GetTickCount based, like GetLastInputInfo).
    static LAST_HOOK: Cell<u32> = const { Cell::new(0) };
    static LAST_REHOOK: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The newest keyboard hook call's message time: the mouse keeps `LAST_HOOK` fresh on its own.
    static LAST_KEY_HOOK: Cell<u32> = const { Cell::new(0) };
    /// Keys raw input saw that the keyboard hook did not, since the last report.
    static LEAKED: Cell<u32> = const { Cell::new(0) };
    /// The input desktop was the secure one (Ctrl+Alt+Del, UAC, the lock screen) at the last watch.
    static SECURE: Cell<bool> = const { Cell::new(false) };
    /// Windows reported an input desktop switch not yet acted on: catches a visit to the secure
    /// desktop shorter than one watch.
    static SWITCHED: Cell<bool> = const { Cell::new(false) };
    static WATCH: Cell<HookWatch> = const { Cell::new(HookWatch::new()) };
    static DESKTOP_HOOK: Cell<Option<HWINEVENTHOOK>> = const { Cell::new(None) };
}

/// Why the capture layer lets go of the input (for the diagnostics log): holding Escape is the
/// only way out.
pub fn escape_reason() -> &'static str {
    "Escape held"
}

/// Checks the keys the phone holds against the async key state from any thread: for the
/// mirror window getting focus back (from the lock screen, UAC or Ctrl+Alt+Del).
pub fn resync_now() {
    let id = *ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(id) = id {
        unsafe {
            let _ = PostThreadMessageW(id, WM_RESYNC, WPARAM(0), LPARAM(0));
        }
    }
}

/// The running capture thread, for [`release_now`].
static ACTIVE: Mutex<Option<u32>> = Mutex::new(None);

/// Lets go of the PC's input at once from any thread, without the forwarding loop: the capture
/// thread drops the lock as if Escape had been held, and the cursor clip goes now. For the mirror
/// window closing or losing the lock. Never blocks on the loop.
pub fn release_now() {
    unsafe {
        let _ = ClipCursor(None);
    }
    let id = *ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(id) = id {
        unsafe {
            let _ = PostThreadMessageW(id, WM_RELEASE, WPARAM(0), LPARAM(0));
        }
    }
}

const CLASS_NAME: windows::core::PCWSTR = w!("blehidCaptureWnd");
/// The hold-to-escape timer on the capture thread's message window.
const ESCAPE_TIMER: usize = 0xE5C;
/// Checks that Windows still calls the hooks.
const WATCH_TIMER: usize = 0xE5D;
const WATCH_MS: u32 = 500;
/// Posted to the capture thread: reinstall the hooks (on top of any other app's).
const WM_REHOOK: u32 = WM_APP + 0x51;
/// Posted by [`release_now`]: let go of the input.
const WM_RELEASE: u32 = WM_APP + 0x52;
/// Posted by [`resync_now`]: release held keys that are up.
const WM_RESYNC: u32 = WM_APP + 0x53;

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
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread_id);

        Ok((Self { thread: Some(thread), enabled, exclusive: exclusive_flag, thread_id }, rx))
    }

    pub fn set_capture(&self, on: bool) {
        self.enabled.store(on, Ordering::SeqCst);
    }
    pub fn is_capturing(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    pub fn set_exclusive(&self, on: bool) {
        let was = self.exclusive.swap(on, Ordering::SeqCst);
        // fresh hooks go first in the chain, and replace any Windows dropped
        if on && !was {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_REHOOK, WPARAM(0), LPARAM(0));
            }
        }
    }
    pub fn is_exclusive(&self) -> bool {
        self.exclusive.load(Ordering::SeqCst)
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.enabled.store(false, Ordering::SeqCst);
        {
            let mut a = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if *a == Some(self.thread_id) {
                *a = None;
            }
        }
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
    let _boost = crate::tuning::input_thread();
    unsafe {
        let thread_id = windows::Win32::System::Threading::GetCurrentThreadId();

        STATE.with(|s| {
            *s.borrow_mut() = Some(CaptureState {
                tx,
                enabled,
                exclusive,
                keys: KeyState::new(opts.hotkey),
                esc: EscHold::default(),
            });
        });

        if let Err(e) = install(thread_id, &init_tx) {
            teardown();
            let _ = init_tx.send(Err(e.to_string()));
            return;
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.hwnd.is_invalid() && msg.message == WM_REHOOK {
                // modifiers seen before (or missed across the secure desktop) never count here
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.keys.reset_modifiers();
                    }
                });
                // `rehook` resyncs the keys Windows saw (those held in shared mode); one the
                // hook swallowed is still held
                rehook("exclusive input");
                continue;
            }
            if msg.hwnd.is_invalid() && msg.message == WM_RESYNC {
                // all keys only if the desktop switched; a plain refocus keeps swallowed keys
                check_desktop("the mirror window is active again after a desktop switch");
                resync(Resync::Seen, "the mirror window is active again");
                continue;
            }
            if msg.hwnd.is_invalid() && msg.message == WM_RELEASE {
                set_escape_timer(HoldTimer::Disarm);
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        if st.enabled.load(Ordering::SeqCst) && st.exclusive.load(Ordering::SeqCst) {
                            escape(st);
                        }
                    }
                });
                continue;
            }
            let _ = DispatchMessageW(&msg);
        }

        teardown();
    }
}

/// Leaves nothing behind, so a later capture in the same process starts clean.
unsafe fn teardown() {
    if let Some(h) = DESKTOP_HOOK.take() {
        let _ = UnhookWinEvent(h);
    }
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
        for usage in [0x02, 0x06] {
            let rid = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: usage,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: HWND::default(),
            };
            let _ = RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        }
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
    // a key the hook swallowed never reaches raw input: one that does while input is taken means
    // Windows dropped the keyboard hook (see `handle_raw_key`)
    let kbd_rid = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x06, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
    if let Err(e) = RegisterRawInputDevices(&[kbd_rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
        tracing::warn!("raw keyboard input: {e}");
    }

    let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(hinst), 0)?;
    HOOKS.with(|h| h.borrow_mut().0 = Some(kbd));
    let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hinst), 0)?;
    HOOKS.with(|h| h.borrow_mut().1 = Some(mouse));
    LAST_HOOK.set(last_input_tick().unwrap_or(0));
    SECURE.set(on_secure_desktop());
    // out of context: called on this thread's message loop, like the hooks
    let dh = SetWinEventHook(EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH, None, Some(desktop_switched), 0, 0, WINEVENT_OUTOFCONTEXT);
    if dh.is_invalid() {
        tracing::warn!("desktop switch events unavailable; the watch timer alone sees the secure desktop");
    } else {
        DESKTOP_HOOK.set(Some(dh));
    }
    SetTimer(Some(hwnd), WATCH_TIMER, WATCH_MS, None);

    let _ = init_tx.send(Ok(thread_id));
    Ok(())
}

fn last_input_tick() -> Option<u32> {
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { GetLastInputInfo(&mut li).as_bool().then_some(li.dwTime) }
}

/// Windows removes a low-level hook without notice once it misses `LowLevelHooksTimeout` (a
/// busy CPU is enough): keys would stop reaching the phone and the hold escape would die with
/// them. Old hooks go first, so no input is seen twice.
unsafe fn rehook(why: &'static str) {
    let Some((_, hinst)) = WINDOW.with(|w| *w.borrow()) else { return };
    LAST_REHOOK.set(Some(Instant::now()));
    HOOKS.with(|h| {
        let mut h = h.borrow_mut();
        if let Some(k) = h.0.take() {
            let _ = UnhookWindowsHookEx(k);
        }
        if let Some(m) = h.1.take() {
            let _ = UnhookWindowsHookEx(m);
        }
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(hinst), 0) {
            Ok(k) => h.0 = Some(k),
            Err(e) => tracing::warn!("keyboard hook: {e}"),
        }
        match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hinst), 0) {
            Ok(m) => h.1 = Some(m),
            Err(e) => tracing::warn!("mouse hook: {e}"),
        }
    });
    LAST_HOOK.set(last_input_tick().unwrap_or(0));
    WATCH.set(HookWatch::new());
    note(Note::Rehooked(why));
    // releases of keys Windows saw may have gone to it alone while the hook was gone. A key the
    // hook swallowed is never released here: its async state is up however long it is held, and
    // raw input forwards its release if the hook was really gone (`handle_raw_key`)
    resync(Resync::Seen, why);
}

/// Releases on the phone the held keys in `scope` the async key state says are up (see
/// [`KeyState::resync`]).
fn resync(scope: Resync, why: &'static str) {
    let now = Instant::now();
    STATE.with(|s| {
        let mut b = s.borrow_mut();
        let Some(state) = b.as_mut() else { return };
        if !state.enabled.load(Ordering::Relaxed) {
            return;
        }
        let CaptureState { tx, keys, .. } = &mut *state;
        let n = keys.resync(scope, now, |vk| unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0, &mut |sig| {
            tx.push(sig);
        });
        if n > 0 {
            tx.push(CaptureSignal::Note(Note::Resynced { keys: n as u32, why }));
        }
    });
}

/// The secure desktop (Ctrl+Alt+Del, UAC, the lock screen) cannot be opened from here.
fn on_secure_desktop() -> bool {
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0100)) {
            Ok(d) => {
                let _ = CloseDesktop(d);
                false
            }
            Err(_) => true,
        }
    }
}

/// Logged by the forwarding loop: no file or tracing writes on the hook thread.
fn note(n: Note) {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.tx.push(CaptureSignal::Note(n));
        }
    });
}

/// Back on the normal desktop after the secure one (seen by the watch or by a switch event):
/// no hook saw the releases made there, so every held key the async state has up goes, the ones
/// the hook swallowed too. The only resync that may release a swallowed key.
fn check_desktop(why: &'static str) {
    let secure = on_secure_desktop();
    let was = SECURE.replace(secure);
    if secure {
        return;
    }
    if was | SWITCHED.replace(false) {
        resync(Resync::All, why);
    }
}

extern "system" fn desktop_switched(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    SWITCHED.set(true);
    check_desktop("the input desktop switched back");
}

/// The watch timer: input Windows saw that the hooks did not means they are gone.
unsafe fn watch_hooks() {
    check_desktop("back from the secure desktop");
    let Some(input) = last_input_tick() else { return };
    let mut w = WATCH.get();
    let gone = w.tick(input, LAST_HOOK.get());
    WATCH.set(w);
    if !gone {
        return;
    }
    // the secure desktop (UAC, Ctrl+Alt+Del) never calls hooks: at most one retry a second
    if LAST_REHOOK.get().is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1)) {
        return;
    }
    rehook("Windows stopped calling them");
}

/// Lets go of the PC's input from the capture thread alone, before the forwarding loop hears
/// of it, so a stuck loop or a lost phone can never keep the user locked in.
fn escape(state: &mut CaptureState) {
    // the mirror window's clip too: it hears of the escape only through the loop
    unsafe {
        let _ = ClipCursor(None);
    }
    state.esc.reset();
    state.keys.reset_modifiers();
    state.keys.clear_held();
    state.enabled.store(false, Ordering::SeqCst);
    state.exclusive.store(false, Ordering::SeqCst);
    state.tx.push(CaptureSignal::Escape);
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_INPUT {
            handle_raw_input(lparam);
            return LRESULT(0);
        }
        if msg == WM_TIMER && wparam.0 == ESCAPE_TIMER {
            let _ = KillTimer(Some(hwnd), ESCAPE_TIMER);
            STATE.with(|s| {
                if let Some(state) = s.borrow_mut().as_mut() {
                    state.esc.reset();
                    if state.enabled.load(Ordering::Relaxed) && state.exclusive.load(Ordering::Relaxed) {
                        escape(state);
                    }
                }
            });
            return LRESULT(0);
        }
        if msg == WM_TIMER && wparam.0 == WATCH_TIMER {
            watch_hooks();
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
    if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        let k = &raw.data.keyboard;
        handle_raw_key(k.VKey, k.MakeCode, k.Flags, k.Message);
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

/// A key raw input saw. While input is taken the hook swallows every key before raw input sees it,
/// so a key here that the hook did not just see means Windows dropped the keyboard hook: the key
/// would reach the focused window and never the phone. Forward it from here and hook again.
unsafe fn handle_raw_key(vkey: u16, make: u16, flags: u16, message: u32) {
    // 0xFF: the fake keys of E1 sequences (Pause)
    if vkey == 0 || vkey == 0xFF {
        return;
    }
    #[cfg(test)]
    probe::RAW_KEYS.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();
    let at = GetMessageTime() as u32;
    if !keyhook::key_leaked(at, LAST_KEY_HOOK.get()) {
        return;
    }
    let taken = STATE.with(|s| {
        let mut b = s.borrow_mut();
        let Some(state) = b.as_mut() else { return None };
        let capturing = state.enabled.load(Ordering::Relaxed);
        let exclusive = state.exclusive.load(Ordering::Relaxed);
        if !(capturing && exclusive) {
            return None;
        }
        let extended = flags & 0x02 != 0; // RI_KEY_E0
        let CaptureState { tx, keys, esc, .. } = &mut *state;
        // late message times alone are no proof: only a key Windows really got is a leak, so a
        // swallowed press seen here never counts as passed (and is never released by a resync)
        let async_down = GetAsyncKeyState(vkey as i32) as u16 & 0x8000 != 0;
        if !keys.raw_key_passed(vkey, make as u32, extended, message, async_down) {
            return None;
        }
        keys.on_key(vkey, make as u32, extended, message, capturing, exclusive, now, &mut |sig| {
            tx.push(sig);
        });
        // Windows saw this one: its async state is exact
        keys.mark_passed(vkey, make as u32, extended);
        // the hook is gone: the hold escape must still work
        Some(esc.on_key(vkey, message, capturing, exclusive))
    });
    let Some(timer) = taken else { return };
    set_escape_timer(timer);
    LEAKED.set(LEAKED.get() + 1);
    let recent = LAST_REHOOK.get().is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1));
    if !recent {
        note(Note::Leaked { keys: LEAKED.replace(0), vk: vkey });
        rehook("keys passed the keyboard hook");
    }
}

// hook bodies: classify, swallow, push to the ring and return; no allocation, lock, file
// write or wait of any kind, so Windows never times them out

extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let now = Instant::now();
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let extended = (info.flags.0 & 0x01) != 0; // LLKHF_EXTENDED
        let msg = wparam.0 as u32;
        LAST_HOOK.set(info.time);
        LAST_KEY_HOOK.set(info.time);

        let (swallow, timer) = STATE.with(|s| {
            let mut b = s.borrow_mut();
            let Some(state) = b.as_mut() else { return (false, HoldTimer::Keep) };
            let capturing = state.enabled.load(Ordering::Relaxed);
            let exclusive = state.exclusive.load(Ordering::Relaxed);
            let CaptureState { tx, keys, esc, .. } = &mut *state;
            // before the key is forwarded: the escape never depends on the phone or the loop
            let timer = esc.on_key(info.vkCode as u16, msg, capturing, exclusive);
            let swallow = keys.on_key(info.vkCode as u16, info.scanCode, extended, msg, capturing, exclusive, now, &mut |sig| {
                tx.push(sig);
            });
            (swallow, timer)
        });
        set_escape_timer(timer);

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
        LAST_HOOK.set(info.time);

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

/// The hooks run on the capture thread, which owns the window and so the timer.
fn set_escape_timer(t: HoldTimer) {
    let Some((hwnd, _)) = WINDOW.with(|w| *w.borrow()) else { return };
    unsafe {
        match t {
            HoldTimer::Arm => {
                let _ = SetTimer(Some(hwnd), ESCAPE_TIMER, keyhook::HOLD_TO_ESCAPE.as_millis() as u32, None);
            }
            HoldTimer::Disarm => {
                let _ = KillTimer(Some(hwnd), ESCAPE_TIMER);
            }
            HoldTimer::Keep => {}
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

#[cfg(test)]
/// Manual: injects F24 presses while input is taken (the PC's input is held for ~2 s) and
/// prints whether the hook swallowed them (no `Leaked` note) or raw input had to forward them.
mod probe {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY};

    /// Keyboard WM_INPUT messages the capture thread got, swallowed by the hook or not.
    pub(super) static RAW_KEYS: AtomicU32 = AtomicU32::new(0);

    fn send(vk: u16, scan: u16, up: bool) {
        let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() }, time: 0, dwExtraInfo: 0 };
        let i = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } };
        unsafe { SendInput(&[i], std::mem::size_of::<INPUT>() as i32) };
    }

    #[test]
    #[ignore]
    fn probe_hook_vs_raw() {
        let (cap, mut rx) = Capture::start(CaptureOpts { hotkey: Hotkey::parse("Ctrl+Alt+F12").unwrap(), exclusive: false }).unwrap();
        cap.set_capture(true);
        cap.set_exclusive(true);
        std::thread::sleep(std::time::Duration::from_millis(300));
        for _ in 0..5 {
            send(0x87, 0x76, false);
            std::thread::sleep(std::time::Duration::from_millis(40));
            send(0x87, 0x76, true);
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        std::thread::sleep(std::time::Duration::from_millis(1500));
        cap.set_exclusive(false);
        cap.set_capture(false);
        let mut n = 0;
        while let Some(s) = rx.try_recv() {
            match s {
                CaptureSignal::Input(crate::hid::events::InputEvent::KeyDown(_) | crate::hid::events::InputEvent::KeyUp(_), _) => n += 1,
                other => eprintln!("signal {other:?}"),
            }
        }
        eprintln!("key events {n}, raw keyboard messages {}", RAW_KEYS.load(Ordering::Relaxed));
        cap.stop();
    }
}
