//! Runs this exe again elevated (one UAC prompt), hidden, and waits for it. No PowerShell.
//!
//! The host uses it for `tetherly.exe --tool <feature> setup|uninstall|...`: the elevated child
//! does the work and writes its log; the caller reads the exit code.
//!
//! The app registers a [`Broker`] (its session's elevated helper): [`run_self_elevated`] asks it
//! first and prompts only when it declines the request.

use std::path::Path;
use std::sync::OnceLock;

/// Runs one `run_self_elevated` request without a prompt of its own. `None`: not handled here,
/// prompt as before. `Some(Ok(DECLINED))` when the broker's own (one) prompt was declined.
pub type Broker = fn(&[String]) -> Option<Result<u32, String>>;

static BROKER: OnceLock<Broker> = OnceLock::new();

/// Set once by the app at startup; never in tool processes or tests.
pub fn set_broker(b: Broker) {
    let _ = BROKER.set(b);
}

/// What [`run_self_elevated`] returns when the user declined the prompt (ERROR_CANCELLED).
pub const DECLINED: u32 = 1223;

/// Quotes one argument the way `CommandLineToArgvW` and the Rust runtime split it.
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// True when this process runs with an elevated token.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: plain token query on our own process; the handle is closed below.
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            Some(&mut e as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(tok);
        ok && e.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// UAC is on (`EnableLUA` is not 0). With it off "runas" shows no prompt: an administrator's
/// processes already run elevated, and nobody else's can be.
#[cfg(windows)]
pub fn uac_enabled() -> bool {
    use crate::setup::sys::{View, reg_dword};
    use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    reg_dword(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
        "EnableLUA",
        View::Default,
    ) != Some(0)
}

#[cfg(not(windows))]
pub fn uac_enabled() -> bool {
    true
}

/// Pure: an elevated step can run (after a prompt, or none when this process is elevated).
/// False only with UAC off in an unelevated process, where "runas" would run it unelevated.
pub fn can_elevate(uac_on: bool, elevated: bool) -> bool {
    uac_on || elevated
}

/// Starts `exe args..` with the "runas" verb, hidden, waits and returns its exit code.
/// `Ok(DECLINED)` when the user said no to the prompt.
#[cfg(windows)]
pub fn run_elevated(exe: &Path, args: &[String]) -> Result<u32, String> {
    // an elevated child gets the user's environment, not ours, so a side-by-side test copy
    // (TETHERLY_INSTANCE) could not pass its id on; it never elevates
    if crate::instance::active() {
        return Err(format!("not elevating {}: TETHERLY_INSTANCE is set (test copy)", exe.display()));
    }
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::PCWSTR;

    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let file = wide(&exe.to_string_lossy());
    let params = wide(
        &args
            .iter()
            .map(|a| quote_arg(a))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: every pointer in `info` points into a buffer that lives until the call returns.
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        if e.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(DECLINED);
        }
        return Err(format!("cannot start {} elevated: {e}", exe.display()));
    }
    // a copy: SHELLEXECUTEINFOW is packed on x86, so no reference to its fields
    let process = info.hProcess;
    if process.is_invalid() {
        return Err("the elevated process handle is missing".into());
    }
    // SAFETY: hProcess is ours (SEE_MASK_NOCLOSEPROCESS) and closed once below.
    unsafe {
        let waited = WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let got = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        if waited != WAIT_OBJECT_0 || got.is_err() {
            return Err("waiting for the elevated process failed".into());
        }
        Ok(code)
    }
}

#[cfg(not(windows))]
pub fn run_elevated(exe: &Path, _args: &[String]) -> Result<u32, String> {
    Err(format!("cannot elevate {} on this OS", exe.display()))
}

/// Starts `exe args..` with the "runas" verb, hidden, and returns at once with its process handle
/// (the caller closes it). `Ok(None)` when the user said no to the prompt.
#[cfg(windows)]
pub fn start_elevated(exe: &Path, args: &[String]) -> Result<Option<windows::Win32::Foundation::HANDLE>, String> {
    // an elevated child gets the user's environment, not ours, so a side-by-side test copy
    // (TETHERLY_INSTANCE) could not pass its id on; it never elevates
    if crate::instance::active() {
        return Err(format!("not elevating {}: TETHERLY_INSTANCE is set (test copy)", exe.display()));
    }
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::PCWSTR;

    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let file = wide(&exe.to_string_lossy());
    let params = wide(&args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" "));
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: every pointer in `info` points into a buffer that lives until the call returns.
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        if e.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(None);
        }
        return Err(format!("cannot start {} elevated: {e}", exe.display()));
    }
    // a copy: SHELLEXECUTEINFOW is packed on x86, so no reference to its fields
    let process = info.hProcess;
    if process.is_invalid() {
        return Err("the elevated process handle is missing".into());
    }
    Ok(Some(info.hProcess))
}

/// [`run_elevated`] on the running exe: `tetherly.exe <args>` elevated. The [`Broker`], when one
/// is set and takes the request, runs it with no prompt.
pub fn run_self_elevated(args: &[String]) -> Result<u32, String> {
    if let Some(r) = BROKER.get().and_then(|b| b(args)) {
        return r;
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this exe: {e}"))?;
    run_elevated(&exe, args)
}

#[cfg(test)]
mod tests {
    use super::{can_elevate, quote_arg};

    #[test]
    fn uac_off_elevates_only_an_elevated_process() {
        assert!(can_elevate(true, false));
        assert!(can_elevate(true, true));
        assert!(can_elevate(false, true));
        assert!(!can_elevate(false, false));
    }

    #[test]
    fn quotes_like_argv() {
        assert_eq!(quote_arg("setup"), "setup");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r"C:\a b\log.txt"), r#""C:\a b\log.txt""#);
        assert_eq!(quote_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }
}
