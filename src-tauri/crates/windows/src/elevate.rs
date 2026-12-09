//! Runs this exe again elevated (one UAC prompt), hidden, and waits for it. No PowerShell.
//!
//! The host uses it for `tetherly.exe --tool <feature> setup|uninstall|...`: the elevated child
//! does the work and writes its log; the caller reads the exit code.

use std::path::Path;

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

/// Starts `exe args..` with the "runas" verb, hidden, waits and returns its exit code.
/// `Ok(DECLINED)` when the user said no to the prompt.
#[cfg(windows)]
pub fn run_elevated(exe: &Path, args: &[String]) -> Result<u32, String> {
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
    if info.hProcess.is_invalid() {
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

/// [`run_elevated`] on the running exe: `tetherly.exe <args>` elevated.
pub fn run_self_elevated(args: &[String]) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this exe: {e}"))?;
    run_elevated(&exe, args)
}

#[cfg(test)]
mod tests {
    use super::quote_arg;

    #[test]
    fn quotes_like_argv() {
        assert_eq!(quote_arg("setup"), "setup");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r"C:\a b\log.txt"), r#""C:\a b\log.txt""#);
        assert_eq!(quote_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }
}
