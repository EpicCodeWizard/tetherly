//! `%APPDATA%\Tetherly\sideload.json`: the settings that must change without a new build.
//!
//! Apple changed which anisette sources it accepts several times in October 2026, so the server
//! list, the client-info string and the `X-Xcode-Version` header live here, not in the code. The
//! file is read at the start of every operation; a missing file means the defaults below, a
//! file that cannot be parsed is reported (and the defaults are used) so a typo never blocks setup.
//! Unknown keys are ignored and absent keys take their default, so an old file keeps working.

use crate::bundleid::BundleIdMode;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Mac-based anisette v3 servers, tried in order. These are community servers: any of them may
/// change or vanish, which is why this list is a setting. Self-hosting
/// (`anisette-v3-server`) is the safest choice; shared servers have been linked to locked Apple IDs.
/// mac-ani.jkcoxson.com is last: it has answered 502 at times (xtool #525) and its client info
/// needs the `<macOS;` rewrite in `anisette.rs`.
pub const DEFAULT_SERVERS: &[&str] = &[
    "https://ani.sidestore.io",
    "https://ani.iloader.app",
    "https://mac-ani.jkcoxson.com",
];

/// The default order before v0.4, saved into every sideload.json written by then.
const OLD_DEFAULT_SERVERS: &[&str] = &[
    "https://mac-ani.jkcoxson.com",
    "https://ani.sidestore.io",
    "https://ani.iloader.app",
];

/// The bundled IPA's file name under `<exe folder>\ios\`.
pub const BUNDLED_IPA: &str = "Tetherly.ipa";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnisetteConfig {
    /// Remote anisette v3 servers, in order. The first that answers is used for the call.
    pub servers: Vec<String>,
    /// Try Apple's Android libraries first. They are not bundled and not downloaded: they only
    /// work when you put them in `%LOCALAPPDATA%\Tetherly\sideload\anisette\local\lib\x86_64`.
    /// Off, because Apple rejected Android-generated anisette from 2026-10-12.
    pub local: bool,
    /// Replaces the whole `X-Mme-Client-Info` header on every call (iloader 2.4.1 did this to fix
    /// SMS 2FA 403 errors). Empty: Impactor's own rewrite.
    pub client_info: Option<String>,
    /// Replaces `X-Xcode-Version` (Impactor sends `11.2 (11B41)`). Empty: Impactor's value.
    pub xcode_version: Option<String>,
    /// Seconds to wait for one server before the next one is tried.
    pub timeout_secs: u64,
}

impl Default for AnisetteConfig {
    fn default() -> Self {
        AnisetteConfig {
            servers: DEFAULT_SERVERS.iter().map(|s| s.to_string()).collect(),
            local: false,
            client_info: None,
            xcode_version: None,
            timeout_secs: 25,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RefreshConfig {
    /// `refresh_due` answers yes from this many days after the install (profiles last 7).
    pub refresh_after_days: u32,
    /// `refresh_due` marks the answer urgent from this day.
    pub warn_after_days: u32,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        RefreshConfig { refresh_after_days: 5, warn_after_days: 6 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SideloadConfig {
    pub anisette: AnisetteConfig,
    pub refresh: RefreshConfig,
    /// Another IPA than the bundled one (for tests and for a newer build before a release).
    pub ipa_path: Option<PathBuf>,
    /// `auto` (default): the bundle id stays plain when the signed-in team already owns that App
    /// ID, else it becomes `<id>.<TEAMID>`. `plain`: never change it. `team_suffix`: always add
    /// the team id. A bundle id is unique across all Apple IDs, so only one team can own the plain
    /// one.
    pub bundle_id_mode: BundleIdMode,
}

impl SideloadConfig {
    pub fn parse(text: &str) -> Result<SideloadConfig, String> {
        let mut c: SideloadConfig = serde_json::from_str(text).map_err(|e| format!("sideload.json is not valid: {e}"))?;
        c.normalize();
        Ok(c)
    }

    /// Empty strings mean "not set"; an empty server list means the defaults.
    fn normalize(&mut self) {
        let clean = |s: &mut Option<String>| {
            if s.as_deref().is_some_and(|v| v.trim().is_empty()) {
                *s = None;
            }
        };
        clean(&mut self.anisette.client_info);
        clean(&mut self.anisette.xcode_version);
        self.anisette.servers.retain(|s| !s.trim().is_empty());
        for s in &mut self.anisette.servers {
            *s = s.trim().trim_end_matches('/').to_string();
        }
        // a file written with the old default order (jkcoxson first) moves to the current one
        if self.anisette.servers.iter().map(String::as_str).eq(OLD_DEFAULT_SERVERS.iter().copied()) {
            self.anisette.servers = AnisetteConfig::default().servers;
        }
        if self.anisette.servers.is_empty() && !self.anisette.local {
            self.anisette.servers = AnisetteConfig::default().servers;
        }
        if self.anisette.timeout_secs == 0 {
            self.anisette.timeout_secs = AnisetteConfig::default().timeout_secs;
        }
        if self.ipa_path.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
            self.ipa_path = None;
        }
    }

    /// Reads the file. A missing file is the defaults; an unreadable one is the defaults plus the
    /// reason, for the log.
    pub fn load(path: &Path) -> (SideloadConfig, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(t) => match SideloadConfig::parse(t.trim_start_matches('\u{feff}')) {
                Ok(c) => (c, None),
                Err(e) => (SideloadConfig::default(), Some(e)),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (SideloadConfig::default(), None),
            Err(e) => (SideloadConfig::default(), Some(format!("cannot read {}: {e}", path.display()))),
        }
    }

    /// Writes the defaults when there is no file yet, so there is something to edit.
    pub fn write_default_if_missing(path: &Path) {
        if path.exists() {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(t) = serde_json::to_string_pretty(&SideloadConfig::default()) {
            let _ = std::fs::write(path, t);
        }
    }
}

/// Where the settings and the state live. [`Paths::system`] is the real place.
#[derive(Clone, Debug)]
pub struct Paths {
    /// `%APPDATA%\Tetherly\sideload.json`
    pub config: PathBuf,
    /// `%LOCALAPPDATA%\Tetherly\sideload`: the signing key, the Apple ID sign-in, anisette state,
    /// install records.
    pub data: PathBuf,
}

impl Paths {
    pub fn system() -> Paths {
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        Paths { config: roaming.join("Tetherly").join("sideload.json"), data: local.join("Tetherly").join("sideload") }
    }

    pub fn under(dir: &Path) -> Paths {
        Paths { config: dir.join("sideload.json"), data: dir.join("data") }
    }

    pub fn installs(&self) -> PathBuf {
        self.data.join("installs.json")
    }

    /// The saved Apple ID sign-in, DPAPI encrypted (`store.rs`).
    pub fn account(&self) -> PathBuf {
        self.data.join("account.dpapi")
    }

    /// Anisette state of one server (each server provisions its own device identity).
    pub fn anisette_state(&self, server: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let h = Sha256::digest(server.as_bytes());
        let tag: String = h.iter().take(6).map(|b| format!("{b:02x}")).collect();
        self.data.join("anisette").join(tag)
    }

    /// The folder the Android libraries would be in (`local = true`).
    pub fn anisette_local(&self) -> PathBuf {
        self.data.join("anisette").join("local")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_the_defaults() {
        let (c, warn) = SideloadConfig::load(Path::new(r"C:\definitely\not\here\sideload.json"));
        assert_eq!(c, SideloadConfig::default());
        assert!(warn.is_none());
        assert_eq!(c.anisette.servers.len(), 3);
        assert_eq!(c.bundle_id_mode, BundleIdMode::Auto);
        assert!(!c.anisette.local);
    }

    #[test]
    fn empty_object_is_the_defaults() {
        assert_eq!(SideloadConfig::parse("{}").unwrap(), SideloadConfig::default());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let c = SideloadConfig::parse(r#"{"anisette":{"servers":["https://my.example/ "],"xcode_version":"16.2 (16C5032a)"}}"#).unwrap();
        assert_eq!(c.anisette.servers, vec!["https://my.example"]);
        assert_eq!(c.anisette.xcode_version.as_deref(), Some("16.2 (16C5032a)"));
        assert_eq!(c.anisette.timeout_secs, 25);
        assert_eq!(c.refresh, RefreshConfig::default());
    }

    #[test]
    fn blank_overrides_mean_not_set_and_an_empty_list_means_defaults() {
        let c = SideloadConfig::parse(
            r#"{"anisette":{"servers":["https://mac-ani.jkcoxson.com","https://ani.sidestore.io","https://ani.iloader.app/"]}}"#,
        )
        .unwrap();
        assert_eq!(c.anisette.servers, AnisetteConfig::default().servers);
        let c = SideloadConfig::parse(r#"{"anisette":{"servers":["", "  "],"client_info":"  ","xcode_version":""}}"#).unwrap();
        assert_eq!(c.anisette.servers, AnisetteConfig::default().servers);
        assert!(c.anisette.client_info.is_none() && c.anisette.xcode_version.is_none());
    }

    #[test]
    fn unknown_keys_are_ignored_and_bad_json_is_reported() {
        assert!(SideloadConfig::parse(r#"{"future_setting":1}"#).is_ok());
        let dir = std::env::temp_dir().join(format!("sideload-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("sideload.json");
        std::fs::write(&p, "{ not json").unwrap();
        let (c, warn) = SideloadConfig::load(&p);
        assert_eq!(c, SideloadConfig::default());
        assert!(warn.unwrap().contains("not valid"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_file_round_trips_and_is_only_written_once() {
        let dir = std::env::temp_dir().join(format!("sideload-config-default-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("sub").join("sideload.json");
        SideloadConfig::write_default_if_missing(&p);
        let (c, warn) = SideloadConfig::load(&p);
        assert!(warn.is_none());
        assert_eq!(c, SideloadConfig::default());
        std::fs::write(&p, r#"{"bundle_id_mode":"team_suffix"}"#).unwrap();
        SideloadConfig::write_default_if_missing(&p);
        assert_eq!(SideloadConfig::load(&p).0.bundle_id_mode, BundleIdMode::TeamSuffix);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn anisette_state_folders_differ_per_server() {
        let p = Paths::under(Path::new(r"C:\t"));
        assert_ne!(p.anisette_state("https://a"), p.anisette_state("https://b"));
        assert_eq!(p.anisette_state("https://a"), p.anisette_state("https://a"));
    }
}
