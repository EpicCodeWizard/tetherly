//! `%APPDATA%\Tetherly\datalink.json`: this PC's id, and per connection profile the wifi targets
//! that worked and the last measured speed of every transport, so a later start picks at once.

use crate::transport::WifiTarget;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProfileLink {
    #[serde(default)]
    pub wifi: Vec<WifiTarget>,
    /// Transport id text (`wired`, `wifi:same:tcp`) to Mbit/s.
    #[serde(default)]
    pub speeds: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct File {
    #[serde(default)]
    pub pc_id: String,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileLink>,
}

static LOCK: Mutex<()> = Mutex::new(());

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("datalink.json")
}

fn read() -> File {
    std::fs::read(path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

// temp file and rename: a crash never leaves half a file
fn write(f: &File) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(f).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

pub fn update<T>(f: impl FnOnce(&mut File) -> T) -> T {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut file = read();
    let r = f(&mut file);
    let _ = write(&file);
    r
}

/// A random id made once per PC, sent in `hello`.
pub fn pc_id() -> String {
    update(|f| {
        if f.pc_id.is_empty() {
            f.pc_id = linkprobe::profiles::new_id();
        }
        f.pc_id.clone()
    })
}

pub fn profile(id: &str) -> ProfileLink {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read().profiles.get(id).cloned().unwrap_or_default()
}
