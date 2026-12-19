//! Thumbnails on disk under `%LOCALAPPDATA%\Tetherly\photos\thumbs\<px>`. The key includes the
//! asset's modification time, so an edit on the phone makes a new entry and the old one is
//! simply never read again; nothing needs invalidating. Old entries go when the folder passes
//! `DISK_CAP`, oldest first. Nothing is kept in memory.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

/// Bytes of thumbnails kept on disk; pruning goes down to three quarters of it.
pub const DISK_CAP: u64 = 256 << 20;
/// Writes between size checks.
const PRUNE_EVERY: u32 = 200;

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
    static PUTS: AtomicU32 = AtomicU32::new(0);
    if PUTS.fetch_add(1, Ordering::Relaxed) % PRUNE_EVERY == 0 {
        let dir = root().join("thumbs");
        let _ = tokio::task::spawn_blocking(move || prune(&dir, DISK_CAP)).await;
    }
}

/// Deletes the oldest files under `dir` (one level of size folders) until the rest fit in
/// three quarters of `cap`, when they are over `cap`. Returns the bytes left.
pub fn prune(dir: &Path, cap: u64) -> u64 {
    let mut files = Vec::new();
    let Ok(sizes) = std::fs::read_dir(dir) else { return 0 };
    for d in sizes.flatten() {
        let Ok(rd) = std::fs::read_dir(d.path()) else { continue };
        for f in rd.flatten() {
            let Ok(m) = f.metadata() else { continue };
            if m.is_file() {
                files.push((m.modified().ok(), m.len(), f.path()));
            }
        }
    }
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= cap {
        return total;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let goal = cap / 4 * 3;
    for (_, len, path) in files {
        if total <= goal {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
    total
}

async fn write_atomic(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = p.parent() {
        tokio::fs::create_dir_all(d).await?;
    }
    let tmp = p.with_extension(format!("{}.tmp", super::jobs::unique()));
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, p).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_drops_oldest_past_cap() {
        let dir = std::env::temp_dir().join(format!("tetherly-thumbs-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("256")).unwrap();
        for i in 0..10 {
            std::fs::write(dir.join("256").join(format!("{i}.jpg")), vec![0u8; 100]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(prune(&dir, 2000), 1000, "under the cap nothing goes");
        let left = prune(&dir, 800);
        assert!(left <= 600, "{left}");
        assert!(!dir.join("256").join("0.jpg").exists(), "oldest first");
        assert!(dir.join("256").join("9.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
