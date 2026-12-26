//! Start at sign-in: a Run value that starts this exe with `--background` (tray only, no window).
//! The same value name and layout as earlier releases wrote (compatible with earlier releases), so
//! an upgrade keeps the user's choice, including a turn-off from Task Manager's Startup apps page (StartupApproved).
//!
//! Main's Settings dialog calls these off the UI thread (registry calls are quick but still I/O).

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_BINARY, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegGetValueW,
    RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

const RUN: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The product name, the value name earlier releases used (and the installer's shortcuts and its
/// uninstall step, which deletes this value).
const NAME: &str = "Tetherly";
/// Task Manager's "enabled" record.
const APPROVED_ON: [u8; 12] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// Whether Tetherly starts at sign-in: registered and not turned off in Task Manager.
pub fn is_enabled() -> Result<bool, String> {
    let registered = get_string(HKEY_CURRENT_USER, RUN, NAME)?.is_some() || get_string(HKEY_LOCAL_MACHINE, RUN, NAME)?.is_some();
    if !registered {
        return Ok(false);
    }
    Ok(approved(HKEY_CURRENT_USER)? && approved(HKEY_LOCAL_MACHINE)?)
}

/// Registers this exe for the current user (no admin), and clears a Task Manager turn-off.
pub fn enable() -> Result<(), String> {
    // the Run key is shared: a side-by-side test copy (TETHERLY_INSTANCE) never changes it
    if tetherly_windows::instance::active() {
        return Err("TETHERLY_INSTANCE is set (test copy): start at sign-in is not changed".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let cmd = command_line(&exe.to_string_lossy());
    set_value(HKEY_CURRENT_USER, RUN, NAME, REG_SZ, &wide_bytes(&cmd), true).map_err(err)?;
    // only when Task Manager keeps a record already: it makes the key on first use
    match set_value(HKEY_CURRENT_USER, APPROVED, NAME, REG_BINARY, &APPROVED_ON, false) {
        Ok(()) => Ok(()),
        Err(e) if e == ERROR_FILE_NOT_FOUND => Ok(()),
        Err(e) => Err(err(e)),
    }
}

/// Removes the value for the current user, and for the machine where this user may.
pub fn disable() -> Result<(), String> {
    // the Run key is shared: a side-by-side test copy (TETHERLY_INSTANCE) never changes it
    if tetherly_windows::instance::active() {
        return Err("TETHERLY_INSTANCE is set (test copy): start at sign-in is not changed".into());
    }
    // a machine-wide value needs admin: no UAC here, so a refusal is not an error
    let _ = delete_value(HKEY_LOCAL_MACHINE, RUN, NAME);
    delete_value(HKEY_CURRENT_USER, RUN, NAME)
}

fn command_line(exe: &str) -> String {
    format!("\"{exe}\" --background")
}

fn approved(root: HKEY) -> Result<bool, String> {
    let Some(v) = get_binary(root, APPROVED, NAME)? else { return Ok(true) };
    // Task Manager writes a non-zero time in the last 8 bytes when the user turns it off
    Ok(v.len() < 8 || v.iter().rev().take(8).all(|b| *b == 0))
}

fn wide_bytes(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

fn err(e: WIN32_ERROR) -> String {
    windows::core::Error::from(e.to_hresult()).message()
}

fn get_raw(root: HKEY, key: &str, name: &str, flags: windows::Win32::System::Registry::REG_ROUTINE_FLAGS) -> Result<Option<Vec<u8>>, String> {
    let (k, n) = (HSTRING::from(key), HSTRING::from(name));
    let mut len = 0u32;
    let r = unsafe { RegGetValueW(root, &k, &n, flags, None, None, Some(&mut len)) };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if r.is_err() {
        return Err(err(r));
    }
    let mut buf = vec![0u8; len as usize];
    let mut ty = REG_VALUE_TYPE::default();
    let r = unsafe { RegGetValueW(root, &k, &n, flags, Some(&mut ty), Some(buf.as_mut_ptr().cast()), Some(&mut len)) };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if r.is_err() {
        return Err(err(r));
    }
    buf.truncate(len as usize);
    Ok(Some(buf))
}

fn get_string(root: HKEY, key: &str, name: &str) -> Result<Option<String>, String> {
    Ok(get_raw(root, key, name, RRF_RT_REG_SZ)?.map(|b| {
        let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
        String::from_utf16_lossy(&w)
    }))
}

fn get_binary(root: HKEY, key: &str, name: &str) -> Result<Option<Vec<u8>>, String> {
    get_raw(root, key, name, RRF_RT_REG_BINARY)
}

fn set_value(root: HKEY, key: &str, name: &str, ty: REG_VALUE_TYPE, data: &[u8], create: bool) -> Result<(), WIN32_ERROR> {
    let k = HSTRING::from(key);
    let mut h = HKEY::default();
    let r = unsafe {
        if create {
            RegCreateKeyExW(root, &k, None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut h, None)
        } else {
            RegOpenKeyExW(root, &k, None, KEY_SET_VALUE, &mut h)
        }
    };
    if r.is_err() {
        return Err(r);
    }
    let r = unsafe { RegSetValueExW(h, &HSTRING::from(name), None, ty, Some(data)) };
    unsafe {
        let _ = RegCloseKey(h);
    }
    if r.is_err() { Err(r) } else { Ok(()) }
}

fn delete_value(root: HKEY, key: &str, name: &str) -> Result<(), String> {
    let r = unsafe { RegDeleteKeyValueW(root, &HSTRING::from(key), &HSTRING::from(name)) };
    if r.is_ok() || r == ERROR_FILE_NOT_FOUND { Ok(()) } else { Err(err(r)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_the_path() {
        assert_eq!(command_line(r"C:\Program Files\Tetherly\tetherly.exe"), r#""C:\Program Files\Tetherly\tetherly.exe" --background"#);
    }

    #[test]
    fn wide_bytes_end_in_a_nul() {
        assert_eq!(wide_bytes("a"), vec![b'a', 0, 0, 0]);
    }
}
