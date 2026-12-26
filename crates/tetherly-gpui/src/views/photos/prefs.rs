//! The Photos window's remembered choices (`photos.tab`, `photos.view`, `photos.zoomLevel`,
//! `photos.aspect`, `photos.collapsed`, `photos.video.muted`), kept in a small JSON file in the
//! app's local data folder. Read once; written off the UI thread on each change.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub tab: String,
    pub view: String,
    pub zoom_level: usize,
    pub aspect: bool,
    pub collapsed: Vec<String>,
    pub video_muted: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            tab: "library".into(),
            view: "all".into(),
            zoom_level: super::grid::DEFAULT_LEVEL,
            aspect: false,
            collapsed: Vec::new(),
            video_muted: false,
        }
    }
}

static PREFS: Mutex<Option<Prefs>> = Mutex::new(None);

fn path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Tetherly").join("ui").join("photos.json"))
}

pub fn get() -> Prefs {
    let mut g = PREFS.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(|| {
        path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    })
    .clone()
}

pub fn update(f: impl FnOnce(&mut Prefs)) {
    let mut p = get();
    let before = serde_json::to_vec(&p).ok();
    f(&mut p);
    let after = serde_json::to_vec(&p).ok();
    *PREFS.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
    if before == after {
        return;
    }
    let (Some(bytes), Some(file)) = (after, path()) else { return };
    tetherly_core::rt::spawn_blocking(move || {
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = file.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    });
}
