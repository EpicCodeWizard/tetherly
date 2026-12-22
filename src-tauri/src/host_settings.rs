//! Settings of Tetherly itself (not of one feature): today "Hardware acceleration", which the
//! `gpu` crate's backend choice follows. `%APPDATA%\Tetherly\host.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// "auto", "gpu" or "cpu" (`gpu::Pref`).
    pub hw_accel: String,
}

impl Settings {
    pub fn pref(&self) -> gpu::Pref {
        gpu::Pref::from_key(&self.hw_accel)
    }
}

fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("host.json")
}

/// Defaults when the file is missing or broken.
pub fn load() -> Settings {
    std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Loads the settings and hands them to the crates that follow them. Call before any feature starts.
pub fn apply() -> Settings {
    let s = load();
    gpu::set_pref(s.pref());
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.pref(), gpu::Pref::Auto, "a file without the key is Auto");
        let s: Settings = serde_json::from_str(r#"{"hw_accel": "cpu"}"#).unwrap();
        assert_eq!(s.pref(), gpu::Pref::Cpu);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }
}
