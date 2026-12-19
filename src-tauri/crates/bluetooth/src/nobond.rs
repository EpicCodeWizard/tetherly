//! Reading "the iPhone forgot this PC" out of Bluetooth errors. Windows still holds the bond, so
//! it encrypts with the old key; the phone has none and answers Insufficient Authentication or
//! Insufficient Encryption. Insufficient Authorization and plain access denied are left out: iOS
//! answers those when notification sharing is off, with the bond in place.

/// Put in an error's text when the phone's answer says it has no bond with this PC.
pub const MARK: &str = "no bond on the phone";

/// ATT Insufficient Authentication (0x05) or Insufficient Encryption (0x0F).
pub fn att_code(code: u8) -> bool {
    matches!(code, 0x05 | 0x0F)
}

/// E_BLUETOOTH_ATT_INSUFFICIENT_AUTHENTICATION or E_BLUETOOTH_ATT_INSUFFICIENT_ENCRYPTION.
pub fn hresult(code: u32) -> bool {
    matches!(code, 0x8065_0005 | 0x8065_000F)
}

/// An error's text says the phone has no bond with this PC.
pub fn in_detail(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains(MARK) || d.contains("0x80650005") || d.contains("0x8065000f") || d.contains("insufficient authentication") || d.contains("insufficient encryption")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_authentication_and_encryption_mean_no_bond() {
        assert!(att_code(0x05) && att_code(0x0F));
        // insufficient authorization: notification sharing off, the bond is fine
        assert!(!att_code(0x08) && !att_code(0x03) && !att_code(0x00));
        assert!(hresult(0x8065_0005) && hresult(0x8065_000F));
        assert!(!hresult(0x8065_0008) && !hresult(0x8007_0005));
    }

    #[test]
    fn details_from_the_ancs_errors() {
        assert!(in_detail(&format!("security error: insufficient encryption enabling notifications ({MARK})")));
        assert!(in_detail("security error: The attribute requires authentication (0x80650005)"));
        assert!(in_detail("security error: x (0x8065000F)"));
        assert!(!in_detail("ATT access denied enabling notifications (security error)"));
        assert!(!in_detail("security error: x (0x80650008)"));
        assert!(!in_detail("failed to enable notifications (status Unreachable)"));
    }
}
