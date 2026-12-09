//! Thumbnails on disk under `%LOCALAPPDATA%\Tetherly\photos\thumbs\<px>`. The key includes the
//! asset's modification time, so an edit on the phone makes a new entry and the old one is
//! simply never read again; nothing needs invalidating.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        if let Ok(p) = std::env::var("TETHERLY_PHOTOS_CACHE") {
            return PathBuf::from(p);
        }
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        base.join("Tetherly").join("photos")
    })
    .clone()
}

/// File name part for (asset, modified): stable and short.
pub fn key(id: &str, modified: Option<i64>) -> String {
    let mut h = Sha256::new();
    h.update(id.as_bytes());
    h.update(b"|");
    h.update(modified.unwrap_or(0).to_le_bytes());
    let d = h.finalize();
    d[..12].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn thumb_path(id: &str, modified: Option<i64>, px: u32) -> PathBuf {
    root().join("thumbs").join(px.to_string()).join(format!("{}.jpg", key(id, modified)))
}

pub async fn get(id: &str, modified: Option<i64>, px: u32) -> Option<Vec<u8>> {
    tokio::fs::read(thumb_path(id, modified, px)).await.ok().filter(|b| !b.is_empty())
}

pub fn has(id: &str, modified: Option<i64>, px: u32) -> bool {
    thumb_path(id, modified, px).is_file()
}

/// Write then rename: a reader never sees half a JPEG.
pub async fn put(id: &str, modified: Option<i64>, px: u32, bytes: &[u8]) {
    let p = thumb_path(id, modified, px);
    let _ = write_atomic(&p, bytes).await;
}

async fn write_atomic(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        tokio::fs::create_dir_all(d).await?;
    }
    let tmp = p.with_extension(format!("{}.tmp", super::jobs::unique()));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, p).await
}
