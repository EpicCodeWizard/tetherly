//! Where the Apple ID sessions are kept: in this process's memory, for as long as tetherly.exe
//! runs.
//!
//! The password is never kept: the sign-in call uses it and drops it. What Impactor needs to talk
//! to Apple again is the developer session: the account's `adsid` and the
//! `com.apple.gs.xcode.auth` token. They stay in memory with the Apple ID, the team and the first
//! name, and nothing of them is written to disk or to Windows Credential Manager. After a restart
//! the user signs in again. [`purge_legacy`] removes what earlier builds stored.

use crate::config::Paths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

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
    /// The session is usable. Always true: a listed account has its session in memory.
    pub has_session: bool,
}

/// The key of an Apple ID: case does not matter to Apple.
pub fn key_of(apple_id: &str) -> String {
    apple_id.trim().to_lowercase()
}

/// The signed-in Apple IDs of this run, keyed by [`key_of`].
#[derive(Default)]
pub struct SessionStore(Mutex<HashMap<String, (SessionTokens, String)>>);

impl SessionStore {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, (SessionTokens, String)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps the session (replacing one of the same Apple ID) and returns its summary.
    pub fn save(&self, t: &SessionTokens) -> AccountSummary {
        let key = key_of(&t.apple_id);
        let at = chrono::Utc::now().to_rfc3339();
        self.map().insert(key.clone(), (t.clone(), at.clone()));
        summary(&key, t, &at)
    }

    pub fn load(&self, apple_id: &str) -> Option<SessionTokens> {
        self.map().get(&key_of(apple_id)).map(|(t, _)| t.clone())
    }

    /// The only Apple ID signed in for this team, if there is one (a refresh, whose install record
    /// does not keep the Apple ID).
    pub fn for_team(&self, team_id: &str) -> Option<SessionTokens> {
        let m = self.map();
        let mut hits = m.values().filter(|(t, _)| t.team_id == team_id);
        let first = hits.next().map(|(t, _)| t.clone());
        // two Apple IDs on one team: the caller has to say which
        if hits.next().is_some() {
            return None;
        }
        first
    }

    /// Forgets the session. True when there was one.
    pub fn remove(&self, apple_id: &str) -> bool {
        self.map().remove(&key_of(apple_id)).is_some()
    }

    pub fn list(&self) -> Vec<AccountSummary> {
        let mut v: Vec<AccountSummary> = self.map().iter().map(|(k, (t, at))| summary(k, t, at)).collect();
        v.sort_by(|a, b| a.apple_id.cmp(&b.apple_id));
        v
    }
}

fn summary(key: &str, t: &SessionTokens, at: &str) -> AccountSummary {
    AccountSummary {
        apple_id: key.to_string(),
        first_name: t.first_name.clone(),
        team_id: t.team_id.clone(),
        team_name: t.team_name.clone(),
        signed_in_at: at.to_string(),
        has_session: true,
    }
}

/// Earlier builds kept the Apple IDs in `accounts.json`, the sessions in Credential Manager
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
        assert_eq!(s.for_team("ABCDE12345").unwrap().apple_id, "a@b.c");
        assert!(s.for_team("OTHER00000").is_none());
        s.save(&tokens("d@e.f"));
        assert!(s.for_team("ABCDE12345").is_none(), "two Apple IDs on one team are ambiguous");
    }

    #[test]
    fn debug_output_hides_the_tokens_and_the_apple_id() {
        let s = format!("{:?}", tokens("a@b.c"));
        assert!(!s.contains("tok-abc") && !s.contains("000123") && !s.contains("a@b.c"));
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
