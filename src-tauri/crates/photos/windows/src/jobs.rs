//! Downloads and uploads. Each job has its own bulk channel and runs one asset at a time; bytes
//! go straight between the channel and a file (never a whole file in memory).
//!
//! Downloads land in `<name>.tetherly-<key>-<part>.part` next to the target and are renamed when
//! complete. When the channel ends `moved`, the job opens one again through the link and asks the
//! phone to skip the bytes already on disk; a later `photos_download` of the same assets resumes
//! the same way, and files already complete are not fetched again.

use crate::api::{describe, lock, Photos, EV_PROGRESS};
use crate::settings;
use datalink::{Channel, ChannelStatus, Event, Link, OpenError, Priority};
use tokio::sync::broadcast::error::RecvError;
use photos_ios::rpc::next_rid;
use photos_ios::wire::{self, Frame};
use photos_ios::{rt, RpcError, SERVICE};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

/// Job ids and temp names.
pub fn unique() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Progress events at most this often per job (plus every state change).
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// A move is a real transport change; more than this many for one asset means something is wrong.
const MAX_MOVES: u32 = 5;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct DownloadOptions {
    /// Default: the setting, else `Pictures\iPhone`.
    pub folder: Option<String>,
    pub heic_to_jpeg: Option<bool>,
    pub live_video: Option<bool>,
    pub edited: Option<bool>,
}

#[derive(Debug)]
enum Fail {
    Moved,
    Cancelled,
    /// This asset failed; `broken` when the channel cannot carry the next one.
    Item { msg: String, broken: bool },
}

impl Fail {
    fn item(msg: impl Into<String>) -> Fail {
        Fail::Item { msg: msg.into(), broken: false }
    }
}

struct Progress {
    job: u64,
    kind: &'static str,
    count: usize,
    last: Instant,
    done: usize,
    failed: usize,
}

impl Progress {
    fn send(&mut self, state: &str, extra: Value) {
        let mut m = Map::new();
        m.insert("job".into(), json!(self.job));
        m.insert("kind".into(), json!(self.kind));
        m.insert("state".into(), json!(state));
        m.insert("count".into(), json!(self.count));
        m.insert("done".into(), json!(self.done));
        m.insert("failed".into(), json!(self.failed));
        if let Value::Object(e) = extra {
            m.extend(e);
        }
        self.last = Instant::now();
        Photos::global().emit(EV_PROGRESS, Value::Object(m));
    }

    /// Byte progress, throttled.
    fn tick(&mut self, extra: Value) {
        if self.last.elapsed() >= PROGRESS_EVERY {
            self.send("running", extra);
        }
    }
}

fn register(token: &CancellationToken) -> u64 {
    let job = unique();
    lock(&Photos::global().jobs).insert(job, token.clone());
    job
}

fn unregister(job: u64) {
    lock(&Photos::global().jobs).remove(&job);
}

async fn open() -> Result<Channel, RpcError> {
    Ok(Link::global().open_async(SERVICE, Priority::Bulk).await?)
}

/// How long a job waits for the link to come back after its channel moved and nothing is up.
const REJOIN: Duration = Duration::from_secs(30);

/// After a move: open once; when nothing is up yet, wait for the link's next `active` event
/// (no polling) and open once more.
async fn reopen(token: &CancellationToken) -> Result<Channel, RpcError> {
    let mut rx = Link::global().events();
    match open().await {
        Err(RpcError::Open(OpenError::NoTransport)) => {}
        other => return other,
    }
    let wait = async {
        loop {
            match rx.recv().await {
                Ok(Event::Active { .. }) | Err(RecvError::Lagged(_)) => return true,
                Ok(_) => {}
                Err(RecvError::Closed) => return false,
            }
        }
    };
    tokio::select! {
        _ = token.cancelled() => Err(RpcError::Closed),
        r = tokio::time::timeout(REJOIN, wait) => match r {
            Ok(true) => open().await,
            _ => Err(RpcError::Open(OpenError::NoTransport)),
        },
    }
}

/// Why a read or write ended.
fn ended(ch: &Channel) -> Fail {
    if ch.status() == ChannelStatus::Moved {
        Fail::Moved
    } else {
        Fail::Item { msg: "the phone closed the photos channel".into(), broken: true }
    }
}

async fn send(ch: &mut Channel, bytes: &[u8]) -> Result<(), Fail> {
    match ch.write_all(bytes).await {
        Ok(()) => Ok(()),
        Err(_) => Err(ended(ch)),
    }
}

async fn read(ch: &mut Channel, token: &CancellationToken) -> Result<Frame, Fail> {
    let r = tokio::select! {
        _ = token.cancelled() => return Err(Fail::Cancelled),
        r = wire::read(ch) => r,
    };
    match r {
        Ok(Some(f)) => Ok(f),
        Ok(None) | Err(_) => {
            // the read can end a moment before the status says why
            let mut w = ch.status_watch();
            let _ = tokio::time::timeout(Duration::from_millis(200), w.wait_for(|s| *s != ChannelStatus::Open)).await;
            Err(ended(ch))
        }
    }
}

/// Windows-safe file name from the phone's.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let s: String = base
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let s = s.trim_matches([' ', '.']).to_string();
    if s.is_empty() {
        "photo".into()
    } else {
        s
    }
}

/// `name`, or `stem (2).ext` and so on when it is taken.
fn free_name(folder: &Path, name: &str) -> PathBuf {
    let p = folder.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2..10_000).map(|n| folder.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

// MARK: download

pub fn download(ids: Vec<String>, o: DownloadOptions) -> Result<u64, String> {
    if ids.is_empty() {
        return Err("Nothing to download.".into());
    }
    let s = settings::load();
    let folder = o.folder.filter(|f| !f.trim().is_empty()).map(PathBuf::from).unwrap_or_else(|| s.download_folder());
    std::fs::create_dir_all(&folder).map_err(|e| format!("Cannot create {}: {e}", folder.display()))?;
    let flags = Flags {
        jpeg: o.heic_to_jpeg.unwrap_or(s.heic_to_jpeg),
        live: o.live_video.unwrap_or(s.live_video),
        edited: o.edited.unwrap_or(s.edited),
    };
    let token = CancellationToken::new();
    let job = register(&token);
    rt().spawn(async move {
        run_download(job, ids, folder, flags, token).await;
        unregister(job);
    });
    Ok(job)
}

#[derive(Clone, Copy, Debug)]
struct Flags {
    jpeg: bool,
    live: bool,
    edited: bool,
}

async fn run_download(job: u64, ids: Vec<String>, folder: PathBuf, flags: Flags, token: CancellationToken) {
    let mut p = Progress { job, kind: "download", count: ids.len(), last: Instant::now(), done: 0, failed: 0 };
    p.send("started", json!({"folder": folder.display().to_string()}));
    let mut ch: Option<Channel> = None;
    for (index, id) in ids.iter().enumerate() {
        let mut moves = 0;
        loop {
            if token.is_cancelled() {
                p.send("cancelled", json!({}));
                return;
            }
            if ch.is_none() {
                let opened = if moves > 0 { reopen(&token).await } else { open().await };
                match opened {
                    Ok(c) => ch = Some(c),
                    Err(e) => {
                        p.send("failed", json!({"index": index, "id": id, "error": describe(&e)}));
                        return;
                    }
                }
            }
            let c = ch.as_mut().expect("opened above");
            match download_one(c, index, id, &folder, flags, &mut p, &token).await {
                Ok(files) => {
                    p.done += 1;
                    p.send("item_done", json!({"index": index, "id": id, "files": files}));
                    break;
                }
                Err(Fail::Moved) if moves < MAX_MOVES => {
                    // open again through the link; the .part files say where to resume
                    moves += 1;
                    ch = None;
                    p.send("moved", json!({"index": index, "id": id}));
                }
                Err(Fail::Moved) => {
                    ch = None;
                    p.failed += 1;
                    p.send("item_error", json!({"index": index, "id": id, "error": "The connection kept changing."}));
                    break;
                }
                Err(Fail::Cancelled) => {
                    p.send("cancelled", json!({"index": index, "id": id}));
                    return;
                }
                Err(Fail::Item { msg, broken }) => {
                    if broken {
                        ch = None;
                    }
                    p.failed += 1;
                    p.send("item_error", json!({"index": index, "id": id, "error": msg}));
                    break;
                }
            }
        }
    }
    p.send("finished", json!({}));
}

struct Plan {
    name: String,
    temp: PathBuf,
    /// already complete on disk
    have: bool,
    size: Option<u64>,
}

/// The phone's answer before any data.
async fn reply(ch: &mut Channel, rid: u64, token: &CancellationToken) -> Result<Value, Fail> {
    loop {
        if let Frame::Json(v) = read(ch, token).await? {
            if v["rid"].as_u64() == Some(rid) {
                if v["t"] == "error" {
                    return Err(Fail::item(describe(&RpcError::from_reply(&v))));
                }
                return Ok(v);
            }
        }
    }
}

async fn download_one(
    ch: &mut Channel,
    index: usize,
    id: &str,
    folder: &Path,
    f: Flags,
    p: &mut Progress,
    token: &CancellationToken,
) -> Result<Vec<String>, Fail> {
    // the part list first: names decide what is already on disk
    let rid = next_rid();
    let base = json!({"op": "original", "id": id, "jpeg": f.jpeg, "live": f.live, "edited": f.edited});
    let mut op = base.clone();
    op["rid"] = json!(rid);
    op["meta_only"] = json!(true);
    send(ch, &wire::json(&op)).await?;
    let meta = reply(ch, rid, token).await?;
    let created = meta["created"].as_i64();
    let key = crate::cache::key(id, None);
    let mut plan = Vec::new();
    let mut skip = Map::new();
    for (i, part) in meta["parts"].as_array().cloned().unwrap_or_default().iter().enumerate() {
        let name = safe_name(part["name"].as_str().unwrap_or("photo"));
        let size = part["size"].as_u64();
        let temp = folder.join(format!("{name}.tetherly-{key}-{i}.part"));
        let existing = std::fs::metadata(folder.join(&name)).ok().map(|m| m.len());
        // complete when the size matches; a converted JPEG has no size up front, so any file counts
        let have = match (existing, size) {
            (Some(l), Some(s)) => l == s,
            (Some(l), None) => l > 0 && part["converted"].as_bool() == Some(true),
            _ => false,
        };
        if have {
            skip.insert(i.to_string(), json!(existing.unwrap_or(0)));
        } else if let Ok(m) = std::fs::metadata(&temp) {
            skip.insert(i.to_string(), json!(m.len()));
        }
        plan.push(Plan { name, temp, have, size });
    }
    let rid = next_rid();
    let mut op = base;
    op["rid"] = json!(rid);
    op["skip"] = Value::Object(skip);
    send(ch, &wire::json(&op)).await?;

    let mut files = Vec::new();
    let mut cur: Option<(usize, BufWriter<tokio::fs::File>, u64)> = None;
    loop {
        let fr = match read(ch, token).await {
            Ok(fr) => fr,
            Err(Fail::Cancelled) => {
                let _ = ch.write_all(&wire::json(&json!({"op": "cancel", "rid": rid}))).await;
                if let Some((_, mut w, _)) = cur.take() {
                    let _ = w.flush().await;
                }
                return Err(Fail::Cancelled);
            }
            Err(e) => {
                // keep what arrived: the next try resumes from it
                if let Some((_, mut w, _)) = cur.take() {
                    let _ = w.flush().await;
                }
                return Err(e);
            }
        };
        match fr {
            Frame::Data(d) => {
                let Some((i, w, bytes)) = cur.as_mut() else { continue };
                w.write_all(&d).await.map_err(|e| Fail::Item { msg: format!("Cannot write {}: {e}", plan[*i].name), broken: true })?;
                *bytes += d.len() as u64;
                p.tick(json!({"index": index, "id": id, "file": plan[*i].name, "bytes": bytes, "total": plan[*i].size}));
            }
            Frame::Json(v) => {
                if v["rid"].as_u64() != Some(rid) {
                    continue;
                }
                match v["t"].as_str().unwrap_or("") {
                    "progress" => {
                        p.send("icloud", json!({"index": index, "id": id, "fraction": v["fraction"]}));
                    }
                    "part" => {
                        let i = v["part"].as_u64().unwrap_or(0) as usize;
                        let Some(pl) = plan.get_mut(i) else { return Err(Fail::item("the phone sent an unknown part")) };
                        if let Some(n) = v["size"].as_u64() {
                            pl.size = Some(n);
                        }
                        if pl.have {
                            cur = None;
                            continue;
                        }
                        let offset = v["offset"].as_u64().unwrap_or(0);
                        let w = open_part(&pl.temp, offset).await.map_err(|e| Fail::Item { msg: format!("Cannot write {}: {e}", pl.name), broken: true })?;
                        cur = Some((i, w, offset));
                        p.send("running", json!({"index": index, "id": id, "file": pl.name, "bytes": offset, "total": pl.size}));
                    }
                    "part_end" => {
                        let i = v["part"].as_u64().unwrap_or(0) as usize;
                        let Some(pl) = plan.get(i) else { continue };
                        let path = if pl.have {
                            folder.join(&pl.name)
                        } else {
                            let Some((_, mut w, bytes)) = cur.take() else { continue };
                            w.flush().await.map_err(|e| Fail::item(format!("Cannot write {}: {e}", pl.name)))?;
                            drop(w);
                            if Some(bytes) != v["bytes"].as_u64() {
                                let _ = tokio::fs::remove_file(&pl.temp).await;
                                return Err(Fail::item(format!("{} arrived incomplete", pl.name)));
                            }
                            let to = free_name(folder, &pl.name);
                            tokio::fs::rename(&pl.temp, &to).await.map_err(|e| Fail::item(format!("Cannot save {}: {e}", to.display())))?;
                            if let Some(ms) = created {
                                set_mtime(&to, ms);
                            }
                            to
                        };
                        files.push(path.display().to_string());
                    }
                    "done" => return Ok(files),
                    "error" => {
                        let e = RpcError::from_reply(&v);
                        if let Some((_, mut w, _)) = cur.take() {
                            let _ = w.flush().await;
                        }
                        return Err(Fail::item(describe(&e)));
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn open_part(path: &Path, offset: u64) -> std::io::Result<BufWriter<tokio::fs::File>> {
    let mut f = tokio::fs::OpenOptions::new().create(true).write(true).truncate(false).open(path).await?;
    // the phone resumes where the PC asked; anything past that is dropped
    f.set_len(offset).await?;
    f.seek(SeekFrom::Start(offset)).await?;
    Ok(BufWriter::with_capacity(1 << 20, f))
}

/// The photo's date as the file's modified time, so folders sort by when it was taken.
fn set_mtime(p: &Path, ms: i64) {
    if ms <= 0 {
        return;
    }
    let t = UNIX_EPOCH + Duration::from_millis(ms as u64);
    if let Ok(f) = std::fs::File::options().write(true).open(p) {
        let _ = f.set_modified(t);
    }
}

// MARK: upload

struct Item {
    files: Vec<(PathBuf, &'static str)>,
}

const IMAGE: &[&str] = &["heic", "heif", "jpg", "jpeg", "png", "dng", "tif", "tiff", "gif", "webp", "avif"];
const VIDEO: &[&str] = &["mov", "mp4", "m4v"];

fn ext(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// One asset per file, except a photo and a .mov with the same name in the same folder: that
/// pair is a Live Photo.
fn group(paths: Vec<PathBuf>) -> Vec<Item> {
    let mut by_stem: HashMap<(PathBuf, String), Vec<PathBuf>> = HashMap::new();
    let mut order = Vec::new();
    for p in paths {
        let k = (p.parent().map(Path::to_path_buf).unwrap_or_default(), p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default());
        if !by_stem.contains_key(&k) {
            order.push(k.clone());
        }
        by_stem.entry(k).or_default().push(p);
    }
    let mut out = Vec::new();
    for k in order {
        let list = by_stem.remove(&k).unwrap_or_default();
        let images: Vec<_> = list.iter().filter(|p| IMAGE.contains(&ext(p).as_str())).collect();
        let movs: Vec<_> = list.iter().filter(|p| ext(p) == "mov").collect();
        if list.len() == 2 && images.len() == 1 && movs.len() == 1 {
            out.push(Item { files: vec![(images[0].clone(), "photo"), (movs[0].clone(), "paired_video")] });
            continue;
        }
        for p in list {
            let role = if VIDEO.contains(&ext(&p).as_str()) { "video" } else { "photo" };
            out.push(Item { files: vec![(p, role)] });
        }
    }
    out
}

pub fn upload(paths: Vec<String>, album: Option<String>) -> Result<u64, String> {
    let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    if let Some(bad) = paths.iter().find(|p| !p.is_file()) {
        return Err(format!("Not a file: {}", bad.display()));
    }
    let items = group(paths);
    if items.is_empty() {
        return Err("Nothing to upload.".into());
    }
    let token = CancellationToken::new();
    let job = register(&token);
    rt().spawn(async move {
        run_upload(job, items, album.filter(|a| !a.is_empty()), token).await;
        unregister(job);
    });
    Ok(job)
}

async fn run_upload(job: u64, items: Vec<Item>, album: Option<String>, token: CancellationToken) {
    let mut p = Progress { job, kind: "upload", count: items.len(), last: Instant::now(), done: 0, failed: 0 };
    p.send("started", json!({}));
    let mut ch: Option<Channel> = None;
    for (index, item) in items.iter().enumerate() {
        let mut moves = 0;
        loop {
            if token.is_cancelled() {
                p.send("cancelled", json!({}));
                return;
            }
            if ch.is_none() {
                let opened = if moves > 0 { reopen(&token).await } else { open().await };
                match opened {
                    Ok(c) => ch = Some(c),
                    Err(e) => {
                        p.send("failed", json!({"index": index, "error": describe(&e)}));
                        return;
                    }
                }
            }
            let c = ch.as_mut().expect("opened above");
            let file = item.files[0].0.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match upload_one(c, index, item, album.as_deref(), &mut p, &token).await {
                Ok(id) => {
                    p.done += 1;
                    p.send("item_done", json!({"index": index, "file": file, "id": id}));
                    break;
                }
                // the phone drops a half upload: send the item again
                Err(Fail::Moved) if moves < MAX_MOVES => {
                    moves += 1;
                    ch = None;
                    p.send("moved", json!({"index": index, "file": file}));
                }
                Err(Fail::Moved) => {
                    ch = None;
                    p.failed += 1;
                    p.send("item_error", json!({"index": index, "file": file, "error": "The connection kept changing."}));
                    break;
                }
                Err(Fail::Cancelled) => {
                    p.send("cancelled", json!({"index": index, "file": file}));
                    return;
                }
                Err(Fail::Item { msg, broken }) => {
                    if broken {
                        ch = None;
                    }
                    p.failed += 1;
                    p.send("item_error", json!({"index": index, "file": file, "error": msg}));
                    break;
                }
            }
        }
    }
    p.send("finished", json!({}));
}

async fn upload_one(ch: &mut Channel, index: usize, item: &Item, album: Option<&str>, p: &mut Progress, token: &CancellationToken) -> Result<String, Fail> {
    let mut files = Vec::new();
    let mut total = 0u64;
    for (path, role) in &item.files {
        let size = std::fs::metadata(path).map_err(|e| Fail::item(format!("Cannot read {}: {e}", path.display())))?.len();
        total += size;
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        files.push(json!({"name": name, "size": size, "role": role}));
    }
    let rid = next_rid();
    let mut op = json!({"op": "upload", "rid": rid, "files": files});
    if let Some(a) = album {
        op["album"] = json!(a);
    }
    send(ch, &wire::json(&op)).await?;
    let mut sent = 0u64;
    let mut buf = vec![0u8; wire::CHUNK];
    for (path, _) in &item.files {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let mut f = tokio::fs::File::open(path).await.map_err(|e| Fail::Item { msg: format!("Cannot read {}: {e}", path.display()), broken: true })?;
        let mut left = f.metadata().await.map(|m| m.len()).unwrap_or(0);
        while left > 0 {
            if token.is_cancelled() {
                // the phone expects the rest of the bytes: this channel is done
                return Err(Fail::Cancelled);
            }
            let want = (left as usize).min(buf.len());
            let n = f.read(&mut buf[..want]).await.map_err(|e| Fail::Item { msg: format!("Cannot read {}: {e}", path.display()), broken: true })?;
            if n == 0 {
                return Err(Fail::Item { msg: format!("{} changed while uploading", path.display()), broken: true });
            }
            send(ch, &wire::data(&buf[..n])).await?;
            left -= n as u64;
            sent += n as u64;
            p.tick(json!({"index": index, "file": name, "bytes": sent, "total": total}));
        }
    }
    p.send("saving", json!({"index": index, "bytes": sent, "total": total}));
    let v = reply(ch, rid, token).await?;
    Ok(v["id"].as_str().unwrap_or_default().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_and_free() {
        assert_eq!(safe_name("../a:b?.HEIC"), "a_b_.HEIC");
        assert_eq!(safe_name(" . "), "photo");
        let d = std::env::temp_dir().join(format!("photos-free-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("IMG_1.HEIC"), b"x").unwrap();
        assert_eq!(free_name(&d, "IMG_1.HEIC"), d.join("IMG_1 (2).HEIC"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn live_pairs_group_by_stem() {
        let g = group(vec![PathBuf::from("c:/x/IMG_1.HEIC"), PathBuf::from("c:/x/IMG_1.MOV"), PathBuf::from("c:/x/IMG_2.mp4")]);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].files.len(), 2);
        assert_eq!(g[0].files[1].1, "paired_video");
        assert_eq!(g[1].files[0].1, "video");
    }

    #[test]
    fn thumb_sizes_snap() {
        assert_eq!(crate::api::snap(200, false), 256);
        assert_eq!(crate::api::snap(5000, false), 1024);
        assert_eq!(crate::api::snap(1024, true), 256);
    }
}
