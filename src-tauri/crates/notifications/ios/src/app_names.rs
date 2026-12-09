//! App display names remembered across sessions, so a known app toasts after one
//! Control Point exchange instead of two. Flat JSON in `%LOCALAPPDATA%\ancs-bridge`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(Path::new(&base).join("ancs-bridge").join("app-names.json"))
}

/// The stored names; empty on a missing or unreadable file.
pub fn load(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, v)| !k.is_empty() && !v.is_empty() && k != v)
        .collect()
}

pub fn save(path: &Path, names: &HashMap<String, String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut sorted: Vec<(&String, &String)> = names.iter().collect();
    sorted.sort();
    let map: serde_json::Map<String, serde_json::Value> = sorted
        .into_iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let text = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// True when the set changed. A name equal to the bundle id is not stored.
pub fn learn(names: &mut HashMap<String, String>, app_id: &str, name: &str) -> bool {
    if app_id.is_empty() || name.is_empty() || name == app_id {
        return false;
    }
    if names.get(app_id).map(String::as_str) == Some(name) {
        return false;
    }
    names.insert(app_id.to_string(), name.to_string());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_learn() {
        let dir = std::env::temp_dir().join(format!("ancs-app-names-{}", std::process::id()));
        let path = dir.join("app-names.json");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load(&path).is_empty());
        let mut names = HashMap::new();
        assert!(learn(&mut names, "com.a", "A"));
        assert!(!learn(&mut names, "com.a", "A"));
        assert!(learn(&mut names, "com.a", "A2"));
        assert!(!learn(&mut names, "com.b", "com.b"));
        assert!(!learn(&mut names, "", "x"));
        save(&path, &names).unwrap();
        assert_eq!(load(&path), names);
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
