//! The signing key of the development certificate, encrypted with DPAPI.
//!
//! `CryptProtectData` in the current user's scope (Windows 2000 and later): only this Windows user
//! on this PC can decrypt the file. The key is `keys\<team>\key.dpapi`; it is decrypted in memory
//! when plume_core asks for it and never written back in clear. A plaintext `key.pem` left by an
//! earlier version (or by Impactor) is migrated once: encrypted, then deleted.

use plume_core::KeyStore;
use std::path::{Path, PathBuf};

/// Encrypts and decrypts a blob for the current user. The real one is DPAPI; tests use a stand-in.
pub trait Protect: Send + Sync {
    fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String>;
    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String>;
}

/// DPAPI in the current user's scope, with a purpose string as the extra entropy so a blob made
/// for one file cannot be decrypted as another.
#[cfg(windows)]
pub struct Dpapi {
    entropy: &'static [u8],
}

#[cfg(windows)]
impl Dpapi {
    /// The signing key (`keys\<team>\key.dpapi`).
    pub const SIGNING_KEY: Dpapi = Dpapi { entropy: b"Tetherly sideload signing key" };
    /// The saved Apple ID session (`account.dpapi`).
    pub const SESSION: Dpapi = Dpapi { entropy: b"Tetherly sideload Apple ID session" };
    /// An anisette server's registration (`anisette\<tag>\registration.dpapi`).
    pub const ANISETTE: Dpapi = Dpapi { entropy: b"Tetherly sideload anisette registration" };
}

#[cfg(windows)]
impl Protect for Dpapi {
    fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let entropy = CRYPT_INTEGER_BLOB { cbData: self.entropy.len() as u32, pbData: self.entropy.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: both blobs point at live buffers for the call; on success `out` is a LocalAlloc'd
        // buffer that is copied and freed below. Flags 0: current user scope.
        unsafe {
            CryptProtectData(&input, None, Some(&entropy), None, None, 0, &mut out).map_err(|e| format!("DPAPI encrypt failed: {e}"))?;
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
            Ok(v)
        }
    }

    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let entropy = CRYPT_INTEGER_BLOB { cbData: self.entropy.len() as u32, pbData: self.entropy.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        unsafe {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, 0, &mut out).map_err(|e| format!("DPAPI decrypt failed: {e}"))?;
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
            Ok(v)
        }
    }
}

pub struct DpapiKeyStore {
    /// `<data>\keys`
    dir: PathBuf,
    crypto: Box<dyn Protect>,
}

impl DpapiKeyStore {
    pub fn new(data_dir: &Path, crypto: Box<dyn Protect>) -> DpapiKeyStore {
        DpapiKeyStore { dir: data_dir.join("keys"), crypto }
    }

    #[cfg(windows)]
    pub fn system(data_dir: &Path) -> DpapiKeyStore {
        DpapiKeyStore::new(data_dir, Box::new(Dpapi::SIGNING_KEY))
    }

    fn files(&self, team: &str) -> (PathBuf, PathBuf) {
        // team ids are 10 characters of A-Z and 0-9; anything else must not climb out of the folder
        let safe: String = team.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let d = self.dir.join(safe);
        (d.join("key.dpapi"), d.join("key.pem"))
    }
}

impl KeyStore for DpapiKeyStore {
    fn load(&self, team: &str) -> Option<String> {
        let (enc, plain) = self.files(team);
        if let Ok(blob) = std::fs::read(&enc) {
            return self.crypto.unprotect(&blob).ok().and_then(|b| String::from_utf8(b).ok());
        }
        // migrate a plaintext key once: encrypt, check it reads back, then remove the clear file
        let pem = std::fs::read_to_string(&plain).ok()?;
        let blob = self.crypto.protect(pem.as_bytes()).ok()?;
        std::fs::write(&enc, &blob).ok()?;
        if self.crypto.unprotect(&std::fs::read(&enc).ok()?).ok()? == pem.as_bytes() {
            let _ = std::fs::remove_file(&plain);
        }
        Some(pem)
    }

    fn save(&self, team: &str, pem: &str) -> std::io::Result<()> {
        let (enc, plain) = self.files(team);
        if let Some(p) = enc.parent() {
            std::fs::create_dir_all(p)?;
        }
        let blob = self.crypto.protect(pem.as_bytes()).map_err(std::io::Error::other)?;
        std::fs::write(&enc, blob)?;
        let _ = std::fs::remove_file(plain);
        Ok(())
    }
}

/// Stand-ins for DPAPI so the file handling is tested anywhere.
#[cfg(test)]
pub(crate) mod test_crypto {
    use super::Protect;

    /// Reversible, and the clear text is not in its output.
    pub struct Xor;
    impl Protect for Xor {
        fn protect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
            Ok(d.iter().map(|b| b ^ 0x5a).collect())
        }
        fn unprotect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
            self.protect(d)
        }
    }

    /// Writes the clear bytes, so a test can read exactly what would be encrypted.
    pub struct Clear;
    impl Protect for Clear {
        fn protect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
            Ok(d.to_vec())
        }
        fn unprotect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
            Ok(d.to_vec())
        }
    }

    /// Like DPAPI under another Windows user: nothing decrypts.
    pub struct Broken;
    impl Protect for Broken {
        fn protect(&self, d: &[u8]) -> Result<Vec<u8>, String> {
            Ok(d.to_vec())
        }
        fn unprotect(&self, _d: &[u8]) -> Result<Vec<u8>, String> {
            Err("DPAPI decrypt failed".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::test_crypto::Xor;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sideload-keystore-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    const PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEF\n-----END PRIVATE KEY-----\n";

    #[test]
    fn save_writes_only_the_encrypted_file() {
        let d = dir("save");
        let k = DpapiKeyStore::new(&d, Box::new(Xor));
        k.save("ABCDE12345", PEM).unwrap();
        let raw = std::fs::read(d.join("keys/ABCDE12345/key.dpapi")).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("PRIVATE KEY"));
        assert!(!d.join("keys/ABCDE12345/key.pem").exists());
        assert_eq!(k.load("ABCDE12345").unwrap(), PEM);
        assert!(k.load("OTHER00000").is_none());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_plaintext_key_is_migrated_once_and_removed() {
        let d = dir("migrate");
        let t = d.join("keys/ABCDE12345");
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(t.join("key.pem"), PEM).unwrap();
        let k = DpapiKeyStore::new(&d, Box::new(Xor));
        assert_eq!(k.load("ABCDE12345").unwrap(), PEM);
        assert!(!t.join("key.pem").exists(), "the clear key must be gone");
        assert!(t.join("key.dpapi").exists());
        assert_eq!(k.load("ABCDE12345").unwrap(), PEM);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_team_id_cannot_leave_the_keys_folder() {
        let d = dir("path");
        let k = DpapiKeyStore::new(&d, Box::new(Xor));
        k.save("..\\..\\evil", PEM).unwrap();
        assert!(d.join("keys/evil/key.dpapi").exists());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn real_dpapi_round_trip_and_the_blob_is_not_the_key() {
        let d = dir("dpapi");
        let k = DpapiKeyStore::system(&d);
        k.save("ABCDE12345", PEM).unwrap();
        let raw = std::fs::read(d.join("keys/ABCDE12345/key.dpapi")).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("PRIVATE KEY"));
        assert_eq!(k.load("ABCDE12345").unwrap(), PEM);
        std::fs::remove_dir_all(d).unwrap();
    }
}
