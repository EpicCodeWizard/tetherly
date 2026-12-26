//! Where the Apple ID sign-in is kept: `%LOCALAPPDATA%\Tetherly\sideload\account.dpapi`,
//! encrypted with DPAPI for the current Windows user (see `keystore::Dpapi::SESSION`), and in
//! memory while tetherly.exe runs.
//!
//! The password and 2FA codes are never kept. Per Apple ID: the email, team, first name and
//! Apple's session, i.e. GrandSlam `adsid`, `GsIdmsToken`, `sk` and `c` (enough to renew the Xcode
//! token without the password) plus the current `com.apple.gs.xcode.auth` token and its expiry.
//! [`SessionStore::drop_session`] deletes a session Apple refused and keeps the email for the
//! sign-in form; signing out deletes the whole entry. [`purge_legacy`] removes the plaintext data
//! earlier builds stored.

use crate::config::Paths;
use crate::keystore::Protect;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// What lets the PC talk to Apple as the account again. No password.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionTokens {
    pub apple_id: String,
    pub adsid: String,
    /// `com.apple.gs.xcode.auth`, the token the developer services take.
    pub xcode_gs_token: String,
    /// When Apple said the Xcode token runs out, Unix milliseconds. 0: not known.
    pub xcode_expires_ms: i64,
    /// GrandSlam's `GsIdmsToken`, with `sk` and `c` from the same sign-in: what renews the Xcode
    /// token without the password.
    pub gs_idms_token: String,
    pub sk: Vec<u8>,
    pub c: Vec<u8>,
    pub team_id: String,
    pub team_name: String,
    pub first_name: String,
}

impl SessionTokens {
    /// The saved GrandSlam session is there, so the Xcode token can be renewed.
    pub fn renewable(&self) -> bool {
        !self.adsid.is_empty() && !self.gs_idms_token.is_empty() && !self.sk.is_empty() && !self.c.is_empty()
    }

    /// The Xcode token has run out (or will within a minute). An unknown expiry is not expired:
    /// Apple's answer decides.
    pub fn xcode_expired(&self, now_ms: i64) -> bool {
        self.xcode_expires_ms > 0 && now_ms >= self.xcode_expires_ms - 60_000
    }
}

impl std::fmt::Debug for SessionTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionTokens").field("team_id", &self.team_id).finish_non_exhaustive()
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
    /// A saved session to install with. False: Apple ended it; only the email is left, for the
    /// sign-in form.
    pub has_session: bool,
}

/// The key of an Apple ID: case does not matter to Apple.
pub fn key_of(apple_id: &str) -> String {
    apple_id.trim().to_lowercase()
}

/// One saved Apple ID.
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    apple_id: String,
    first_name: String,
    team_id: String,
    team_name: String,
    signed_in_at: String,
    session: Option<SessionTokens>,
}

impl Entry {
    fn summary(&self) -> AccountSummary {
        AccountSummary {
            apple_id: self.apple_id.clone(),
            first_name: self.first_name.clone(),
            team_id: self.team_id.clone(),
            team_name: self.team_name.clone(),
            signed_in_at: self.signed_in_at.clone(),
            has_session: self.session.is_some(),
        }
    }
}

/// The file's contents, before encryption.
#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    accounts: Vec<Entry>,
}

struct Disk {
    path: PathBuf,
    crypto: Box<dyn Protect>,
}

/// The saved Apple IDs, keyed by [`key_of`]. [`SessionStore::default`] keeps them in memory only.
#[derive(Default)]
pub struct SessionStore {
    map: Mutex<HashMap<String, Entry>>,
    disk: Option<Disk>,
    /// The last failure to write the file, for the caller's log.
    disk_error: Mutex<Option<String>>,
}

impl SessionStore {
    /// Reads `path` (a missing or unreadable file is no saved account) and writes every change back.
    pub fn persistent(path: PathBuf, crypto: Box<dyn Protect>) -> SessionStore {
        let map = std::fs::read(&path)
            .ok()
            .and_then(|blob| crypto.unprotect(&blob).ok())
            .and_then(|clear| serde_json::from_slice::<Saved>(&clear).ok())
            .map(|f| f.accounts.into_iter().map(|e| (key_of(&e.apple_id), e)).collect())
            .unwrap_or_default();
        SessionStore { map: Mutex::new(map), disk: Some(Disk { path, crypto }), disk_error: Mutex::new(None) }
    }

    /// The real store: [`Paths::account`] under DPAPI.
    #[cfg(windows)]
    pub fn system(paths: &Paths) -> SessionStore {
        SessionStore::persistent(paths.account(), Box::new(crate::keystore::Dpapi::SESSION))
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The bytes that are encrypted into the file, sorted by Apple ID.
    fn serialize(map: &HashMap<String, Entry>) -> Vec<u8> {
        let mut accounts: Vec<Entry> = map.values().cloned().collect();
        accounts.sort_by(|a, b| a.apple_id.cmp(&b.apple_id));
        serde_json::to_vec(&Saved { version: 1, accounts }).unwrap_or_default()
    }

    /// Writes the map (under its lock) to the file; no account left removes the file.
    fn flush(&self, map: &HashMap<String, Entry>) {
        let Some(d) = &self.disk else { return };
        let r = if map.is_empty() {
            match std::fs::remove_file(&d.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            }
        } else {
            (|| {
                let blob = d.crypto.protect(&Self::serialize(map))?;
                if let Some(p) = d.path.parent() {
                    std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                }
                // a whole file or the old one, never half of one
                let tmp = d.path.with_extension("tmp");
                std::fs::write(&tmp, blob).map_err(|e| e.to_string())?;
                std::fs::rename(&tmp, &d.path).map_err(|e| e.to_string())
            })()
        };
        if let Err(e) = r {
            *self.disk_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("cannot save the Apple ID sign-in: {e}"));
        }
    }

    /// The last write failure, once.
    pub fn take_disk_error(&self) -> Option<String> {
        self.disk_error.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Keeps the session of a fresh sign-in (replacing one of the same Apple ID) and returns its
    /// summary.
    pub fn save(&self, t: &SessionTokens) -> AccountSummary {
        let key = key_of(&t.apple_id);
        let mut session = t.clone();
        session.apple_id = key.clone();
        let e = Entry {
            apple_id: key.clone(),
            first_name: t.first_name.clone(),
            team_id: t.team_id.clone(),
            team_name: t.team_name.clone(),
            signed_in_at: chrono::Utc::now().to_rfc3339(),
            session: Some(session),
        };
        let sum = e.summary();
        let mut m = self.map();
        m.insert(key, e);
        self.flush(&m);
        sum
    }

    /// Replaces the session of an Apple ID that is still saved (a renewed Xcode token).
    pub fn update_session(&self, t: &SessionTokens) {
        let mut m = self.map();
        if let Some(e) = m.get_mut(&key_of(&t.apple_id)) {
            let mut session = t.clone();
            session.apple_id = e.apple_id.clone();
            e.session = Some(session);
            self.flush(&m);
        }
    }

    /// The saved session of an Apple ID, if it still has one.
    pub fn load(&self, apple_id: &str) -> Option<SessionTokens> {
        self.map().get(&key_of(apple_id)).and_then(|e| e.session.clone())
    }

    /// The only Apple ID saved for this team, if there is one (a refresh, whose install record
    /// does not keep the Apple ID).
    pub fn for_team(&self, team_id: &str) -> Option<String> {
        let m = self.map();
        let mut hits = m.values().filter(|e| e.team_id == team_id);
        let first = hits.next().map(|e| e.apple_id.clone());
        // two Apple IDs on one team: the caller has to say which
        if hits.next().is_some() {
            return None;
        }
        first
    }

    /// Apple refused the session: deletes it and keeps the email, team and name. True when there
    /// was one.
    pub fn drop_session(&self, apple_id: &str) -> bool {
        let mut m = self.map();
        let had = m.get_mut(&key_of(apple_id)).and_then(|e| e.session.take()).is_some();
        if had {
            self.flush(&m);
        }
        had
    }

    /// Signs out: deletes everything saved of the Apple ID. True when there was something.
    pub fn remove(&self, apple_id: &str) -> bool {
        let mut m = self.map();
        let had = m.remove(&key_of(apple_id)).is_some();
        if had {
            self.flush(&m);
        }
        had
    }

    /// Every saved Apple ID; the ones with a session first, then by Apple ID.
    pub fn list(&self) -> Vec<AccountSummary> {
        let mut v: Vec<AccountSummary> = self.map().values().map(Entry::summary).collect();
        v.sort_by(|a, b| b.has_session.cmp(&a.has_session).then_with(|| a.apple_id.cmp(&b.apple_id)));
        v
    }
}

/// Earlier builds kept the Apple IDs in plaintext in `accounts.json`, the sessions in Credential Manager
/// (`Tetherly/sideload/<apple id>`, chunked as `#0`, `#1`, ...) and the Apple ID in each install
/// record. This removes all three: the credentials named in `accounts.json`, the file itself, and
/// the `account` field of `installs.json`. `delete_credential` gets each target name.
pub fn purge_legacy(paths: &Paths, delete_credential: &dyn Fn(&str)) {
    let index = paths.data.join("accounts.json");
    if let Ok(text) = std::fs::read_to_string(&index) {
        let ids: Vec<String> = serde_json::from_str::<Vec<serde_json::Value>>(text.trim_start_matches('\u{feff}'))
            .unwrap_or_default()
            .iter()
            .filter_map(|a| a.get("apple_id")?.as_str().map(key_of))
            .collect();
        for id in ids {
            let base = format!("Tetherly/sideload/{id}");
            for i in 0..16 {
                delete_credential(&format!("{base}#{i}"));
            }
            delete_credential(&base);
        }
        let _ = std::fs::remove_file(&index);
    }
    let installs = paths.installs();
    if std::fs::read_to_string(&installs).is_ok_and(|t| t.contains("\"account\"")) {
        // `account` is read but never written back
        let records = crate::records::load(&installs);
        let _ = crate::records::save(&installs, &records);
    }
}

/// [`purge_legacy`]'s credential delete: `CredDeleteW` on a generic credential (advapi32, Windows
/// XP and later). A missing credential is not an error.
#[cfg(windows)]
pub fn delete_credential(target: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};
    let t: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: a NUL terminated wide string that lives for the call.
    let _ = unsafe { CredDeleteW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::keystore::test_crypto::{Broken, Clear, Xor};

    fn tokens(id: &str) -> SessionTokens {
        SessionTokens {
            apple_id: id.into(),
            adsid: "000123-45-6789".into(),
            xcode_gs_token: "tok-abc".into(),
            xcode_expires_ms: 1_900_000_000_000,
            gs_idms_token: "idms-xyz".into(),
            sk: vec![7; 32],
            c: vec![9; 16],
            team_id: "ABCDE12345".into(),
            team_name: "Sam (Personal Team)".into(),
            first_name: "Sam".into(),
        }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sideload-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn save_load_list_remove_round_trip_keyed_by_lowercase_apple_id() {
        let s = SessionStore::default();
        let sum = s.save(&tokens("Sam@Example.com"));
        assert_eq!(sum.apple_id, "sam@example.com");
        assert!(sum.has_session);
        assert_eq!(s.load("SAM@example.com").unwrap().team_id, "ABCDE12345");
        let list = s.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].apple_id, "sam@example.com");
        assert!(s.remove("sam@example.com"));
        assert!(s.list().is_empty());
        assert!(s.load("sam@example.com").is_none());
        assert!(!s.remove("sam@example.com"));
    }

    #[test]
    fn signing_in_again_replaces_the_row() {
        let s = SessionStore::default();
        s.save(&tokens("a@b.c"));
        let mut t = tokens("A@B.C");
        t.team_id = "ZZZZZ99999".into();
        s.save(&t);
        let list = s.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].team_id, "ZZZZZ99999");
    }

    #[test]
    fn a_team_finds_its_only_session() {
        let s = SessionStore::default();
        assert!(s.for_team("ABCDE12345").is_none());
        s.save(&tokens("a@b.c"));
        assert_eq!(s.for_team("ABCDE12345").unwrap(), "a@b.c");
        assert!(s.for_team("OTHER00000").is_none());
        s.save(&tokens("d@e.f"));
        assert!(s.for_team("ABCDE12345").is_none(), "two Apple IDs on one team are ambiguous");
    }

    #[test]
    fn saved_accounts_survive_a_restart_and_sign_out_deletes_the_file() {
        let d = dir("persist");
        let file = d.join("account.dpapi");
        let s = SessionStore::persistent(file.clone(), Box::new(Xor));
        s.save(&tokens("Sam@Example.com"));
        assert!(file.exists());
        let raw = std::fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("sam@example.com") && !text.contains("tok-abc"), "the file is not encrypted");
        drop(s);

        let again = SessionStore::persistent(file.clone(), Box::new(Xor));
        assert_eq!(again.load("sam@example.com").unwrap(), { let mut t = tokens("sam@example.com"); t.apple_id = "sam@example.com".into(); t });
        assert!(again.list()[0].has_session);
        assert_eq!(again.for_team("ABCDE12345").as_deref(), Some("sam@example.com"));

        let mut renewed = tokens("SAM@example.com");
        renewed.xcode_gs_token = "tok-new".into();
        again.update_session(&renewed);
        let third = SessionStore::persistent(file.clone(), Box::new(Xor));
        assert_eq!(third.load("sam@example.com").unwrap().xcode_gs_token, "tok-new");

        assert!(third.remove("sam@example.com"));
        assert!(!file.exists(), "signing out the last Apple ID deletes the file");
        assert!(SessionStore::persistent(file.clone(), Box::new(Xor)).list().is_empty());
        assert!(third.take_disk_error().is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_refused_session_is_dropped_and_the_email_stays() {
        let d = dir("drop");
        let file = d.join("account.dpapi");
        let s = SessionStore::persistent(file.clone(), Box::new(Xor));
        s.save(&tokens("a@b.c"));
        assert!(s.drop_session("A@B.C"));
        assert!(!s.drop_session("a@b.c"), "nothing left to drop");
        assert!(s.load("a@b.c").is_none());
        let after = SessionStore::persistent(file, Box::new(Xor));
        let list = after.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].apple_id, "a@b.c");
        assert!(!list[0].has_session);
        assert!(after.load("a@b.c").is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_file_that_does_not_decrypt_is_no_saved_account() {
        let d = dir("broken");
        let file = d.join("account.dpapi");
        SessionStore::persistent(file.clone(), Box::new(Xor)).save(&tokens("a@b.c"));
        assert!(SessionStore::persistent(file.clone(), Box::new(Broken)).list().is_empty());
        std::fs::write(&file, b"not json").unwrap();
        assert!(SessionStore::persistent(file, Box::new(Clear)).list().is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    /// The bytes handed to DPAPI: the email and the session, never a password or a code.
    #[test]
    fn the_stored_bytes_hold_no_password_or_code() {
        let d = dir("bytes");
        let file = d.join("account.dpapi");
        let s = SessionStore::persistent(file.clone(), Box::new(Clear));
        s.save(&tokens("sam@example.com"));
        let clear = std::fs::read(&file).unwrap();
        assert_eq!(clear, SessionStore::serialize(&s.map()));
        let text = String::from_utf8(clear).unwrap().to_lowercase();
        assert!(text.contains("sam@example.com") && text.contains("idms-xyz"));
        for word in ["password", "\"pw\"", "\"code\"", "secret"] {
            assert!(!text.contains(word), "{word} in {text}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(windows)]
    #[test]
    fn real_dpapi_round_trip_and_the_file_is_not_clear() {
        let d = dir("dpapi");
        let paths = Paths::under(&d);
        SessionStore::system(&paths).save(&tokens("sam@example.com"));
        let raw = std::fs::read(paths.account()).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("sam@example.com") && !text.contains("idms-xyz"));
        assert_eq!(SessionStore::system(&paths).load("sam@example.com").unwrap().gs_idms_token, "idms-xyz");
        // the signing key's purpose string does not open it
        let other = SessionStore::persistent(paths.account(), Box::new(crate::keystore::Dpapi::SIGNING_KEY));
        assert!(other.list().is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn expiry_and_renewal_checks() {
        let t = tokens("a@b.c");
        assert!(t.renewable());
        assert!(!t.xcode_expired(1_800_000_000_000));
        assert!(t.xcode_expired(1_900_000_000_000));
        assert!(t.xcode_expired(1_899_999_990_000), "a minute early");
        let unknown = SessionTokens { xcode_expires_ms: 0, ..t.clone() };
        assert!(!unknown.xcode_expired(i64::MAX));
        assert!(!SessionTokens { gs_idms_token: String::new(), ..t }.renewable());
    }

    #[test]
    fn debug_output_hides_the_tokens_and_the_apple_id() {
        let s = format!("{:?}", tokens("a@b.c"));
        assert!(!s.contains("tok-abc") && !s.contains("000123") && !s.contains("a@b.c") && !s.contains("idms-xyz"));
    }

    #[test]
    fn purge_removes_the_old_index_its_credentials_and_record_accounts() {
        let d = std::env::temp_dir().join(format!("sideload-store-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let paths = Paths::under(&d);
        std::fs::create_dir_all(&paths.data).unwrap();
        std::fs::write(paths.data.join("accounts.json"), r#"[{"apple_id":"Sam@Example.com","first_name":"Sam","team_id":"T","team_name":"n","signed_in_at":"x","has_session":true}]"#).unwrap();
        std::fs::write(
            paths.installs(),
            r#"[{"udid":"u1","device_name":"d","bundle_id":"b","bundle_ids":["b"],"account":"sam@example.com","team_id":"T","installed_at":"2026-11-01T12:00:00Z","expires_at":"2026-11-08T12:00:00Z","refreshed_at":"2026-11-01T12:00:00Z","app_ids":1,"app_version":null}]"#,
        )
        .unwrap();
        let deleted = Mutex::new(Vec::new());
        purge_legacy(&paths, &|t| deleted.lock().unwrap().push(t.to_string()));
        let deleted = deleted.into_inner().unwrap();
        assert!(deleted.contains(&"Tetherly/sideload/sam@example.com".to_string()));
        assert!(deleted.contains(&"Tetherly/sideload/sam@example.com#0".to_string()));
        assert!(!paths.data.join("accounts.json").exists());
        let text = std::fs::read_to_string(paths.installs()).unwrap();
        assert!(!text.contains("sam@example.com") && !text.contains("\"account\""), "{text}");
        assert_eq!(crate::records::load(&paths.installs()).len(), 1);
        // nothing left: a second run deletes nothing
        let again = Mutex::new(0);
        purge_legacy(&paths, &|_| *again.lock().unwrap() += 1);
        assert_eq!(*again.lock().unwrap(), 0);
        let _ = std::fs::remove_dir_all(d);
    }
}
