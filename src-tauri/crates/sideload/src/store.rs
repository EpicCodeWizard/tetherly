//! Where the Apple ID sessions are kept.
//!
//! The password is never stored. What Impactor needs to talk to Apple again is the developer
//! session: the account's `adsid` and the `com.apple.gs.xcode.auth` token. They go into Windows
//! Credential Manager (generic credentials, encrypted with the user's DPAPI key, readable only by
//! this Windows user), under the target `Tetherly/sideload/<apple id>`. A credential holds at most
//! 2560 bytes, so a longer secret is split over `Tetherly/sideload/<apple id>#0`, `#1`, ...
//!
//! `accounts.json` next to the other state lists the Apple IDs (no tokens) so `account_list` needs
//! no secrets.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// Secret storage. The real one is Credential Manager; tests use [`MemoryStore`].
pub trait SecretStore: Send + Sync {
    fn put(&self, key: &str, secret: &[u8]) -> Result<(), String>;
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn delete(&self, key: &str) -> Result<(), String>;
}

#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<String, Vec<u8>>>);

impl MemoryStore {
    pub fn keys(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect()
    }
}

impl SecretStore for MemoryStore {
    fn put(&self, key: &str, secret: &[u8]) -> Result<(), String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_string(), secret.to_vec());
        Ok(())
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(self.0.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned())
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        Ok(())
    }
}

/// Windows Credential Manager, through `CredWriteW`, `CredReadW` and `CredDeleteW` (advapi32,
/// Windows XP and later).
#[cfg(windows)]
pub struct CredentialStore;

#[cfg(windows)]
mod cred {
    use super::*;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    /// Under the 2560 byte limit of a credential blob.
    const CHUNK: usize = 2000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn target(key: &str) -> String {
        format!("Tetherly/sideload/{key}")
    }

    fn write_one(name: &str, user: &str, blob: &[u8]) -> Result<(), String> {
        let mut t = wide(name);
        let mut u = wide(user);
        let mut data = blob.to_vec();
        let c = CREDENTIALW {
            Flags: CRED_FLAGS(0),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(t.as_mut_ptr()),
            CredentialBlobSize: data.len() as u32,
            CredentialBlob: data.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(u.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: `c` points at buffers that live until the call returns; Windows copies them.
        unsafe { CredWriteW(&c, 0) }.map_err(|e| format!("Credential Manager write failed: {e}"))
    }

    fn read_one(name: &str) -> Result<Option<Vec<u8>>, String> {
        let t = wide(name);
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `t` is a NUL terminated wide string; on success `p` is a credential Windows owns
        // until CredFree.
        match unsafe { CredReadW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None, &mut p) } {
            Ok(()) => {
                // SAFETY: CredReadW returned a valid credential; the blob is `CredentialBlobSize` bytes.
                let out = unsafe {
                    let c = &*p;
                    let v = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
                        Vec::new()
                    } else {
                        std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
                    };
                    CredFree(p as *const _);
                    v
                };
                Ok(Some(out))
            }
            // ERROR_NOT_FOUND
            Err(e) if e.code().0 as u32 == 0x8007_0490 => Ok(None),
            Err(e) => Err(format!("Credential Manager read failed: {e}")),
        }
    }

    fn delete_one(name: &str) {
        let t = wide(name);
        // SAFETY: NUL terminated wide string. A missing credential is not an error here.
        let _ = unsafe { CredDeleteW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None) };
    }

    impl SecretStore for CredentialStore {
        fn put(&self, key: &str, secret: &[u8]) -> Result<(), String> {
            let base = target(key);
            self.delete(key)?;
            let chunks: Vec<&[u8]> = secret.chunks(CHUNK).collect();
            for (i, c) in chunks.iter().enumerate() {
                write_one(&format!("{base}#{i}"), key, c)?;
            }
            write_one(&base, key, format!("chunks={}", chunks.len()).as_bytes())
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
            let base = target(key);
            let Some(head) = read_one(&base)? else { return Ok(None) };
            let n: usize = String::from_utf8_lossy(&head).strip_prefix("chunks=").and_then(|v| v.parse().ok()).ok_or("the stored session is damaged")?;
            let mut out = Vec::new();
            for i in 0..n {
                out.extend(read_one(&format!("{base}#{i}"))?.ok_or("the stored session is incomplete")?);
            }
            Ok(Some(out))
        }

        fn delete(&self, key: &str) -> Result<(), String> {
            let base = target(key);
            let n = read_one(&base)
                .ok()
                .flatten()
                .and_then(|h| String::from_utf8_lossy(&h).strip_prefix("chunks=").and_then(|v| v.parse::<usize>().ok()))
                .unwrap_or(0);
            for i in 0..n.max(4) {
                delete_one(&format!("{base}#{i}"));
            }
            delete_one(&base);
            Ok(())
        }
    }
}

/// What lets the PC talk to Apple as the account again. No password.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionTokens {
    pub apple_id: String,
    pub adsid: String,
    pub xcode_gs_token: String,
    pub team_id: String,
    pub team_name: String,
    pub first_name: String,
}

impl std::fmt::Debug for SessionTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionTokens").field("apple_id", &self.apple_id).field("team_id", &self.team_id).finish_non_exhaustive()
    }
}

/// One line of `account_list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub apple_id: String,
    pub first_name: String,
    pub team_id: String,
    pub team_name: String,
    /// RFC 3339.
    pub signed_in_at: String,
    /// The session is in Credential Manager (false: sign in again).
    pub has_session: bool,
}

/// The key of an Apple ID: case does not matter to Apple.
pub fn key_of(apple_id: &str) -> String {
    apple_id.trim().to_lowercase()
}

pub fn save_session(store: &dyn SecretStore, index: &Path, t: &SessionTokens) -> Result<(), String> {
    let key = key_of(&t.apple_id);
    store.put(&key, &serde_json::to_vec(t).map_err(|e| e.to_string())?)?;
    let mut list: Vec<AccountSummary> = read_index(index);
    list.retain(|a| key_of(&a.apple_id) != key);
    list.push(AccountSummary {
        apple_id: key,
        first_name: t.first_name.clone(),
        team_id: t.team_id.clone(),
        team_name: t.team_name.clone(),
        signed_in_at: chrono::Utc::now().to_rfc3339(),
        has_session: true,
    });
    write_index(index, &list)
}

pub fn load_session(store: &dyn SecretStore, apple_id: &str) -> Result<Option<SessionTokens>, String> {
    match store.get(&key_of(apple_id))? {
        None => Ok(None),
        Some(b) => serde_json::from_slice(&b).map(Some).map_err(|e| format!("the stored session is damaged: {e}")),
    }
}

pub fn remove_session(store: &dyn SecretStore, index: &Path, apple_id: &str) -> Result<bool, String> {
    let key = key_of(apple_id);
    let had = store.get(&key)?.is_some();
    store.delete(&key)?;
    let mut list = read_index(index);
    let before = list.len();
    list.retain(|a| key_of(&a.apple_id) != key);
    let had_row = list.len() != before;
    write_index(index, &list)?;
    Ok(had || had_row)
}

pub fn list_accounts(store: &dyn SecretStore, index: &Path) -> Vec<AccountSummary> {
    let mut list = read_index(index);
    for a in &mut list {
        a.has_session = store.get(&key_of(&a.apple_id)).ok().flatten().is_some();
    }
    list.sort_by(|a, b| a.apple_id.cmp(&b.apple_id));
    list
}

fn read_index(path: &Path) -> Vec<AccountSummary> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_index(path: &Path, list: &[AccountSummary]) -> Result<(), String> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let tmp = path.with_extension("json.part");
    std::fs::write(&tmp, serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(id: &str) -> SessionTokens {
        SessionTokens {
            apple_id: id.into(),
            adsid: "000123-45-6789".into(),
            xcode_gs_token: "tok-abc".into(),
            team_id: "ABCDE12345".into(),
            team_name: "Sam (Personal Team)".into(),
            first_name: "Sam".into(),
        }
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("sideload-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn save_load_list_remove_round_trip_keyed_by_lowercase_apple_id() {
        let d = temp("rt");
        let store = MemoryStore::default();
        let idx = d.join("accounts.json");
        save_session(&store, &idx, &tokens("Sam@Example.com")).unwrap();
        assert_eq!(store.keys(), vec!["sam@example.com"]);
        assert_eq!(load_session(&store, "SAM@example.com").unwrap().unwrap().team_id, "ABCDE12345");
        let list = list_accounts(&store, &idx);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].apple_id, "sam@example.com");
        assert!(list[0].has_session);
        assert!(remove_session(&store, &idx, "sam@example.com").unwrap());
        assert!(list_accounts(&store, &idx).is_empty());
        assert!(load_session(&store, "sam@example.com").unwrap().is_none());
        assert!(!remove_session(&store, &idx, "sam@example.com").unwrap());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn signing_in_again_replaces_the_row() {
        let d = temp("again");
        let store = MemoryStore::default();
        let idx = d.join("accounts.json");
        save_session(&store, &idx, &tokens("a@b.c")).unwrap();
        let mut t = tokens("A@B.C");
        t.team_id = "ZZZZZ99999".into();
        save_session(&store, &idx, &t).unwrap();
        let list = list_accounts(&store, &idx);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].team_id, "ZZZZZ99999");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_index_file_never_holds_tokens_or_the_password() {
        let d = temp("index");
        let store = MemoryStore::default();
        let idx = d.join("accounts.json");
        save_session(&store, &idx, &tokens("a@b.c")).unwrap();
        let text = std::fs::read_to_string(&idx).unwrap();
        assert!(!text.contains("tok-abc") && !text.contains("000123-45-6789") && !text.to_lowercase().contains("password"), "{text}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_missing_secret_shows_as_no_session() {
        let d = temp("nosession");
        let store = MemoryStore::default();
        let idx = d.join("accounts.json");
        save_session(&store, &idx, &tokens("a@b.c")).unwrap();
        store.delete("a@b.c").unwrap();
        assert!(!list_accounts(&store, &idx)[0].has_session);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn debug_output_hides_the_tokens() {
        let s = format!("{:?}", tokens("a@b.c"));
        assert!(!s.contains("tok-abc") && !s.contains("000123"));
    }

    /// Real Credential Manager round trip with a long secret (needs a Windows user session; the
    /// entry is removed at the end).
    #[cfg(windows)]
    #[test]
    fn credential_manager_round_trip_with_chunking() {
        let s = CredentialStore;
        let key = format!("selftest-{}", std::process::id());
        let secret: Vec<u8> = (0..5300u32).map(|i| (i % 251) as u8).collect();
        s.put(&key, &secret).unwrap();
        assert_eq!(s.get(&key).unwrap().unwrap(), secret);
        s.put(&key, b"short").unwrap();
        assert_eq!(s.get(&key).unwrap().unwrap(), b"short");
        s.delete(&key).unwrap();
        assert!(s.get(&key).unwrap().is_none());
    }
}
