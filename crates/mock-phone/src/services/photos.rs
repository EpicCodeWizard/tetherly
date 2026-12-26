//! The `photos` service (`Sources/PhotosFeature`): `hello`, `albums`, `list`, `subscribe` (then
//! `changed`), `info`, `favorite`, `create_album`, `thumb` (one data frame, rendered at most four
//! at a time), `original` (parts, resumable with `skip`), `upload` and `cancel`. A made-up
//! library of drawn pictures (or the JPEGs of `photos_dir`), newest first.

use crate::data;
use crate::link::Accepted;
use crate::MockPhone;
use photos_ios::wire::{self, Frame};
use rand::Rng;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc, Semaphore};

#[derive(Clone, Debug)]
pub struct Item {
    pub id: String,
    pub kind: &'static str,
    pub created: i64,
    pub modified: i64,
    pub w: u32,
    pub h: u32,
    pub fav: bool,
    pub dur: f64,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub kind: &'static str,
    /// Ids in it (None: computed from the library: favorites, videos, live photos).
    pub members: Option<Vec<String>>,
}

pub struct Library {
    st: Mutex<LibState>,
    changes: broadcast::Sender<Value>,
    thumbs: Semaphore,
    cache: Mutex<(HashMap<(String, u32), Arc<Vec<u8>>>, VecDeque<(String, u32)>)>,
    files: Vec<PathBuf>,
    original_px: u32,
    video_bytes: u64,
    thumb_ms: u64,
}

struct LibState {
    /// Newest first.
    items: Vec<Item>,
    albums: Vec<Album>,
    next: usize,
}

const BASE_MS: i64 = 1_766_000_000_000;

impl Library {
    pub fn new(m: &crate::config::Config) -> Arc<Library> {
        let mut r = data::rng(m.seed, 99);
        let mut items = Vec::with_capacity(m.photos);
        for n in 0..m.photos {
            items.push(Self::item(&mut r, n, BASE_MS - (n as i64) * 3_600_000 * 7));
        }
        let pick = |every: usize, off: usize| -> Vec<String> { items.iter().enumerate().filter(|(i, _)| i % every == off).map(|(_, it)| it.id.clone()).collect() };
        let albums = vec![
            Album { id: "MOCK-ALBUM-TRIP/L0/040".into(), title: "Road Trip".into(), kind: "user", members: Some(pick(9, 1)) },
            Album { id: "MOCK-ALBUM-FAMILY/L0/040".into(), title: "Family".into(), kind: "user", members: Some(pick(13, 4)) },
            Album { id: "MOCK-ALBUM-PETS/L0/040".into(), title: "Pets".into(), kind: "user", members: Some(pick(21, 2)) },
            Album { id: "MOCK-ALBUM-SHARED/L0/040".into(), title: "Shared Album".into(), kind: "shared", members: Some(pick(31, 7)) },
        ];
        let files = m
            .photos_dir
            .as_ref()
            .and_then(|d| std::fs::read_dir(d).ok())
            .map(|rd| {
                let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("jpg") || x.eq_ignore_ascii_case("jpeg"))).collect();
                v.sort();
                v
            })
            .unwrap_or_default();
        Arc::new(Library {
            st: Mutex::new(LibState { items, albums, next: m.photos }),
            changes: broadcast::channel(64).0,
            thumbs: Semaphore::new(4),
            cache: Mutex::default(),
            files,
            original_px: m.original_px.max(64),
            video_bytes: m.video_bytes,
            thumb_ms: m.thumb_ms,
        })
    }

    fn item(r: &mut impl Rng, n: usize, created: i64) -> Item {
        let roll = r.gen_range(0..100);
        let kind = if roll < 12 { "video" } else if roll < 30 { "live" } else { "photo" };
        let (w, h) = if r.gen_bool(0.7) { (4032, 3024) } else { (3024, 4032) };
        let ext = match kind {
            "video" => "MOV",
            _ => "HEIC",
        };
        Item {
            id: format!("MOCK-{n:06}-0000-4000-8000-000000000000/L0/001"),
            kind,
            created,
            modified: created + 1000,
            w: if kind == "video" { 1920 } else { w },
            h: if kind == "video" { 1080 } else { h },
            fav: n % 17 == 3,
            dur: if kind == "video" { r.gen_range(3.0..90.0) } else { 0.0 },
            name: format!("IMG_{:04}.{ext}", 1000 + n % 9000),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LibState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// `n` new photos at the top, announced with `changed`.
    pub fn add(&self, n: usize) -> Vec<String> {
        let mut st = self.lock();
        let mut r = rand::thread_rng();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(BASE_MS);
        let mut ids = Vec::new();
        for _ in 0..n {
            let k = st.next;
            st.next += 1;
            let it = Self::item(&mut r, k, now);
            ids.push(it.id.clone());
            st.items.insert(0, it);
        }
        drop(st);
        let _ = self.changes.send(json!({"t": "changed", "inserted": ids, "removed": [], "changed": [], "albums": [""]}));
        ids
    }

    /// The `n` newest are deleted.
    pub fn remove(&self, n: usize) -> Vec<String> {
        let mut st = self.lock();
        let n = n.min(st.items.len());
        let ids: Vec<String> = st.items.drain(..n).map(|i| i.id).collect();
        drop(st);
        let _ = self.changes.send(json!({"t": "changed", "inserted": [], "removed": ids, "changed": [], "albums": [""]}));
        ids
    }

    fn album_items(&self, st: &LibState, album: &str) -> Option<Vec<Item>> {
        let by: HashMap<&str, &Item> = st.items.iter().map(|i| (i.id.as_str(), i)).collect();
        Some(match album {
            "" => st.items.clone(),
            "MOCK-SMART-FAVORITES" => st.items.iter().filter(|i| i.fav).cloned().collect(),
            "MOCK-SMART-VIDEOS" => st.items.iter().filter(|i| i.kind == "video").cloned().collect(),
            "MOCK-SMART-LIVE" => st.items.iter().filter(|i| i.kind == "live").cloned().collect(),
            a => {
                let al = st.albums.iter().find(|x| x.id == a)?;
                al.members.as_ref()?.iter().filter_map(|id| by.get(id.as_str()).map(|i| (*i).clone())).collect()
            }
        })
    }

    fn albums(&self) -> Value {
        let st = self.lock();
        let entry = |id: &str, title: &str, kind: &str, items: Vec<Item>| {
            let mut o = json!({"id": id, "title": title, "kind": kind, "count": items.len()});
            if let Some(f) = items.first() {
                o["cover"] = json!({"id": f.id, "modified": f.modified});
            }
            o
        };
        let mut out = vec![entry("", "Library", "library", st.items.clone())];
        for (id, title) in [("MOCK-SMART-FAVORITES", "Favorites"), ("MOCK-SMART-VIDEOS", "Videos"), ("MOCK-SMART-LIVE", "Live Photos")] {
            let items = self.album_items(&st, id).unwrap_or_default();
            if !items.is_empty() {
                out.push(entry(id, title, "smart", items));
            }
        }
        for a in &st.albums {
            out.push(entry(&a.id, &a.title, a.kind, self.album_items(&st, &a.id).unwrap_or_default()));
        }
        Value::Array(out)
    }

    fn item_json(i: &Item) -> Value {
        let mut o = json!({"id": i.id, "kind": i.kind, "created": i.created, "modified": i.modified, "w": i.w, "h": i.h, "fav": i.fav});
        if i.kind == "video" {
            o["dur"] = json!(i.dur);
        }
        o
    }

    fn find(&self, id: &str) -> Option<Item> {
        self.lock().items.iter().find(|i| i.id == id).cloned()
    }

    /// A JPEG of `id` with its long side `px` (from `photos_dir` when set).
    fn picture(&self, id: &str, px: u32, w: u32, h: u32) -> Arc<Vec<u8>> {
        let key = (id.to_string(), px);
        if let Some(b) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).0.get(&key) {
            return b.clone();
        }
        let bytes = if !self.files.is_empty() {
            let f = &self.files[(data::hash(id) as usize) % self.files.len()];
            std::fs::read(f).unwrap_or_default()
        } else {
            let (tw, th) = if w >= h { (px, (px as u64 * h as u64 / w.max(1) as u64) as u32) } else { ((px as u64 * w as u64 / h.max(1) as u64) as u32, px) };
            data::jpeg(id, tw.max(1), th.max(1), if px > 600 { 85 } else { 75 })
        };
        let b = Arc::new(bytes);
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        // a few thousand thumbnails, a few originals
        let cap = if px > 600 { 4 } else { 4000 };
        if c.1.iter().filter(|(_, p)| (*p > 600) == (px > 600)).count() >= cap {
            if let Some(pos) = c.1.iter().position(|(_, p)| (*p > 600) == (px > 600)) {
                if let Some(old) = c.1.remove(pos) {
                    c.0.remove(&old);
                }
            }
        }
        c.0.insert(key.clone(), b.clone());
        c.1.push_back(key);
        b
    }
}

/// Thumbnail sizes the phone renders (it snaps the PC's ask up).
fn snap(px: u32) -> u32 {
    [128, 256, 384, 512, 768].into_iter().find(|&s| s >= px).unwrap_or(768)
}

pub fn handler(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let lib = m.photos.clone();
        tokio::spawn(session(lib, a));
    }
}

async fn session(lib: Arc<Library>, a: Accepted) {
    let (mut rd, mut wr) = tokio::io::split(a.io);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let writer = tokio::spawn(async move {
        while let Some(b) = rx.recv().await {
            if wr.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    let cancelled: Arc<Mutex<HashSet<u64>>> = Arc::default();
    let mut push: Option<tokio::task::JoinHandle<()>> = None;
    // an upload in progress: (rid, bytes left, names)
    let mut upload: Option<(u64, u64, Vec<String>)> = None;
    let reply = |tx: &mpsc::UnboundedSender<Vec<u8>>, v: Value| {
        let _ = tx.send(wire::json(&v));
    };
    loop {
        let m = match wire::read(&mut rd).await {
            Ok(Some(Frame::Json(m))) => m,
            Ok(Some(Frame::Data(d))) => {
                if let Some((rid, left, names)) = upload.as_mut() {
                    *left = left.saturating_sub(d.len() as u64);
                    if *left == 0 {
                        let ids = lib.add(1);
                        let _ = names;
                        reply(&tx, json!({"t": "uploaded", "rid": *rid, "id": ids[0]}));
                        upload = None;
                    }
                }
                continue;
            }
            _ => break,
        };
        let rid = m["rid"].as_u64().unwrap_or(0);
        match m["op"].as_str().unwrap_or("") {
            "hello" => reply(&tx, json!({"t": "hello", "rid": rid, "v": 2, "access": "full", "on": true})),
            "cancel" => {
                cancelled.lock().unwrap_or_else(|e| e.into_inner()).insert(rid);
            }
            "albums" => reply(&tx, json!({"t": "albums", "rid": rid, "albums": lib.albums()})),
            "list" => {
                let album = m["album"].as_str().unwrap_or("").to_string();
                let offset = m["offset"].as_u64().unwrap_or(0) as usize;
                let limit = (m["limit"].as_u64().unwrap_or(200) as usize).min(2000);
                let st = lib.lock();
                match lib.album_items(&st, &album) {
                    Some(items) => {
                        let lo = offset.min(items.len());
                        let hi = (lo + limit).min(items.len());
                        let page: Vec<Value> = items[lo..hi].iter().map(Library::item_json).collect();
                        reply(&tx, json!({"t": "list", "rid": rid, "total": items.len(), "offset": lo, "items": page}));
                    }
                    None => reply(&tx, json!({"t": "error", "rid": rid, "code": "gone", "msg": "no such album"})),
                }
            }
            "subscribe" => {
                reply(&tx, json!({"t": "subscribed", "rid": rid}));
                if push.is_none() {
                    let mut ch = lib.changes.subscribe();
                    let tx = tx.clone();
                    push = Some(tokio::spawn(async move {
                        loop {
                            match ch.recv().await {
                                Ok(v) => {
                                    if tx.send(wire::json(&v)).is_err() {
                                        return;
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    let _ = tx.send(wire::json(&json!({"t": "changed", "reset": true, "albums": [""]})));
                                }
                                Err(_) => return,
                            }
                        }
                    }));
                }
            }
            "info" => {
                let id = m["id"].as_str().unwrap_or("");
                match lib.find(id) {
                    Some(i) => reply(
                        &tx,
                        json!({"t": "info", "rid": rid, "id": i.id, "name": i.name, "size": est_size(&i, lib.video_bytes), "make": "Apple", "model": "iPhone 15 Pro",
                            "lens": "iPhone 15 Pro back triple camera 6.86mm f/1.78", "focal": 24, "iso": 64, "aperture": 1.78, "exposure": 0.008,
                            "lat": 37.3349, "lon": -122.009, "place": "Example City"}),
                    ),
                    None => reply(&tx, json!({"t": "error", "rid": rid, "code": "gone", "msg": "no such asset"})),
                }
            }
            "favorite" => {
                let id = m["id"].as_str().unwrap_or("").to_string();
                let on = m["on"].as_bool().unwrap_or(false);
                let found = {
                    let mut st = lib.lock();
                    st.items.iter_mut().find(|i| i.id == id).map(|i| {
                        i.fav = on;
                        i.modified += 1;
                    })
                };
                if found.is_some() {
                    reply(&tx, json!({"t": "favorite", "rid": rid, "id": id, "fav": on}));
                    let _ = lib.changes.send(json!({"t": "changed", "inserted": [], "removed": [], "changed": [id], "albums": ["", "MOCK-SMART-FAVORITES"]}));
                } else {
                    reply(&tx, json!({"t": "error", "rid": rid, "code": "gone", "msg": "no such asset"}));
                }
            }
            "create_album" => {
                let title = m["title"].as_str().unwrap_or("").trim().to_string();
                if title.is_empty() {
                    reply(&tx, json!({"t": "error", "rid": rid, "code": "failed", "msg": "the album needs a name"}));
                } else {
                    let id = format!("MOCK-ALBUM-{}/L0/040", data::hash(&title));
                    lib.lock().albums.push(Album { id: id.clone(), title: title.clone(), kind: "user", members: Some(vec![]) });
                    reply(&tx, json!({"t": "album", "rid": rid, "id": id, "title": title}));
                    let _ = lib.changes.send(json!({"t": "changed", "album_list": true, "albums": []}));
                }
            }
            "thumb" => {
                let (lib, tx, cancelled) = (lib.clone(), tx.clone(), cancelled.clone());
                tokio::spawn(async move {
                    let id = m["id"].as_str().unwrap_or("").to_string();
                    let px = snap(m["px"].as_u64().unwrap_or(256) as u32);
                    let _permit = lib.thumbs.acquire().await;
                    if cancelled.lock().unwrap_or_else(|e| e.into_inner()).remove(&rid) {
                        let _ = tx.send(wire::json(&json!({"t": "error", "rid": rid, "msg": "cancelled", "code": "cancelled"})));
                        return;
                    }
                    let Some(it) = lib.find(&id) else {
                        let _ = tx.send(wire::json(&json!({"t": "error", "rid": rid, "msg": "no such asset", "code": "gone"})));
                        return;
                    };
                    if lib.thumb_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(lib.thumb_ms)).await;
                    }
                    let l2 = lib.clone();
                    let jpg = tokio::task::spawn_blocking(move || l2.picture(&it.id, px, it.w, it.h)).await.unwrap_or_default();
                    let (w, h) = if it.w >= it.h { (px, px * it.h / it.w.max(1)) } else { (px * it.w / it.h.max(1), px) };
                    let mut b = wire::json(&json!({"t": "thumb", "rid": rid, "w": w, "h": h, "px": px, "data": true}));
                    b.extend(wire::data(&jpg));
                    let _ = tx.send(b);
                });
            }
            "original" => {
                let (lib, tx, cancelled) = (lib.clone(), tx.clone(), cancelled.clone());
                // one original at a time per channel, as the phone: in order on this task
                original(&lib, &tx, &cancelled, rid, &m).await;
            }
            "upload" => {
                let files = m["files"].as_array().cloned().unwrap_or_default();
                let total: u64 = files.iter().filter_map(|f| f["size"].as_u64()).sum();
                let names = files.iter().filter_map(|f| f["name"].as_str().map(String::from)).collect();
                if total == 0 {
                    let ids = lib.add(1);
                    reply(&tx, json!({"t": "uploaded", "rid": rid, "id": ids[0]}));
                } else {
                    upload = Some((rid, total, names));
                }
            }
            op => reply(&tx, json!({"t": "error", "rid": rid, "code": "unknown", "msg": format!("unknown op {op}")})),
        }
    }
    if let Some(p) = push {
        p.abort();
    }
    drop(tx);
    let _ = writer.await;
}

fn est_size(i: &Item, video: u64) -> u64 {
    match i.kind {
        "video" => video,
        _ => 2_400_000 + data::hash(&i.id) % 1_500_000,
    }
}

/// `meta`, then each part: `part`, its bytes in 256 KB data frames from `skip`, `part_end`; `done`.
async fn original(lib: &Arc<Library>, tx: &mpsc::UnboundedSender<Vec<u8>>, cancelled: &Arc<Mutex<HashSet<u64>>>, rid: u64, m: &Value) {
    let id = m["id"].as_str().unwrap_or("").to_string();
    let Some(it) = lib.find(&id) else {
        let _ = tx.send(wire::json(&json!({"t": "error", "rid": rid, "code": "gone", "msg": "no such asset"})));
        return;
    };
    let stem = it.name.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or(it.name.clone());
    let l2 = lib.clone();
    let (iid, w, h, px) = (it.id.clone(), it.w, it.h, lib.original_px);
    let photo = move || l2.picture(&iid, px, w, h);
    // (name, bytes) per part; the picture is a JPEG whatever the name says
    let parts: Vec<(String, Arc<Vec<u8>>)> = match it.kind {
        "video" => vec![(it.name.clone(), Arc::new(data::filler(data::hash(&it.id), lib.video_bytes as usize)))],
        "live" => {
            let jpg = tokio::task::spawn_blocking(photo).await.unwrap_or_default();
            vec![(format!("{stem}.JPG"), jpg), (format!("{stem}.MOV"), Arc::new(data::filler(data::hash(&it.id), (lib.video_bytes / 4) as usize)))]
        }
        _ => vec![(format!("{stem}.JPG"), tokio::task::spawn_blocking(photo).await.unwrap_or_default())],
    };
    let meta_parts: Vec<Value> = parts.iter().enumerate().map(|(i, (n, b))| json!({"part": i, "name": n, "size": b.len(), "converted": false})).collect();
    let _ = tx.send(wire::json(&json!({"t": "meta", "rid": rid, "id": it.id, "kind": it.kind, "created": it.created, "parts": meta_parts})));
    if m["meta_only"].as_bool() == Some(true) {
        return;
    }
    for (i, (name, bytes)) in parts.iter().enumerate() {
        let skip = m["skip"][i.to_string()].as_u64().unwrap_or(0) as usize;
        let skip = skip.min(bytes.len());
        let _ = tx.send(wire::json(&json!({"t": "part", "rid": rid, "part": i, "name": name, "size": bytes.len(), "offset": skip})));
        for c in bytes[skip..].chunks(wire::CHUNK) {
            if cancelled.lock().unwrap_or_else(|e| e.into_inner()).remove(&rid) {
                let _ = tx.send(wire::json(&json!({"t": "error", "rid": rid, "code": "cancelled", "msg": "cancelled"})));
                return;
            }
            if tx.send(wire::data(c)).is_err() {
                return;
            }
            // let the channel drain: the unbounded queue would otherwise hold the whole file
            tokio::task::yield_now().await;
        }
        let _ = tx.send(wire::json(&json!({"t": "part_end", "rid": rid, "part": i, "bytes": bytes.len()})));
    }
    let _ = tx.send(wire::json(&json!({"t": "done", "rid": rid})));
}
