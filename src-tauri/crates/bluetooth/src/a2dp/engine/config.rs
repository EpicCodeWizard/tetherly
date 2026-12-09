//! TOML config at `%APPDATA%\bluesink\config.toml`. Nothing reads or writes it yet.

use crate::a2dp::engine::backoff::Backoff;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Selectors to listen on at startup.
    pub auto_listen: Vec<String>,
    pub auto_reconnect: bool,
    pub backoff: Backoff,
    pub notifications: bool,
    pub log_level: String,
    pub run_at_login: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            auto_listen: Vec::new(),
            auto_reconnect: true,
            backoff: Backoff::default(),
            notifications: true,
            log_level: "info".to_string(),
            run_at_login: false,
        }
    }
}

impl Config {
    /// Falls back to the current dir when `%APPDATA%` is unset.
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("bluesink").join("config.toml")
    }

    pub fn from_toml(s: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(s)
    }

    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    /// [`Config::default`] if the file is missing.
    pub fn load(path: &std::path::Path) -> Result<Config, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::from_toml(&text).map_err(|e| format!("parse {path:?}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("read {path:?}: {e}")),
        }
    }

    /// Creates the parent directory; the default `%APPDATA%` ACL keeps the file user-only.
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {dir:?}: {e}"))?;
        }
        let text = self.to_toml().map_err(|e| format!("serialize: {e}"))?;
        std::fs::write(path, text).map_err(|e| format!("write {path:?}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_default() {
        let c = Config::default();
        let s = c.to_toml().unwrap();
        let back = Config::from_toml(&s).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn round_trip_customized() {
        let c = Config {
            auto_listen: vec!["id:BTHENUM\\DEV_A".into(), "name:Pixel".into()],
            auto_reconnect: false,
            backoff: Backoff {
                base_ms: 250,
                factor: 3,
                cap_ms: 10_000,
                max_attempts: 4,
            },
            notifications: false,
            log_level: "debug".into(),
            run_at_login: true,
        };
        let back = Config::from_toml(&c.to_toml().unwrap()).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        let c = Config::from_toml("auto_reconnect = false\n").unwrap();
        assert!(!c.auto_reconnect);
        assert_eq!(c.log_level, "info");
        assert_eq!(c.backoff, Backoff::default());
        assert!(c.notifications);
    }

    #[test]
    fn empty_toml_is_default() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
    }
}
