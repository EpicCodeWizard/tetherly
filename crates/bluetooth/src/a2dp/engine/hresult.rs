//! Friendly text for well-known Windows HRESULTs, keyed on the raw `i32` so it needs no WinRT.

pub const E_ELEMENT_NOT_FOUND: i32 = 0x8007_0490u32 as i32;
pub const E_DEVICE_NOT_CONNECTED: i32 = 0x8007_048Fu32 as i32;
pub const E_ACCESS_DENIED: i32 = 0x8007_0005u32 as i32;
pub const E_DEVICE_NOT_READY: i32 = 0x8007_10DFu32 as i32;

pub fn friendly(hresult: i32) -> Option<&'static str> {
    match hresult {
        E_ELEMENT_NOT_FOUND => {
            Some("device id is stale — re-run `devices` to re-enumerate")
        }
        E_DEVICE_NOT_CONNECTED => {
            Some("device is not connected — connect this PC from the phone's Bluetooth menu first")
        }
        E_ACCESS_DENIED => Some(
            "access denied — check the Bluetooth privacy page, or run from an interactive session (see README troubleshooting)",
        ),
        E_DEVICE_NOT_READY => {
            Some("device not ready — the radio may be off or the device is busy")
        }
        _ => None,
    }
}

/// Friendly text if known, else the OS message, else just the hex code.
pub fn describe(hresult: i32, os_message: &str) -> String {
    let hex = format!("0x{:08X}", hresult as u32);
    match friendly(hresult) {
        Some(f) => format!("{hex}: {f}"),
        None if !os_message.is_empty() => format!("{hex}: {os_message}"),
        None => hex,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_codes_get_friendly_text() {
        assert!(friendly(E_ELEMENT_NOT_FOUND).unwrap().contains("stale"));
        assert!(friendly(E_DEVICE_NOT_CONNECTED)
            .unwrap()
            .contains("not connected"));
        assert!(friendly(E_ACCESS_DENIED).unwrap().contains("access denied"));
        assert!(friendly(E_DEVICE_NOT_READY).unwrap().contains("not ready"));
    }

    #[test]
    fn unknown_code_is_none_and_describe_falls_back_to_hex() {
        assert!(friendly(0x0000_0001).is_none());
        assert_eq!(describe(0x0000_0001, ""), "0x00000001");
        assert_eq!(
            describe(0x0000_0001, "some os text"),
            "0x00000001: some os text"
        );
    }

    #[test]
    fn describe_prefers_friendly_over_os_message() {
        let d = describe(E_ACCESS_DENIED, "raw winrt text");
        assert!(d.starts_with("0x80070005: "));
        assert!(d.contains("access denied"));
        assert!(!d.contains("raw winrt text"));
    }
}
