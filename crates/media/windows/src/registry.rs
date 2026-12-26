//! AppUserModelID registration under `HKCU\Software\Classes\AppUserModelId`,
//! shared by the media flyout identity and the toast identities
//! (`notifications_windows::win::registry` re-exports it).

use bluetooth::ancs::error::{AppError, AppResult};
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_EXPAND_SZ, RRF_RT_REG_SZ,
};

/// The returned `Vec` must outlive any pointer taken from it.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `icon` is an absolute path. Values are `REG_EXPAND_SZ`: the shell ignores a
/// plain `REG_SZ` IconUri and leaves the header icon blank.
pub fn register_aumid_full(aumid: &str, display_name: &str, icon: Option<&str>) -> AppResult<()> {
    // HKCU is shared by every copy: a side-by-side test copy (TETHERLY_INSTANCE) leaves it alone
    // (its toasts may not show)
    if tetherly_windows::instance::active() {
        return Ok(());
    }
    set_expand_string(aumid, "DisplayName", display_name)?;
    if let Some(icon) = icon {
        let native = icon.replace('/', "\\");
        set_expand_string(aumid, "IconUri", &native)?;
    }
    Ok(())
}

fn set_expand_string(aumid: &str, value_name: &str, value: &str) -> AppResult<()> {
    let subkey = wide(&format!("Software\\Classes\\AppUserModelId\\{aumid}"));
    let name = wide(value_name);
    let data: Vec<u16> = wide(value);
    let data_bytes = data.len() * std::mem::size_of::<u16>();

    // SAFETY: pointers are valid for the duration of the call; buffers are
    // NUL-terminated UTF-16 as the registry string types require.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name.as_ptr()),
            REG_EXPAND_SZ.0,
            Some(data.as_ptr() as *const core::ffi::c_void),
            data_bytes as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(AppError::Windows(format!(
            "failed to set AUMID {value_name} (RegSetKeyValueW error {})",
            status.0
        )))
    }
}

/// As stored (not expanded); `None` when absent.
pub fn read_aumid_value(aumid: &str, value_name: &str) -> Option<String> {
    use windows::Win32::System::Registry::{RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ};
    let subkey = wide(&format!("Software\\Classes\\AppUserModelId\\{aumid}"));
    let name = wide(value_name);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut size: u32 = 0;
    // SAFETY: size query with no data buffer, then a read into a buffer of
    // the size returned; both strings are NUL-terminated UTF-16.
    unsafe {
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name.as_ptr()),
            flags,
            None,
            None,
            Some(&mut size),
        );
        if status != ERROR_SUCCESS || size < 2 {
            return None;
        }
        let mut buf = vec![0u16; size as usize / 2 + 1];
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(name.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_aumid_reads_as_none() {
        assert_eq!(
            super::read_aumid_value("AncsBridge.Test.DoesNotExist.7f3a", "DisplayName"),
            None
        );
    }
}
