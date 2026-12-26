//! HRESULT text for logs.

/// "0xXXXXXXXX (message)" for an HRESULT, looking in the system table, then mfplat, quartz, mf;
/// "(no message text)" when none has it.
pub fn text(hr: i32) -> String {
    use windows::Win32::System::Diagnostics::Debug::*;
    use windows::Win32::System::LibraryLoader::*;
    use windows::core::PCSTR;
    let mut buf = [0u8; 512];
    unsafe {
        let mut n = FormatMessageA(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            None,
            hr as u32,
            0,
            windows::core::PSTR(buf.as_mut_ptr()),
            buf.len() as u32,
            None,
        );
        for m in [c"mfplat.dll", c"quartz.dll", c"mf.dll"] {
            if n != 0 {
                break;
            }
            let name = PCSTR(m.as_ptr() as *const u8);
            let h = GetModuleHandleA(name).or_else(|_| {
                LoadLibraryExA(
                    name,
                    None,
                    LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            });
            if let Ok(h) = h {
                n = FormatMessageA(
                    FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS,
                    Some(h.0 as *const _),
                    hr as u32,
                    0,
                    windows::core::PSTR(buf.as_mut_ptr()),
                    buf.len() as u32,
                    None,
                );
            }
        }
        let mut s = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
        while s.ends_with(['\r', '\n', ' ', '.']) {
            s.pop();
        }
        format!(
            "0x{:08X} ({})",
            hr as u32,
            if s.is_empty() { "no message text" } else { &s }
        )
    }
}

/// [`text`] of a `windows` error's code.
pub fn of(e: &windows::core::Error) -> String {
    text(e.code().0)
}

/// "0xXXXXXXXX (message)" from the system table only, or just "0xXXXXXXXX" without one.
pub fn short(hr: windows::core::HRESULT) -> String {
    let m = hr.message();
    let m = m.trim_end();
    if m.is_empty() {
        format!("0x{:08X}", hr.0 as u32)
    } else {
        format!("0x{:08X} ({m})", hr.0 as u32)
    }
}
