//! Settings of Tetherly itself (not of one feature), shown from the Tetherly box with the
//! generic settings form (feature id [`ID`]): today "Hardware acceleration", which the `gpu`
//! crate's backend choice follows. `%APPDATA%\Tetherly\host.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::feature::SettingField;

/// The id the settings commands use for this form.
pub const ID: &str = "tetherly";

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

fn save(s: &Settings) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    // write then rename, so a crash never leaves half a file
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("cannot write {}: {e}", p.display()))
}

/// Loads the settings and hands them to the crates that follow them. Call before any feature starts.
pub fn apply() -> Settings {
    let s = load();
    gpu::set_pref(s.pref());
    s
}

fn set_field(s: &mut Settings, id: &str, value: &str) -> Result<(), String> {
    match id {
        "hw_accel" => {
            let p = gpu::Pref::from_key(value);
            if p.key() != value.trim().to_ascii_lowercase() {
                return Err(format!("hardware acceleration: {value:?} is not auto, gpu or cpu"));
            }
            s.hw_accel = p.key().into();
            Ok(())
        }
        _ => Err(format!("unknown setting: {id}")),
    }
}

pub fn form(s: &Settings) -> Vec<SettingField> {
    vec![SettingField {
        id: "hw_accel".into(),
        label: i18n::t("settings.hwAccel.label").into(),
        kind: "select".into(),
        value: s.pref().key().into(),
        options: vec![
            ("auto".into(), i18n::t("settings.hwAccel.auto").into()),
            ("gpu".into(), i18n::t("settings.hwAccel.gpu").into()),
            ("cpu".into(), i18n::t("settings.hwAccel.cpu").into()),
        ],
        note: i18n::t("settings.hwAccel.note").into(),
    }]
}

/// Changes, saves and applies one setting; returns the form as it is now.
pub fn set(id: &str, value: &str) -> Result<Vec<SettingField>, String> {
    let mut s = load();
    set_field(&mut s, id, value)?;
    save(&s)?;
    gpu::set_pref(s.pref());
    Ok(form(&s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_form() {
        let mut s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.pref(), gpu::Pref::Auto, "a file without the key is Auto");
        set_field(&mut s, "hw_accel", "CPU").unwrap();
        assert_eq!(s.pref(), gpu::Pref::Cpu);
        assert!(set_field(&mut s, "hw_accel", "fast").is_err());
        assert!(set_field(&mut s, "volume", "1").is_err());
        let f = form(&s);
        assert_eq!((f[0].id.as_str(), f[0].kind.as_str(), f[0].value.as_str()), ("hw_accel", "select", "cpu"));
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }
}
