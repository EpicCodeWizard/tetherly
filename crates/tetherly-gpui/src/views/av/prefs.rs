//! Developer mode, remembered per window: `%APPDATA%\Tetherly\av-windows.json`. Read once per process,
//! written off the UI thread.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use super::AvKind;

fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("av-windows.json")
}

fn store() -> &'static Mutex<BTreeMap<String, bool>> {
    static S: OnceLock<Mutex<BTreeMap<String, bool>>> = OnceLock::new();
    // a few bytes, read once the first time a settings window opens
    S.get_or_init(|| Mutex::new(std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()))
}

fn key(kind: AvKind) -> String {
    format!("{}.developer", kind.feature())
}

pub fn developer(kind: AvKind) -> bool {
    store().lock().unwrap_or_else(|e| e.into_inner()).get(&key(kind)).copied().unwrap_or(false)
}

pub fn set_developer(kind: AvKind, on: bool) {
    let snapshot = {
        let mut m = store().lock().unwrap_or_else(|e| e.into_inner());
        m.insert(key(kind), on);
        m.clone()
    };
    let _ = std::thread::Builder::new().name("av-prefs".into()).spawn(move || {
        let p = path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = p.with_extension("json.tmp");
        if let Ok(text) = serde_json::to_string_pretty(&snapshot)
            && std::fs::write(&tmp, text).is_ok()
        {
            let _ = std::fs::rename(&tmp, &p);
        }
    });
}
