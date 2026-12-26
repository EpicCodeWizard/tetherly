//! `%APPDATA%\Tetherly\photos.json`, read at every download.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    /// HEIC photos arrive as JPEG. Converted on the phone with ImageIO: its HEVC hardware decoder
    /// is faster than a PC CPU decode for one photo at a time, and EXIF, GPS and the colour
    /// profile carry over.
    pub heic_to_jpeg: bool,
    /// A Live Photo's video comes along as its own file.
    pub live_video: bool,
    /// The edited version where there is one, instead of the original.
    pub edited: bool,
    /// Empty: `Pictures\iPhone`.
    pub folder: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { heic_to_jpeg: false, live_video: true, edited: false, folder: String::new() }
    }
}

impl Settings {
    pub fn download_folder(&self) -> PathBuf {
        if !self.folder.trim().is_empty() {
            return PathBuf::from(self.folder.trim());
        }
        default_folder()
    }
}

pub fn default_folder() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    home.join("Pictures").join("iPhone")
}

fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("photos.json")
}

/// Defaults when the file is missing or broken.
pub fn load() -> Settings {
    std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}
