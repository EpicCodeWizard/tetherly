//! The PC's copy of the phone's contacts: in memory, with `contacts.json` (records and sync
//! tokens) and `photos\<hash of id>` thumbnails in its directory. Every applied batch is
//! broadcast as a [`Change`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use contacts_ios::record::{digits, number_key};
use contacts_ios::wire::{fnv64, Photo, Token};
use contacts_ios::Record;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

const CACHE: &str = "contacts.json";
const CACHE_VERSION: u32 = 1;
/// More ids than this in one change are sent as `reset` (the UI reloads its page).
const MAX_IDS: usize = 500;
/// Thumbnail files written at once ([`Store::put_photos`]). A first sync of 750 thumbnails took
/// about 1.1 s with four writers and about 2.2 s with one; eight were no faster than four.
const PHOTO_WRITERS: usize = 4;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Showing the cache; the phone is not reachable (or the feature is off).
    #[default]
    Offline,
    Syncing,
    /// In step with the phone; changes arrive as they happen.
    Live,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SyncState {
    pub phase: Phase,
    /// Why it is offline or failed, for the UI.
    pub message: Option<String>,
    /// `wired`, `wifi` or `bluetooth` while connected.
    pub transport: Option<String>,
    /// Thumbnails are still coming.
    pub photos_pending: bool,
}

/// Payload of `contacts://changed`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Change {
    pub upserted: Vec<String>,
    pub deleted: Vec<String>,
    /// New, changed or removed thumbnails.
    pub photos: Vec<String>,
    /// Too many ids to list: reload whatever is shown.
    pub reset: bool,
    pub total: usize,
    pub state: SyncState,
}

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    v: u32,
    #[serde(default)]
    token: Token,
    #[serde(default)]
    photo_token: Token,
    #[serde(default)]
    photos: HashMap<String, u64>,
    #[serde(default)]
    records: Vec<Record>,
}

struct Row {
    key: String,
    id: String,
    haystack: String,
}

#[derive(Default)]
struct Index {
    sorted: Vec<Row>,
    /// `number_key` to (id, display name, the number's label).
    numbers: HashMap<String, (String, String, String)>,
}

#[derive(Default)]
struct Inner {
    token: Token,
    photo_token: Token,
    records: HashMap<String, Record>,
    photos: HashMap<String, u64>,
    index: Option<Arc<Index>>,
    /// Bumped whenever `records` changes, so an index built meanwhile is not kept.
    records_gen: u64,
    state: SyncState,
    /// Ids seen since a full `begin`; None outside a full list.
    seen: Option<HashSet<String>>,
    seen_photos: Option<HashSet<String>>,
}

pub struct Store {
    dir: PathBuf,
    inner: RwLock<Inner>,
    tx: broadcast::Sender<Change>,
    resync: tokio::sync::Notify,
    /// Saves write in the order they read the store.
    saving: std::sync::Mutex<()>,
}

fn photo_file(dir: &Path, id: &str) -> PathBuf {
    dir.join("photos").join(format!("{:016x}", fnv64(id.as_bytes())))
}

impl Store {
    /// Loads the cache in `dir` (an empty store when there is none or it does not parse).
    pub fn open(dir: impl Into<PathBuf>) -> Store {
        let dir = dir.into();
        let file: CacheFile = std::fs::read(dir.join(CACHE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .filter(|c: &CacheFile| c.v == CACHE_VERSION)
            .unwrap_or_default();
        let inner = Inner {
            token: file.token,
            photo_token: file.photo_token,
            records: file.records.into_iter().map(|r| (r.i.clone(), r)).collect(),
            photos: file.photos,
            ..Default::default()
        };
        Store { dir, inner: RwLock::new(inner), tx: broadcast::channel(256).0, resync: tokio::sync::Notify::new(), saving: Default::default() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.tx.subscribe()
    }

    /// Forgets both tokens, so the next sync sends everything; an open sync reconnects.
    pub fn request_resync(&self) {
        {
            let mut g = self.write();
            g.token = Token::default();
            g.photo_token = Token::default();
        }
        self.resync.notify_one();
    }

    /// Reconnects the open sync with the tokens kept, so the phone sends only what changed.
    pub fn request_sync(&self) {
        self.resync.notify_one();
    }

    pub async fn resync_requested(&self) {
        self.resync.notified().await
    }

    pub fn token(&self) -> Token {
        self.read().token.clone()
    }

    pub fn photo_token(&self) -> Token {
        self.read().photo_token.clone()
    }

    pub fn len(&self) -> usize {
        self.read().records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn state(&self) -> SyncState {
        self.read().state.clone()
    }

    pub fn get(&self, id: &str) -> Option<Record> {
        self.read().records.get(id).cloned()
    }

    /// The thumbnail bytes, when the PC has them.
    pub fn photo(&self, id: &str) -> Option<Vec<u8>> {
        if !self.read().photos.contains_key(id) {
            return None;
        }
        std::fs::read(photo_file(&self.dir, id)).ok().filter(|b| !b.is_empty())
    }

    pub fn has_photo(&self, id: &str) -> bool {
        self.read().photos.contains_key(id)
    }

    fn emit(&self, mut c: Change) {
        if c.upserted.len() + c.deleted.len() + c.photos.len() > MAX_IDS {
            c = Change { reset: true, ..Change::default() };
        }
        let g = self.read();
        c.total = g.records.len();
        c.state = g.state.clone();
        drop(g);
        let _ = self.tx.send(c);
    }

    pub fn set_state(&self, state: SyncState) {
        {
            let mut g = self.write();
            if g.state == state {
                return;
            }
            g.state = state;
        }
        self.emit(Change::default());
    }

    pub fn update_state(&self, f: impl FnOnce(&mut SyncState)) {
        let mut s = self.state();
        f(&mut s);
        self.set_state(s);
    }

    // list channel

    pub fn begin_list(&self, full: bool) {
        self.write().seen = full.then(HashSet::new);
    }

    pub fn upsert(&self, records: Vec<Record>) {
        let mut ids = Vec::with_capacity(records.len());
        {
            let mut g = self.write();
            for r in records {
                if let Some(seen) = g.seen.as_mut() {
                    seen.insert(r.i.clone());
                }
                if g.records.get(&r.i) == Some(&r) {
                    continue;
                }
                ids.push(r.i.clone());
                g.records.insert(r.i.clone(), r);
            }
            if !ids.is_empty() {
                g.index = None;
                g.records_gen += 1;
            }
        }
        if !ids.is_empty() {
            self.emit(Change { upserted: ids, ..Default::default() });
        }
    }

    pub fn delete(&self, ids: Vec<String>) {
        let gone = self.remove(ids);
        if !gone.is_empty() {
            self.emit(Change { deleted: gone, ..Default::default() });
        }
    }

    /// Forgets the phone: every record, thumbnail and sync token, in memory and on disk (the
    /// next sync is a full one, as on a fresh install).
    pub fn clear(&self) {
        {
            let mut g = self.write();
            let next = g.records_gen + 1;
            *g = Inner { records_gen: next, ..Default::default() };
        }
        let _ = std::fs::remove_dir_all(self.dir.join("photos"));
        let _ = std::fs::remove_file(self.dir.join(CACHE));
        self.emit(Change { reset: true, ..Default::default() });
    }

    fn remove(&self, ids: Vec<String>) -> Vec<String> {
        let mut gone = Vec::new();
        let mut g = self.write();
        for id in ids {
            if g.records.remove(&id).is_some() {
                g.index = None;
                g.records_gen += 1;
                if g.photos.remove(&id).is_some() {
                    let _ = std::fs::remove_file(photo_file(&self.dir, &id));
                }
                gone.push(id);
            }
        }
        gone
    }

    /// The end of a list batch: a full list drops what it did not name; the token is saved.
    pub fn end_list(&self, token: Token) {
        let stale: Vec<String> = {
            let mut g = self.write();
            g.token = token;
            match g.seen.take() {
                Some(seen) => g.records.keys().filter(|id| !seen.contains(*id)).cloned().collect(),
                None => Vec::new(),
            }
        };
        let gone = self.remove(stale);
        self.save();
        if !gone.is_empty() {
            self.emit(Change { deleted: gone, ..Default::default() });
        }
    }

    // thumbnail channel

    pub fn begin_photos(&self, full: bool) {
        self.write().seen_photos = full.then(HashSet::new);
    }

    /// Writes (or removes) one thumbnail; returns whether anything changed.
    pub fn put_photo(&self, p: Photo) -> bool {
        !self.put_photos(vec![p]).is_empty()
    }

    /// [`Store::put_photo`] for many at once, their files written side by side (a new file costs
    /// 1 to 2 ms on Windows whatever its size). Returns the ids that changed, in order. Blocks on
    /// the disk: call it from a blocking thread.
    pub fn put_photos(&self, mut photos: Vec<Photo>) -> Vec<String> {
        let mut changed = Vec::new();
        while !photos.is_empty() {
            // an id named twice: its later photo waits for the earlier one to be on disk
            let cut = {
                let mut ids = HashSet::new();
                photos.iter().position(|p| !ids.insert(p.id.as_str())).unwrap_or(photos.len())
            };
            let later = photos.split_off(cut);
            changed.extend(self.put_distinct(photos));
            photos = later;
        }
        changed
    }

    /// `batch` names each id once.
    fn put_distinct(&self, batch: Vec<Photo>) -> Vec<String> {
        #[derive(Clone, Copy)]
        enum Todo {
            Remove { had: bool },
            /// `known`: the store has this hash, so only a missing file is written again.
            Write { known: bool },
        }
        let todo: Vec<Todo> = {
            let mut g = self.write();
            batch
                .iter()
                .map(|p| {
                    if let Some(seen) = g.seen_photos.as_mut() {
                        seen.insert(p.id.clone());
                    }
                    if p.bytes.is_empty() {
                        Todo::Remove { had: g.photos.remove(&p.id).is_some() }
                    } else {
                        Todo::Write { known: g.photos.get(&p.id) == Some(&p.hash) }
                    }
                })
                .collect()
        };
        if todo.iter().any(|t| matches!(t, Todo::Write { .. })) {
            let _ = std::fs::create_dir_all(self.dir.join("photos"));
        }
        // (changed, written)
        let one = |p: &Photo, t: Todo| -> (bool, bool) {
            let path = photo_file(&self.dir, &p.id);
            match t {
                Todo::Remove { had } => {
                    let _ = std::fs::remove_file(path);
                    (had, false)
                }
                Todo::Write { known } if known && path.exists() => (false, false),
                Todo::Write { .. } => {
                    let ok = write_file_atomic(&path, &p.bytes).is_ok();
                    (ok, ok)
                }
            }
        };
        let mut done = vec![(false, false); batch.len()];
        let per = batch.len().div_ceil(PHOTO_WRITERS).max(1);
        if batch.len() <= per {
            for ((p, t), d) in batch.iter().zip(&todo).zip(&mut done) {
                *d = one(p, *t);
            }
        } else {
            let one = &one;
            std::thread::scope(|sc| {
                for ((ps, ts), ds) in batch.chunks(per).zip(todo.chunks(per)).zip(done.chunks_mut(per)) {
                    sc.spawn(move || {
                        for ((p, t), d) in ps.iter().zip(ts).zip(ds) {
                            *d = one(p, *t);
                        }
                    });
                }
            });
        }
        let mut changed = Vec::new();
        let mut g = self.write();
        for (p, (ch, written)) in batch.into_iter().zip(done) {
            if written {
                g.photos.insert(p.id.clone(), p.hash);
            }
            if ch {
                changed.push(p.id);
            }
        }
        changed
    }

    pub fn photos_changed(&self, ids: Vec<String>) {
        if !ids.is_empty() {
            self.emit(Change { photos: ids, ..Default::default() });
        }
    }

    pub fn end_photos(&self, token: Token) {
        let stale: Vec<String> = {
            let mut g = self.write();
            g.photo_token = token;
            let stale: Vec<String> = match g.seen_photos.take() {
                Some(seen) => g.photos.keys().filter(|id| !seen.contains(*id)).cloned().collect(),
                None => Vec::new(),
            };
            for id in &stale {
                g.photos.remove(id);
            }
            stale
        };
        for id in &stale {
            let _ = std::fs::remove_file(photo_file(&self.dir, id));
        }
        self.save();
        self.photos_changed(stale);
    }

    /// Writes `contacts.json`; failures leave the old file (the next sync sends it all again).
    pub fn save(&self) {
        let _turn = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        // the file is written outside the lock: a list query right after a sync must not wait for the disk
        let bytes = {
            let g = self.read();
            let mut records: Vec<&Record> = g.records.values().collect();
            records.sort_by(|a, b| a.i.cmp(&b.i));
            #[derive(Serialize)]
            struct Out<'a> {
                v: u32,
                token: &'a Token,
                photo_token: &'a Token,
                photos: &'a HashMap<String, u64>,
                records: Vec<&'a Record>,
            }
            let out = Out { v: CACHE_VERSION, token: &g.token, photo_token: &g.photo_token, photos: &g.photos, records };
            serde_json::to_vec(&out)
        };
        if let Ok(b) = bytes {
            let _ = write_atomic(&self.dir.join(CACHE), &b);
        }
    }

    /// Built under the read lock, so a query never waits behind a save that is reading the
    /// store; kept only when nothing changed and the write lock is free right away.
    fn index(&self) -> Arc<Index> {
        let (i, seen_gen) = {
            let g = self.read();
            if let Some(i) = g.index.clone() {
                return i;
            }
            (Arc::new(build_index(&g)), g.records_gen)
        };
        if let Ok(mut g) = self.inner.try_write() {
            if g.records_gen == seen_gen && g.index.is_none() {
                g.index = Some(i.clone());
            }
        }
        i
    }

    /// Ids in list order matching every word of `query` (name, company, email, address, or
    /// three or more digits of a number), then `offset`/`limit` applied. Returns (matching, page).
    pub fn search(&self, query: &str, offset: usize, limit: usize) -> (usize, Vec<String>) {
        let idx = self.index();
        let words: Vec<(String, String)> = query
            .split_whitespace()
            .map(|w| (w.to_lowercase(), digits(w)))
            .collect();
        let hit = |r: &Row| {
            words.iter().all(|(w, d)| r.haystack.contains(w.as_str()) || (d.len() >= 3 && r.haystack.contains(d.as_str())))
        };
        let mut total = 0;
        let mut page = Vec::new();
        for r in idx.sorted.iter().filter(|r| hit(r)) {
            if total >= offset && page.len() < limit {
                page.push(r.id.clone());
            }
            total += 1;
        }
        (total, page)
    }

    /// Loads the number index now, so a call's first lookup is a map hit.
    pub fn warm(&self) {
        let _ = self.index();
    }

    /// The contact name for a caller's number, if one of the PC's contacts has it.
    pub fn name_for_number(&self, number: &str) -> Option<String> {
        let k = number_key(number)?;
        self.index().numbers.get(&k).map(|(_, n, _)| n.clone())
    }

    /// (contact id, display name, the number's label) for a number.
    pub fn contact_for_number(&self, number: &str) -> Option<(String, String, String)> {
        let k = number_key(number)?;
        self.index().numbers.get(&k).cloned()
    }
}

fn build_index(g: &Inner) -> Index {
    let mut sorted: Vec<Row> = g
        .records
        .values()
        .map(|r| {
            let phones: Vec<String> = r.t.iter().map(|l| digits(&l.1)).collect();
            Row { key: r.sort_key(), id: r.i.clone(), haystack: format!("{}\n{}", r.haystack(), phones.join("\n")) }
        })
        .collect();
    // nameless cards last, as on the phone
    sorted.sort_by(|a, b| (a.key.is_empty(), &a.key, &a.id).cmp(&(b.key.is_empty(), &b.key, &b.id)));
    let mut numbers = HashMap::new();
    for row in &sorted {
        let r = &g.records[&row.id];
        for l in &r.t {
            if let Some(k) = number_key(&l.1) {
                numbers.entry(k).or_insert_with(|| (r.i.clone(), r.display_name(), l.0.clone()));
            }
        }
    }
    Index { sorted, numbers }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    write_file_atomic(path, bytes)
}

/// [`write_atomic`] into a folder that is there.
fn write_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use contacts_ios::Labeled;

    fn rec(id: &str, given: &str, family: &str, phone: &str) -> Record {
        Record {
            i: id.into(),
            g: given.into(),
            f: family.into(),
            t: if phone.is_empty() { vec![] } else { vec![Labeled("Mobile".into(), phone.into())] },
            ..Default::default()
        }
    }

    #[test]
    fn full_list_replaces_and_cache_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path());
        let mut rx = s.subscribe();
        s.begin_list(true);
        s.upsert(vec![rec("1", "Anna", "Bell", "+44 20 7946 0018"), rec("2", "Carl", "Dunn", ""), rec("3", "Eve", "Adams", "")]);
        s.end_list(Token { e: Some("E".into()), g: 3 });
        assert_eq!(rx.try_recv().unwrap().upserted.len(), 3);
        assert!(s.put_photo(Photo { id: "1".into(), hash: 9, bytes: vec![1, 2, 3] }));
        assert!(!s.put_photo(Photo { id: "1".into(), hash: 9, bytes: vec![1, 2, 3] }), "same hash is not rewritten");
        s.end_photos(Token { e: Some("E".into()), g: 3 });

        // second full list without 2
        s.begin_list(true);
        s.upsert(vec![rec("1", "Anna", "Bell", "+44 20 7946 0018"), rec("3", "Eve", "Adams", "")]);
        s.end_list(Token { e: Some("E".into()), g: 4 });
        assert!(s.get("2").is_none());

        let again = Store::open(dir.path());
        assert_eq!(again.len(), 2);
        assert_eq!(again.token(), Token { e: Some("E".into()), g: 4 });
        assert_eq!(again.photo(&"1".to_string()).unwrap(), vec![1, 2, 3]);
        assert_eq!(again.search("", 0, 10), (2, vec!["3".to_string(), "1".to_string()]), "family name order");
        assert_eq!(again.search("ann", 0, 10).1, vec!["1".to_string()]);
        assert_eq!(again.search("7946", 0, 10).1, vec!["1".to_string()]);
        assert_eq!(again.search("ann zzz", 0, 10).0, 0);
        assert_eq!(again.name_for_number("020 7946 0018").as_deref(), Some("Anna Bell"));
        assert_eq!(again.name_for_number("999"), None);
    }

    #[test]
    fn caller_numbers_find_their_contact_in_any_format() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path());
        s.begin_list(true);
        s.upsert(vec![
            rec("1", "Anna", "Bell", "+1 (408) 555-0169"),
            rec("2", "Carl", "Dunn", "020 7946 0018"),
            rec("3", "Eve", "Adams", "611"),
            rec("4", "Ivy", "Moss", "+91 98765 43210"),
        ]);
        s.end_list(Token { e: Some("E".into()), g: 1 });
        s.warm();
        // US: +1, national, bare, dashes, dots, spaces, parentheses
        for n in ["+14085550169", "4085550169", "408-555-0169", "(408) 555-0169", "408.555.0169", "1 408 555 0169", "+1 408 555 0169"] {
            assert_eq!(s.name_for_number(n).as_deref(), Some("Anna Bell"), "{n}");
        }
        // international against national, and an 00 prefix
        for n in ["+44 20 7946 0018", "0044 20 7946 0018", "+442079460018", "02079460018"] {
            assert_eq!(s.name_for_number(n).as_deref(), Some("Carl Dunn"), "{n}");
        }
        for n in ["+919876543210", "098765 43210", "9876543210"] {
            assert_eq!(s.name_for_number(n).as_deref(), Some("Ivy Moss"), "{n}");
        }
        // short codes match whole only
        assert_eq!(s.name_for_number("611").as_deref(), Some("Eve Adams"));
        assert_eq!(s.name_for_number("*611").as_deref(), Some("Eve Adams"));
        assert_eq!(s.name_for_number("6110"), None);
        assert_eq!(s.name_for_number("11"), None, "too short to be anyone");
        assert_eq!(s.name_for_number(""), None);
        assert_eq!(s.name_for_number("+1 (408) 555-0170"), None, "one digit off");
        // a sync change is seen by the next lookup
        s.upsert(vec![rec("1", "Anna", "Bell-Ray", "+1 (408) 555-0169")]);
        assert_eq!(s.name_for_number("4085550169").as_deref(), Some("Anna Bell-Ray"));
    }

    #[test]
    fn clear_forgets_records_photos_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path());
        s.begin_list(true);
        s.upsert(vec![rec("1", "Anna", "Bell", "+44 20 7946 0018")]);
        s.end_list(Token { e: Some("E".into()), g: 3 });
        assert!(s.put_photo(Photo { id: "1".into(), hash: 9, bytes: vec![1, 2, 3] }));
        s.end_photos(Token { e: Some("E".into()), g: 3 });
        let mut rx = s.subscribe();
        s.clear();
        assert!(s.is_empty() && s.photo(&"1".to_string()).is_none());
        assert_eq!(s.token(), Token::default());
        assert!(s.search("ann", 0, 10).1.is_empty(), "no stale index");
        assert!(rx.try_recv().unwrap().reset);
        assert!(!dir.path().join(CACHE).exists() && !dir.path().join("photos").exists());
        assert!(Store::open(dir.path()).is_empty());
    }

    #[test]
    fn a_photo_batch_matches_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path());
        let p = |id: &str, hash: u64, bytes: &[u8]| Photo { id: id.into(), hash, bytes: bytes.to_vec() };
        s.begin_photos(true);
        // more than one writer's share, an id twice (the later one wins) and a removal of nothing
        let mut batch: Vec<Photo> = (0..40).map(|n| p(&format!("c{n}"), n + 1, &[n as u8, 1, 2])).collect();
        batch.push(p("c3", 99, &[9, 9]));
        batch.push(p("gone", 0, &[]));
        let changed = s.put_photos(batch);
        assert_eq!(changed.len(), 41, "40 new and the second c3; the removal changed nothing");
        assert_eq!(changed[3], "c3");
        assert_eq!(changed[40], "c3");
        assert_eq!(s.photo("c3").unwrap(), vec![9, 9]);
        assert_eq!(s.photo("c39").unwrap(), vec![39, 1, 2]);
        assert!(!dir.path().join("photos").read_dir().unwrap().flatten().any(|e| e.path().extension().is_some()), "no .tmp left");
        // the same hashes again: nothing is rewritten, a missing file is
        std::fs::remove_file(photo_file(dir.path(), "c7")).unwrap();
        let again: Vec<Photo> = (0..10).map(|n| p(&format!("c{n}"), if n == 3 { 99 } else { n + 1 }, &[7])).collect();
        assert_eq!(s.put_photos(again), vec!["c7".to_string()]);
        assert_eq!(s.photo("c7").unwrap(), vec![7]);
        assert_eq!(s.put_photos(vec![p("c0", 0, &[])]), vec!["c0".to_string()]);
        assert!(s.photo("c0").is_none() && !s.has_photo("c0"));
        // a full list drops what it did not name
        s.end_photos(Token { e: Some("E".into()), g: 1 });
        assert!(s.has_photo("c39"));
        s.begin_photos(true);
        assert!(s.put_photos(vec![p("c1", 2, &[1, 1, 2])]).is_empty());
        s.end_photos(Token { e: Some("E".into()), g: 2 });
        assert!(s.has_photo("c1") && !s.has_photo("c39"));
    }

    /// 750 thumbnails in batches of 32, as a first sync writes them.
    /// `cargo test -p contacts-windows --profile fast -- --ignored --nocapture bench_put_photos`
    #[test]
    #[ignore]
    fn bench_put_photos() {
        let bytes = vec![0x5Au8; 3500];
        for round in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let s = Store::open(dir.path());
            let all: Vec<Photo> = (0..750).map(|n| Photo { id: format!("c{n}"), hash: n + 1, bytes: bytes.clone() }).collect();
            let t = std::time::Instant::now();
            for batch in all.chunks(32) {
                assert_eq!(s.put_photos(batch.to_vec()).len(), batch.len());
            }
            println!("bench put_photos round {round}: 750 photos in {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
        }
    }

    #[test]
    fn deltas_and_paging() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path());
        s.begin_list(false);
        s.upsert((0..30).map(|n| rec(&format!("{n:02}"), "P", &format!("F{n:02}"), "")).collect());
        s.end_list(Token { e: Some("E".into()), g: 1 });
        assert_eq!(s.search("", 25, 10), (30, (25..30).map(|n| format!("{n:02}")).collect()));
        s.begin_list(false);
        s.delete(vec!["00".into()]);
        s.end_list(Token { e: Some("E".into()), g: 2 });
        assert_eq!(s.len(), 29, "a delta keeps what it does not name");
    }
}
