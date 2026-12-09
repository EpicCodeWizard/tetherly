//! AppUserModelID registration under `HKCU\Software\Classes\AppUserModelId`.
//! Windows has no per-toast header override, so each app gets its own AUMID.

use crate::error::AppResult;
use crate::win::preflight::Check;
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

/// The generic helpers are shared with the media flyout identity.
pub use media_windows::registry::{read_aumid_value, register_aumid_full, wide};

fn subkey_path() -> String {
    format!("Software\\Classes\\AppUserModelId\\{}", super::AUMID)
}

pub fn register_aumid() -> AppResult<()> {
    register_aumid_full(
        super::AUMID,
        super::AUMID_DISPLAY_NAME,
        generic_icon().as_deref(),
    )
}

/// `generic-icon.png` next to `app-names.json`, rewritten from the built-in copy when stale.
pub fn generic_icon() -> Option<String> {
    const PNG: &[u8] = include_bytes!("../../assets/generic-icon.png");
    let path = crate::app_names::default_path()?.with_file_name("generic-icon.png");
    let current = std::fs::read(&path).is_ok_and(|have| have == PNG);
    if !current {
        std::fs::create_dir_all(path.parent()?).ok()?;
        // write then rename: the shell may read the icon as soon as it exists
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, PNG).ok()?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            if !path.is_file() {
                return None;
            }
        }
    }
    Some(path.to_string_lossy().into_owned())
}

pub fn is_aumid_registered() -> bool {
    let subkey = wide(&subkey_path());
    let value_name = wide("DisplayName");
    let mut size: u32 = 0;
    // SAFETY: size-only registry query with a null data pointer.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size as *mut u32),
        )
    };
    status == ERROR_SUCCESS
}

/// The launch check for the generic toast identity; `preflight::run` runs it last.
pub fn check_toast_registration() -> Check {
    if let Err(e) = register_aumid() {
        return Check::fail(
            "Toast registration",
            &format!("could not register toast AUMID under HKCU: {e}"),
        );
    }
    if is_aumid_registered() {
        Check::pass(
            "Toast registration",
            Some(format!("AUMID {}", crate::win::AUMID)),
        )
    } else {
        Check::fail(
            "Toast registration",
            "toast AUMID registration did not take effect",
        )
    }
}

#[allow(dead_code)]
pub fn unregister_aumid() -> AppResult<()> {
    use windows::Win32::System::Registry::RegDeleteKeyW;
    let subkey = wide(&subkey_path());
    // SAFETY: deletes the leaf key; ignores "not found".
    let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr())) };
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn generic_icon_is_a_png_on_disk() {
        let Some(p) = super::generic_icon() else {
            return; // no LOCALAPPDATA in this environment
        };
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[1..4], b"PNG", "{p}");
        assert_eq!(super::generic_icon().as_deref(), Some(p.as_str()));
    }
}
