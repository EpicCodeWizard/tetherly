//! Makes sure the WinFsp runtime is installed. If FspLoad fails, check the bundled
//! MSI's SHA256, install it through `MsiInstallProductW` (no msiexec off PATH), then retry.

use std::io::Read;

use sha2::{Digest, Sha256};

use crate::logf;
use crate::volume::{VolumeDll, exe_dir};

pub const BUNDLED_MSI_SHA256: &str = "073A70E00F77423E34BED98B86E600DEF93393BA5822204FAC57A29324DB9F7A";

pub fn default_msi_path() -> String {
    exe_dir().join("third_party\\winfsp\\winfsp-2.1.25156.msi").to_string_lossy().into_owned()
}

/// Uppercase hex.
pub fn sha256_file(path: &str) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().iter().map(|b| format!("{b:02X}")).collect())
}

pub fn ensure_winfsp_installed(dll: &VolumeDll, msi_path: &str, expected_sha256: &str) -> Result<(), String> {
    if dll.winfsp_load() {
        return Ok(());
    }
    let Some(computed) = sha256_file(msi_path) else {
        return Err(format!("WinFsp is not installed and the bundled installer was not found at {msi_path}"));
    };
    if !computed.eq_ignore_ascii_case(expected_sha256) {
        return Err("bundled WinFsp installer failed its integrity check; not running it".into());
    }
    logf!("WinFsp not found; installing the bundled runtime (one UAC prompt)");
    use windows::Win32::System::ApplicationInstallationAndServicing::{
        INSTALLUILEVEL_NONE, MsiInstallProductW, MsiSetInternalUI,
    };
    use windows::core::HSTRING;
    // SAFETY: plain Windows Installer calls with NUL-terminated strings that outlive them.
    let code = unsafe {
        MsiSetInternalUI(INSTALLUILEVEL_NONE, None);
        MsiInstallProductW(&HSTRING::from(msi_path), &HSTRING::from("ADDLOCAL=F.Core REBOOT=ReallySuppress"))
    };
    // 3010: success, reboot recommended
    if code != 0 && code != 3010 {
        return Err(format!("the WinFsp installer failed (Windows Installer error {code})"));
    }
    if !dll.winfsp_load() {
        return Err("WinFsp installed but its runtime could not be loaded; a reboot may be needed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundled_msi_hash_matches() {
        let p = concat!(env!("CARGO_MANIFEST_DIR"), "\\third_party\\winfsp\\winfsp-2.1.25156.msi");
        assert_eq!(super::sha256_file(p).as_deref(), Some(super::BUNDLED_MSI_SHA256));
    }
}
