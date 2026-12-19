//! Process-wide Windows plumbing: crash handler, DPI, COM pin.

use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
    SetProcessDpiAwareness,
};

/// Before any window exists, feature windows included; a manifest that already set it wins.
/// Per-monitor v2 needs Windows 10 1703, so it is looked up at run time; older builds get
/// per-monitor v1 (Windows 8.1).
pub fn set_dpi_awareness() {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type SetCtx = unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> windows::core::BOOL;
    unsafe {
        let v2 = GetModuleHandleW(windows::core::w!("user32.dll"))
            .ok()
            .and_then(|m| GetProcAddress(m, windows::core::s!("SetProcessDpiAwarenessContext")));
        match v2 {
            Some(f) => {
                let f: SetCtx = std::mem::transmute(f);
                let _ = f(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            None => {
                let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
            }
        }
    }
}

fn crash_log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("logs").join("crash.log")
}

fn crash_line(text: &str) {
    let path = crash_log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{secs} {text}");
    }
}

unsafe extern "system" fn on_unhandled(info: *const EXCEPTION_POINTERS) -> i32 {
    let (code, addr) = unsafe {
        info.as_ref()
            .and_then(|p| p.ExceptionRecord.as_ref())
            .map(|r| (r.ExceptionCode.0 as u32, r.ExceptionAddress as usize))
            .unwrap_or((0, 0))
    };
    let thread = std::thread::current().name().unwrap_or("?").to_string();
    crash_line(&format!(
        "unhandled exception 0x{code:08X} at 0x{addr:X} on thread {thread}"
    ));
    0 // EXCEPTION_CONTINUE_SEARCH: Windows Error Reporting still runs
}

/// Features use WinRT on threads relying on the implicit MTA; without this pin its teardown fails
/// them (CO_E_SERVER_STOPPING) or leaves cached factories pointing into unloaded code.
pub fn pin_com_mta() {
    static PINNED: OnceLock<()> = OnceLock::new();
    PINNED.get_or_init(|| {
        // the cookie is leaked on purpose
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() };
    });
}

/// Logs to `%LOCALAPPDATA%\Tetherly\logs\crash.log`; panics still unwind into `catch_unwind`.
pub fn install_crash_handler() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current().name().unwrap_or("?").to_string();
            crash_line(&format!("panic on thread {thread}: {info}"));
            previous(info);
        }));
        unsafe {
            SetUnhandledExceptionFilter(Some(on_unhandled));
        }
    });
}

/// Opens the Apple ID page (where an Apple ID is created) in the default browser. The URL is
/// fixed here, so the page cannot open anything else.
#[cfg(feature = "sideload")]
#[tauri::command]
pub fn open_apple_id_page() -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::w;
    let r = unsafe { ShellExecuteW(None, w!("open"), w!("https://account.apple.com/account"), None, None, SW_SHOWNORMAL) };
    if r.0 as isize > 32 { Ok(()) } else { Err(i18n::t("install.signin.cannotOpenBrowser").into()) }
}

/// The iPhone app's TestFlight invite.
// TODO: the real TestFlight link
pub const TESTFLIGHT_URL: &str = "https://testflight.apple.com/join/REPLACE_ME";

/// Opens the iPhone app's TestFlight page in the default browser. The URL is fixed here.
#[tauri::command]
pub fn open_testflight_page() -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{w, HSTRING};
    let r = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(TESTFLIGHT_URL), None, None, SW_SHOWNORMAL) };
    if r.0 as isize > 32 { Ok(()) } else { Err(i18n::t("setup.getApp.cannotOpen").into()) }
}
