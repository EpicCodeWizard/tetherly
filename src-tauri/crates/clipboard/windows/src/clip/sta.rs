#![allow(clippy::missing_safety_doc)] // raw Win32 handle helpers; callers pass handles the clipboard just gave them
//! STA thread with a message loop and a hidden clipboard owner window; delayed renders and the OLE object live here.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{JoinHandle, ThreadId};

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR};

use super::restore_plan::{DEFAULT_ATTEMPTS, is_busy, retry_run, std_sleep};
use crate::core::{CbError, CbResult};

const WM_INVOKE: u32 = WM_APP + 1;
const WM_SHUTDOWN: u32 = WM_APP + 2;

type Job = Box<dyn FnOnce() + Send>;

/// A delayed-render source for one format (WM_RENDERFORMAT / WM_RENDERALLFORMATS).
pub struct DelayedRender {
    pub create: Box<dyn Fn() -> HANDLE>,
    pub free: Box<dyn Fn(HANDLE)>,
    pub owner_frees: bool,
}

struct StaState {
    queue: Arc<Mutex<VecDeque<Job>>>,
    hwnd: HWND,
    pending: HashMap<u32, DelayedRender>,
    owner_freed: Vec<HANDLE>,
    ole_object: Option<IDataObject>,
    on_update: Option<Box<dyn Fn()>>,
}

thread_local! {
    static STATE: RefCell<Option<StaState>> = const { RefCell::new(None) };
}

pub struct StaThread {
    hwnd: usize,
    thread_id: ThreadId,
    queue: Arc<Mutex<VecDeque<Job>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    disposed: AtomicBool,
}

impl StaThread {
    /// Starts the thread and waits until its window exists.
    pub fn start(name: &str) -> CbResult<Arc<Self>> {
        let queue: Arc<Mutex<VecDeque<Job>>> = Arc::new(Mutex::new(VecDeque::new()));
        let q2 = queue.clone();
        let (tx, rx) = mpsc::channel::<Result<usize, String>>();
        let join =
            std::thread::Builder::new().name(name.into()).spawn(move || run(q2, tx)).map_err(|e| CbError::Other(format!("clipboard thread: {e}")))?;
        let thread_id = join.thread().id();
        let hwnd = rx.recv().map_err(|_| CbError::Other("Clipboard thread failed to start".into()))?.map_err(CbError::Other)?;
        Ok(Arc::new(Self { hwnd, thread_id, queue, join: Mutex::new(Some(join)), disposed: AtomicBool::new(false) }))
    }

    pub fn owner_window(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    pub fn is_current_thread(&self) -> bool {
        std::thread::current().id() == self.thread_id
    }

    fn post<F: FnOnce() + Send + 'static>(&self, f: F) -> CbResult<()> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(CbError::Other("Clipboard thread is not accepting work".into()));
        }
        self.queue.lock().unwrap().push_back(Box::new(f));
        unsafe { PostMessageW(Some(self.owner_window()), WM_INVOKE, WPARAM(0), LPARAM(0)) }
            .map_err(|_| CbError::Other("Clipboard thread is not accepting work".into()))
    }

    /// Runs work on the STA thread and blocks for the result (inline when already on it).
    pub fn invoke<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> CbResult<T> {
        if self.is_current_thread() {
            return Ok(f());
        }
        let (tx, rx) = mpsc::channel();
        self.post(move || {
            let _ = tx.send(f());
        })?;
        rx.recv().map_err(|_| CbError::Other("Clipboard thread stopped".into()))
    }

    /// Async form of invoke.
    pub async fn invoke_async<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> CbResult<T> {
        if self.is_current_thread() {
            return Ok(f());
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.post(move || {
            let _ = tx.send(f());
        })?;
        rx.await.map_err(|_| CbError::Other("Clipboard thread stopped".into()))
    }

    /// Renders or flushes anything this thread still owns on the clipboard, then stops the thread.
    pub fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) || self.is_current_thread() {
            return;
        }
        unsafe {
            let _ = PostMessageW(Some(self.owner_window()), WM_SHUTDOWN, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.lock().unwrap().take() {
            let _ = j.join();
        }
    }
}

impl Drop for StaThread {
    fn drop(&mut self) {
        self.dispose();
    }
}

/// STA-thread only. Called right after SetClipboardData(format, NULL).
pub fn add_delayed_render(format: u32, r: DelayedRender) {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.pending.insert(format, r);
        }
    });
}

/// STA-thread only. Handles the system does not free (private range); released on WM_DESTROYCLIPBOARD.
pub fn track_owner_freed(h: HANDLE) {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.owner_freed.push(h);
        }
    });
}

/// STA-thread only. The IDataObject last placed with OleSetClipboard; flushed on dispose.
pub fn set_ole_object(o: Option<IDataObject>) {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.ole_object = o;
        }
    });
}

/// STA-thread only. Calls `f` on every WM_CLIPBOARDUPDATE (any process changed the clipboard); None stops it.
pub fn set_update_listener(f: Option<Box<dyn Fn()>>) {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            unsafe {
                match (&st.on_update, &f) {
                    (None, Some(_)) => {
                        let _ = AddClipboardFormatListener(st.hwnd);
                    }
                    (Some(_), None) => {
                        let _ = RemoveClipboardFormatListener(st.hwnd);
                    }
                    _ => {}
                }
            }
            st.on_update = f;
        }
    });
}

pub fn pending_render_count() -> usize {
    STATE.with(|s| s.borrow().as_ref().map(|st| st.pending.len()).unwrap_or(0))
}

fn run(queue: Arc<Mutex<VecDeque<Job>>>, ready: mpsc::Sender<Result<usize, String>>) {
    unsafe {
        let ole_ok = OleInitialize(None).is_ok();
        let hinst: HINSTANCE = GetModuleHandleW(None).map(|m| m.into()).unwrap_or_default();
        let class = HSTRING::from(format!("TetherlyClipboardRestoreOwner.{}", crate::core::new_guid_hex()));
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            if ole_ok {
                OleUninitialize();
            }
            let _ = ready.send(Err(format!("RegisterClassEx failed ({})", GetLastError().0)));
            return;
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(atom as usize as *const u16),
            &HSTRING::from("Tetherly clipboard"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                if ole_ok {
                    OleUninitialize();
                }
                let _ = ready.send(Err(format!("CreateWindowEx failed (0x{:08X})", e.code().0)));
                return;
            }
        };
        STATE.with(|s| {
            *s.borrow_mut() =
                Some(StaState { queue: queue.clone(), hwnd, pending: HashMap::new(), owner_freed: Vec::new(), ole_object: None, on_update: None });
        });
        let _ = ready.send(Ok(hwnd.0 as usize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        loop {
            let job = queue.lock().unwrap().pop_front();
            match job {
                Some(j) => j(),
                None => break,
            }
        }
        STATE.with(|s| *s.borrow_mut() = None);
        let _ = UnregisterClassW(PCWSTR(atom as usize as *const u16), Some(hinst));
        if ole_ok {
            OleUninitialize();
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // never let a panic unwind into user32
    let handled = std::panic::catch_unwind(|| unsafe { handle(hwnd, msg, wp) }).unwrap_or(false);
    if handled { LRESULT(0) } else { unsafe { DefWindowProcW(hwnd, msg, wp, lp) } }
}

unsafe fn handle(hwnd: HWND, msg: u32, wp: WPARAM) -> bool {
    match msg {
        WM_INVOKE => {
            let q = STATE.with(|s| s.borrow().as_ref().map(|st| st.queue.clone()));
            if let Some(q) = q {
                loop {
                    let job = q.lock().unwrap().pop_front();
                    match job {
                        Some(j) => j(),
                        None => break,
                    }
                }
            }
            true
        }
        WM_SHUTDOWN => {
            shutdown(hwnd);
            true
        }
        WM_RENDERFORMAT => {
            unsafe { render_one(wp.0 as u32) };
            true
        }
        WM_RENDERALLFORMATS => {
            unsafe { render_all(hwnd) };
            true
        }
        WM_DESTROYCLIPBOARD => {
            let freed = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let st = b.as_mut()?;
                st.pending.clear();
                Some(std::mem::take(&mut st.owner_freed))
            });
            for h in freed.unwrap_or_default() {
                unsafe {
                    let _ = windows::Win32::Foundation::GlobalFree(Some(HGLOBAL(h.0)));
                }
            }
            true
        }
        WM_CLIPBOARDUPDATE => {
            STATE.with(|s| {
                if let Some(f) = s.borrow().as_ref().and_then(|st| st.on_update.as_ref()) {
                    f();
                }
            });
            true
        }
        WM_DESTROY => {
            set_update_listener(None);
            unsafe { PostQuitMessage(0) };
            true
        }
        _ => false,
    }
}

// called while the requester holds the clipboard open
unsafe fn render_one(format: u32) {
    let r = STATE.with(|s| s.borrow_mut().as_mut().and_then(|st| st.pending.remove(&format)));
    let Some(r) = r else { return };
    let h = (r.create)();
    if h.is_invalid() || h.0.is_null() {
        return;
    }
    match unsafe { SetClipboardData(format, Some(h)) } {
        Err(_) => (r.free)(h),
        Ok(_) => {
            if r.owner_frees {
                track_owner_freed(h);
            }
        }
    }
}

unsafe fn render_all(hwnd: HWND) {
    if pending_render_count() == 0 {
        return;
    }
    // other processes may hold the clipboard; without an open the delayed data is lost
    let opened = retry_run(|| unsafe { OpenClipboard(Some(hwnd)).is_ok() }, |ok| !*ok, DEFAULT_ATTEMPTS, &std_sleep);
    if !opened {
        return;
    }
    unsafe {
        if GetClipboardOwner().ok() != Some(hwnd) {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.pending.clear();
                }
            });
        } else {
            let formats: Vec<u32> = STATE.with(|s| s.borrow().as_ref().map(|st| st.pending.keys().copied().collect()).unwrap_or_default());
            for f in formats {
                render_one(f);
            }
        }
        let _ = CloseClipboard();
    }
}

fn shutdown(hwnd: HWND) {
    let obj = STATE.with(|s| s.borrow_mut().as_mut().and_then(|st| st.ole_object.take()));
    if let Some(obj) = obj {
        unsafe {
            if OleIsCurrentClipboard(&obj).is_ok() {
                retry_run(|| OleFlushClipboard().err().map(|e| e.code().0).unwrap_or(0), |hr| is_busy(*hr), DEFAULT_ATTEMPTS, &std_sleep);
            }
        }
    }
    // destroying the owner sends WM_RENDERALLFORMATS for anything still delayed, then WM_DESTROY
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    let _ = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd));
}

/// Waits while dispatching COM calls (like a .NET STA wait), so this thread's objects stay served.
pub fn sta_wait(event: HANDLE, timeout_ms: u32) -> bool {
    use windows::Win32::System::Com::{COWAIT_DISPATCH_CALLS, CoWaitForMultipleHandles};
    unsafe {
        match CoWaitForMultipleHandles(COWAIT_DISPATCH_CALLS.0 as u32, timeout_ms, &[event]) {
            Ok(_) => true,
            Err(e) if e.code().0 == 0x80010115u32 as i32 => false,
            Err(_) => windows::Win32::System::Threading::WaitForSingleObject(event, timeout_ms) == WAIT_OBJECT_0,
        }
    }
}
