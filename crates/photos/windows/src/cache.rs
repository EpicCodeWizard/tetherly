//! Thumbnails on disk under `%LOCALAPPDATA%\Tetherly\photos\thumbs\<px>`. The key includes the
//! asset's modification time, so an edit on the phone makes a new entry and the old one is
//! simply never read again; nothing needs invalidating. Old entries go when the folder passes
//! `DISK_CAP`, oldest first.
//!
//! In memory: the thumbnails read or fetched lately (up to `MEM_CAP`), so a page shown again
//! costs no disk read, and the names of the files on disk (listed once, in the background), so a
//! miss costs no disk access once they are known. Files are written by one background thread, one
//! after the other.

use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Bytes of thumbnails kept on disk; pruning goes down to three quarters of it.
pub const DISK_CAP: u64 = 256 << 20;
/// Writes between size checks.
const PRUNE_EVERY: u32 = 200;
/// Bytes of thumbnails kept in memory; the least recently used go first, down to three quarters.
pub const MEM_CAP: usize = 64 << 20;
/// Thumbnails waiting for the disk at most; past it a new one stays in memory only.
const WRITE_QUEUE: usize = 4096;

#[derive(Default)]
struct Mem {
    /// `<px>/<key>` to the bytes and when they were last used.
    map: HashMap<String, (Arc<[u8]>, u64)>,
    bytes: usize,
    tick: u64,
    /// `<px>/<key>` of every thumbnail file, once the folders were listed. A failed open cost
    /// 0.3 ms on every miss, and tens of ms next to a write in the same folder.
    files: Option<HashSet<String>>,
    /// Files written while the folders were being listed: the listing may have passed them.
    landed: Vec<String>,
}

/// The folders are being listed now (one listing at a time).
static LISTING: AtomicBool = AtomicBool::new(false);
/// Bumped by [`forget`]: a file queued before it is not written after it.
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Drops everything kept in memory, and the files still waiting for the writer. For when the
/// cache folder is deleted while the app runs (removing the iPhone does that): its thumbnails
/// were on disk only before, so deleting the folder was all of it. Also called here when a
/// read or a write finds the folder gone.
pub fn forget() {
    EPOCH.fetch_add(1, Ordering::SeqCst);
    let mut m = mem();
    m.map.clear();
    m.bytes = 0;
    m.files = None;
    m.landed.clear();
}

fn mem() -> std::sync::MutexGuard<'static, Mem> {
    static M: OnceLock<Mutex<Mem>> = OnceLock::new();
    M.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn mem_key(id: &str, modified: Option<i64>, px: u32) -> String {
    format!("{px}/{}", key(id, modified))
}

fn mem_get(k: &str) -> Option<Arc<[u8]>> {
    let mut m = mem();
    m.tick += 1;
    let t = m.tick;
    let e = m.map.get_mut(k)?;
    e.1 = t;
    Some(e.0.clone())
}

/// None when the bytes are not kept (empty, or too large to be a thumbnail).
fn mem_put(k: String, bytes: &[u8]) -> Option<Arc<[u8]>> {
    if bytes.is_empty() || bytes.len() > MEM_CAP / 16 {
        return None;
    }
    let shared: Arc<[u8]> = bytes.into();
    let mut m = mem();
    m.tick += 1;
    let t = m.tick;
    if let Some(old) = m.map.insert(k, (shared.clone(), t)) {
        m.bytes -= old.0.len();
    }
    m.bytes += bytes.len();
    if m.bytes > MEM_CAP {
        let mut by_age: Vec<(u64, String)> = m.map.iter().map(|(k, v)| (v.1, k.clone())).collect();
        by_age.sort_unstable();
        for (_, k) in by_age {
            if m.bytes <= MEM_CAP / 4 * 3 {
                break;
            }
            if let Some(old) = m.map.remove(&k) {
                m.bytes -= old.0.len();
            }
        }
    }
    Some(shared)
}

/// Keeps a thumbnail that just arrived, before its file is written.
pub fn remember(id: &str, modified: Option<i64>, px: u32, bytes: &[u8]) {
    mem_put(mem_key(id, modified, px), bytes);
}

/// `<px>/<key>` of every `.jpg` under `dir` (one level of size folders).
fn list_files(dir: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(sizes) = std::fs::read_dir(dir) else { return out };
    for d in sizes.flatten() {
        let px = d.file_name();
        let Ok(rd) = std::fs::read_dir(d.path()) else { continue };
        for f in rd.flatten() {
            let p = f.path();
            if let (true, Some(stem)) = (p.extension().is_some_and(|e| e == "jpg"), p.file_stem()) {
                out.insert(format!("{}/{}", px.to_string_lossy(), stem.to_string_lossy()));
            }
        }
    }
    out
}

/// Whether the thumbnail has a file; None while the folders are not listed yet. The first ask
/// starts the one listing on a blocking thread and nobody waits for it: a screenful asked at
/// once, each listing a cache of 20,000 files itself, took 7 s. Call it on the runtime.
fn on_disk(k: &str) -> Option<bool> {
    if let Some(f) = &mem().files {
        return Some(f.contains(k));
    }
    if !LISTING.swap(true, Ordering::SeqCst) {
        let dir = root().join("thumbs");
        let epoch = EPOCH.load(Ordering::SeqCst);
        tokio::task::spawn_blocking(move || {
            let mut listed = list_files(&dir);
            let mut m = mem();
            // forgotten meanwhile: the next ask lists again
            if epoch == EPOCH.load(Ordering::SeqCst) {
                listed.extend(m.landed.drain(..));
                m.files = Some(listed);
            }
            LISTING.store(false, Ordering::SeqCst);
        });
    }
    None
}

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
    let k = mem_key(id, modified, px);
    if let Some(b) = mem_get(&k) {
        return Some(b.to_vec());
    }
    // not listed yet: the file is tried, as before there was a list
    let known = on_disk(&k);
    if known == Some(false) {
        return None;
    }
    let path = thumb_path(id, modified, px);
    match tokio::fs::read(&path).await.ok().filter(|b| !b.is_empty()) {
        Some(b) => {
            mem_put(k, &b);
            Some(b)
        }
        None => {
            if known == Some(true) {
                // gone (or empty) since it was listed; with its whole folder, the cache was deleted
                if path.parent().is_some_and(|d| !d.exists()) {
                    forget();
                } else if let Some(f) = mem().files.as_mut() {
                    f.remove(&k);
                }
            }
            None
        }
    }
}

pub fn has(id: &str, modified: Option<i64>, px: u32) -> bool {
    let k = mem_key(id, modified, px);
    {
        let m = mem();
        if m.map.contains_key(&k) {
            return true;
        }
        if let Some(f) = &m.files {
            return f.contains(&k);
        }
    }
    thumb_path(id, modified, px).is_file()
}

struct Write {
    path: PathBuf,
    key: String,
    bytes: Arc<[u8]>,
    /// [`EPOCH`] when it was queued.
    epoch: u64,
    done: tokio::sync::oneshot::Sender<()>,
}

/// Thumbnails handed to the writer and not on disk yet.
static QUEUED: AtomicUsize = AtomicUsize::new(0);

/// The one thread that writes thumbnail files: a screenful arriving at once is 200 small files,
/// which went to as many blocking threads at once.
fn writer() -> &'static std::sync::mpsc::Sender<Write> {
    static W: OnceLock<std::sync::mpsc::Sender<Write>> = OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Write>();
        let _ = std::thread::Builder::new().name("thumb-cache".into()).spawn(move || {
            let mut made: HashSet<PathBuf> = HashSet::new();
            let mut puts = 0u32;
            for w in rx {
                // a folder written to before is gone: the cache was deleted under us, and what is
                // queued (this file too) was for it
                if w.path.parent().is_some_and(|d| made.contains(d) && !d.exists()) {
                    made.clear();
                    forget();
                }
                if w.epoch == EPOCH.load(Ordering::SeqCst) && write_atomic(&w.path, &w.bytes, &mut made).is_ok() {
                    let mut m = mem();
                    match m.files.as_mut() {
                        Some(f) => {
                            f.insert(w.key);
                        }
                        None if LISTING.load(Ordering::SeqCst) => m.landed.push(w.key),
                        None => {}
                    }
                }
                QUEUED.fetch_sub(1, Ordering::SeqCst);
                if puts % PRUNE_EVERY == 0 && prune_dir(&root().join("thumbs"), DISK_CAP).1 {
                    // files went: listed again at the next miss
                    mem().files = None;
                }
                puts = puts.wrapping_add(1);
                let _ = w.done.send(());
            }
        });
        tx
    })
}

/// Stores the thumbnail: in memory at once, its file (write then rename: a reader never sees
/// half a JPEG) by the writer thread. Returns once the file is there.
pub async fn put(id: &str, modified: Option<i64>, px: u32, bytes: &[u8]) {
    let k = mem_key(id, modified, px);
    let shared = match mem_get(&k).filter(|b| b[..] == *bytes) {
        Some(b) => b,
        None => mem_put(k.clone(), bytes).unwrap_or_else(|| bytes.into()),
    };
    // the disk is far behind: this one serves from memory and is fetched again another day
    if QUEUED.load(Ordering::SeqCst) >= WRITE_QUEUE {
        return;
    }
    QUEUED.fetch_add(1, Ordering::SeqCst);
    let (done, wait) = tokio::sync::oneshot::channel();
    let epoch = EPOCH.load(Ordering::SeqCst);
    if writer().send(Write { path: thumb_path(id, modified, px), key: k, bytes: shared, epoch, done }).is_ok() {
        let _ = wait.await;
    } else {
        QUEUED.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Deletes the oldest files under `dir` (one level of size folders) until the rest fit in
/// three quarters of `cap`, when they are over `cap`. Returns the bytes left.
pub fn prune(dir: &Path, cap: u64) -> u64 {
    prune_dir(dir, cap).0
}

/// [`prune`], and whether it deleted anything.
fn prune_dir(dir: &Path, cap: u64) -> (u64, bool) {
    let mut files = Vec::new();
    let Ok(sizes) = std::fs::read_dir(dir) else { return (0, false) };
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
        return (total, false);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let goal = cap / 4 * 3;
    let mut removed = false;
    for (_, len, path) in files {
        if total <= goal {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            removed = true;
        }
    }
    (total, removed)
}

/// `made`: folders known to be there, so each file does not ask again.
fn write_atomic(p: &Path, bytes: &[u8], made: &mut HashSet<PathBuf>) -> std::io::Result<()> {
    let tmp = p.with_extension(format!("{}.tmp", super::jobs::unique()));
    let write = |tmp: &Path| std::fs::write(tmp, bytes).and_then(|()| std::fs::rename(tmp, p));
    if let Some(d) = p.parent() {
        if made.contains(d) {
            // the folder may have been deleted under us: made again below
            if write(&tmp).is_ok() {
                return Ok(());
            }
        }
        std::fs::create_dir_all(d)?;
        made.insert(d.to_path_buf());
    }
    write(&tmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The memory cache is process-wide: its tests run one at a time and leave it as they found it.
    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn memory_keeps_the_latest_and_drops_the_least_used() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // keys of their own: the cache is process-wide
        let k = |n: usize| format!("test-mem/{n}");
        let one = vec![7u8; MEM_CAP / 16];
        for n in 0..16 {
            mem_put(k(n), &one);
        }
        assert_eq!(mem_get(&k(0)).as_deref(), Some(&one[..]), "exactly the cap still fits");
        // one more goes over: the least recently used go, down to three quarters; 0 was just used
        mem_put(k(16), &one);
        assert!(mem_get(&k(0)).is_some() && mem_get(&k(16)).is_some());
        assert!(mem_get(&k(1)).is_none() && mem_get(&k(4)).is_none());
        assert!(mem().bytes <= MEM_CAP / 4 * 3);
        // too large to be a thumbnail, or empty: not kept
        mem_put(k(100), &vec![0u8; MEM_CAP / 16 + 1]);
        mem_put(k(101), &[]);
        assert!(mem_get(&k(100)).is_none() && mem_get(&k(101)).is_none());
        let mut m = mem();
        for n in 0..=16 {
            if let Some(old) = m.map.remove(&k(n)) {
                m.bytes -= old.0.len();
            }
        }
    }

    #[test]
    fn files_are_known_without_asking_the_disk() {
        let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // the only test that touches `root()`: it is fixed for the process on first use
        let dir = std::env::temp_dir().join(format!("tetherly-thumbs-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("TETHERLY_PHOTOS_CACHE", &dir);
        assert_eq!(root(), dir);
        let forget = |id: &str| {
            let mut m = mem();
            if let Some(old) = m.map.remove(&mem_key(id, Some(1), 256)) {
                m.bytes -= old.0.len();
            }
        };
        // a file from an earlier run
        let old = thumb_path("old", Some(1), 256);
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, [1, 2, 3]).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            assert_eq!(get("old", Some(1), 256).await.unwrap(), vec![1, 2, 3], "read while the list is made");
            assert!(get("never", Some(1), 256).await.is_none());
            // the first ask started the listing; a file that lands during it is known too
            put("new", Some(1), 256, &[9, 9]).await;
            while mem().files.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(std::fs::read(thumb_path("new", Some(1), 256)).unwrap(), vec![9, 9], "on disk when put returns");
            assert!(!thumb_path("new", Some(1), 256).parent().unwrap().read_dir().unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "tmp")));
            // out of memory: the index sends the read to the file
            forget("new");
            assert!(has("new", Some(1), 256) && !has("never", Some(1), 256));
            assert_eq!(get("new", Some(1), 256).await.unwrap(), vec![9, 9]);
            // deleted behind our back: a miss, and forgotten
            forget("old");
            std::fs::remove_file(&old).unwrap();
            assert!(has("old", Some(1), 256), "still listed");
            assert!(get("old", Some(1), 256).await.is_none());
            assert!(!has("old", Some(1), 256));
            // the whole cache deleted while the app runs (the iPhone was removed): memory goes
            // with it, and the file that found it gone is not written into the new folder
            assert!(mem_get(&mem_key("new", Some(1), 256)).is_some());
            std::fs::remove_dir_all(dir.join("thumbs")).unwrap();
            put("late", Some(1), 256, &[4]).await;
            assert!(mem().map.is_empty() && mem().files.is_none(), "memory and the list went with the folder");
            assert!(!thumb_path("late", Some(1), 256).exists());
            assert!(get("new", Some(1), 256).await.is_none());
            // the next one is kept as ever
            put("again", Some(1), 256, &[5]).await;
            assert_eq!(std::fs::read(thumb_path("again", Some(1), 256)).unwrap(), vec![5]);
            assert_eq!(get("again", Some(1), 256).await.unwrap(), vec![5]);
            super::forget();
            assert!(mem().map.is_empty());
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    /// A screenful (200) asked at once from a cache of 20,000 files: the process's first ask,
    /// then a second screenful, beside 200 plain file reads. Run it alone, on a folder of its own:
    /// `TETHERLY_PHOTOS_CACHE=<dir> cargo test -p photos-windows --profile fast -- --ignored --nocapture bench_cold_screenful`
    #[test]
    #[ignore]
    fn bench_cold_screenful() {
        use std::time::{Duration, Instant};
        let bytes = vec![0x5Au8; 8000];
        std::fs::create_dir_all(thumb_path("b0", Some(1), 256).parent().unwrap()).unwrap();
        for i in 0..20_000 {
            let p = thumb_path(&format!("b{i}"), Some(1), 256);
            if !p.exists() {
                std::fs::write(p, &bytes).unwrap();
            }
        }
        let report = |what: &str, total: Duration, mut each: Vec<Duration>| {
            each.sort();
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            println!(
                "bench {what}: all 200 in {:.1} ms; each p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms",
                ms(total),
                ms(each[each.len() / 2]),
                ms(each[each.len() * 95 / 100]),
                ms(each[each.len() - 1])
            );
        };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
        rt.block_on(async {
            let t = Instant::now();
            let mut set = tokio::task::JoinSet::new();
            for i in 1000..1200 {
                set.spawn(async move {
                    let t = Instant::now();
                    assert!(tokio::fs::read(thumb_path(&format!("b{i}"), Some(1), 256)).await.is_ok());
                    t.elapsed()
                });
            }
            let mut each = Vec::new();
            while let Some(d) = set.join_next().await {
                each.push(d.unwrap());
            }
            report("plain reads", t.elapsed(), each);
            for (what, from) in [("first screenful", 0), ("second screenful", 200), ("first again (memory)", 0)] {
                let t = Instant::now();
                let mut set = tokio::task::JoinSet::new();
                for i in from..from + 200 {
                    set.spawn(async move {
                        let t = Instant::now();
                        assert!(get(&format!("b{i}"), Some(1), 256).await.is_some());
                        t.elapsed()
                    });
                }
                let mut each = Vec::new();
                while let Some(d) = set.join_next().await {
                    each.push(d.unwrap());
                }
                report(what, t.elapsed(), each);
            }
        });
    }
}
