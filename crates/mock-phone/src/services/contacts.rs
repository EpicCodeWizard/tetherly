//! The `contacts` service (`Sources/ContactsFeature`): the list channel (`hello` then `begin`,
//! `records`, `deleted`, `synced`, and the same again for every change) and the thumbnail
//! channel (`photos` then `begin`, `photo`, `synced`). Thousands of made-up people; changes come
//! from the control port (`contacts add N`, `contacts del N`, `contacts edit N`).

use crate::data;
use crate::link::Accepted;
use crate::MockPhone;
use contacts_ios::wire::{self, ty, Begin, Hello, Photo, Token, HEADER_LEN};
use contacts_ios::Record;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

const EPOCH: &str = "MOCK-CONTACTS-EPOCH-1";
const BATCH: usize = 400;

/// What changed in one generation.
#[derive(Clone, Debug)]
struct Delta {
    g: u64,
    upserted: Vec<String>,
    deleted: Vec<String>,
}

pub struct Book {
    seed: u64,
    photo_every: usize,
    st: Mutex<BookState>,
    changes: broadcast::Sender<Delta>,
}

struct BookState {
    g: u64,
    next: usize,
    records: BTreeMap<String, Record>,
    /// Photo hash per contact id.
    photos: BTreeMap<String, u64>,
    history: Vec<Delta>,
}

impl Book {
    pub fn new(seed: u64, n: usize, photo_every: usize) -> Arc<Book> {
        let mut st = BookState { g: 1, next: 0, records: BTreeMap::new(), photos: BTreeMap::new(), history: Vec::new() };
        for _ in 0..n {
            Self::make(seed, photo_every, &mut st);
        }
        Arc::new(Book { seed, photo_every, st: Mutex::new(st), changes: broadcast::channel(64).0 })
    }

    fn make(seed: u64, photo_every: usize, st: &mut BookState) -> String {
        let n = st.next;
        st.next += 1;
        let mut r = data::contact(seed, n);
        if photo_every > 0 && n % photo_every == 0 {
            r.im = true;
            st.photos.insert(r.i.clone(), data::hash(&r.i) ^ st.g);
        }
        let id = r.i.clone();
        st.records.insert(id.clone(), r);
        id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BookState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn len(&self) -> usize {
        self.lock().records.len()
    }

    pub fn generation(&self) -> u64 {
        self.lock().g
    }

    fn commit(&self, st: &mut BookState, upserted: Vec<String>, deleted: Vec<String>) {
        st.g += 1;
        let d = Delta { g: st.g, upserted, deleted };
        st.history.push(d.clone());
        let _ = self.changes.send(d);
    }

    /// `n` new people.
    pub fn add(&self, n: usize) {
        let mut st = self.lock();
        let ids: Vec<String> = (0..n).map(|_| Self::make(self.seed, self.photo_every, &mut st)).collect();
        self.commit(&mut st, ids, vec![]);
    }

    /// The `n` oldest people are deleted.
    pub fn delete(&self, n: usize) {
        let mut st = self.lock();
        let ids: Vec<String> = st.records.keys().take(n).cloned().collect();
        for i in &ids {
            st.records.remove(i);
            st.photos.remove(i);
        }
        self.commit(&mut st, vec![], ids);
    }

    /// `n` people get a new nickname.
    pub fn edit(&self, n: usize) {
        let mut st = self.lock();
        let g = st.g;
        let ids: Vec<String> = st.records.keys().take(n).cloned().collect();
        for i in &ids {
            if let Some(r) = st.records.get_mut(i) {
                r.n = format!("edit{g}");
            }
        }
        self.commit(&mut st, ids, vec![]);
    }
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; HEADER_LEN];
    r.read_exact(&mut h).await.ok()?;
    let hd = wire::Header::parse(&h).ok()?;
    let mut b = vec![0; hd.len];
    r.read_exact(&mut b).await.ok()?;
    Some((hd.ty, wire::unpack(hd.flags, b).ok()?))
}

pub fn handler(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let book = m.contacts.clone();
        tokio::spawn(async move {
            let (mut rd, mut wr) = tokio::io::split(a.io);
            let Some((t, b)) = read_frame(&mut rd).await else { return };
            let Ok(hello) = serde_json::from_slice::<Hello>(&b) else { return };
            // the PC closing the channel ends the session; nothing else comes from it
            let closed = async move {
                let mut sink = [0u8; 64];
                while matches!(rd.read(&mut sink).await, Ok(n) if n > 0) {}
            };
            let session = async {
                match t {
                    ty::HELLO => list(&book, hello.token, &mut wr).await,
                    ty::PHOTOS => photos(&book, hello.token, &mut wr).await,
                    _ => {}
                }
            };
            tokio::select! {
                _ = closed => {}
                _ = session => {}
            }
        });
    }
}

async fn send<W: AsyncWriteExt + Unpin>(w: &mut W, t: u8, payload: &[u8]) -> bool {
    w.write_all(&wire::encode(t, payload, true)).await.is_ok()
}

async fn json<W: AsyncWriteExt + Unpin, T: serde::Serialize>(w: &mut W, t: u8, v: &T) -> bool {
    send(w, t, &serde_json::to_vec(v).unwrap_or_default()).await
}

/// What a PC with `have` needs: None for everything, else the ids changed and deleted since.
fn since(st: &BookState, have: &Token) -> Option<(Vec<String>, Vec<String>)> {
    if have.e.as_deref() != Some(EPOCH) || have.g > st.g {
        return None;
    }
    let mut up = Vec::new();
    let mut del = Vec::new();
    for d in st.history.iter().filter(|d| d.g > have.g) {
        up.extend(d.upserted.iter().cloned());
        del.extend(d.deleted.iter().cloned());
    }
    Some((up, del))
}

async fn list<W: AsyncWriteExt + Unpin>(book: &Arc<Book>, have: Token, w: &mut W) {
    let mut changes = book.changes.subscribe();
    let (g, full, recs, del) = {
        let st = book.lock();
        match since(&st, &have) {
            None => (st.g, true, st.records.values().cloned().collect::<Vec<_>>(), vec![]),
            Some((up, del)) => (st.g, false, up.iter().filter_map(|i| st.records.get(i).cloned()).collect(), del),
        }
    };
    if !batch(w, g, full, &recs, &del).await {
        return;
    }
    loop {
        let d = match changes.recv().await {
            Ok(d) => d,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        let recs: Vec<Record> = {
            let st = book.lock();
            d.upserted.iter().filter_map(|i| st.records.get(i).cloned()).collect()
        };
        if !batch(w, d.g, false, &recs, &d.deleted).await {
            return;
        }
    }
}

async fn batch<W: AsyncWriteExt + Unpin>(w: &mut W, g: u64, full: bool, recs: &[Record], del: &[String]) -> bool {
    if !json(w, ty::BEGIN, &Begin { e: EPOCH.into(), g, full, n: Some(recs.len() as u64) }).await {
        return false;
    }
    for c in recs.chunks(BATCH) {
        if !json(w, ty::RECORDS, &c).await {
            return false;
        }
    }
    if !del.is_empty() && !json(w, ty::DELETED, &del).await {
        return false;
    }
    json(w, ty::SYNCED, &Token { e: Some(EPOCH.into()), g }).await && w.flush().await.is_ok()
}

async fn photos<W: AsyncWriteExt + Unpin>(book: &Arc<Book>, have: Token, w: &mut W) {
    let mut changes = book.changes.subscribe();
    let (g, full, list) = {
        let st = book.lock();
        match since(&st, &have) {
            None => (st.g, true, st.photos.iter().map(|(i, h)| (i.clone(), *h)).collect::<Vec<_>>()),
            Some((up, del)) => {
                let mut v: Vec<(String, u64)> = up.iter().filter_map(|i| st.photos.get(i).map(|h| (i.clone(), *h))).collect();
                v.extend(del.into_iter().map(|i| (i, 0)));
                (st.g, false, v)
            }
        }
    };
    if !photo_batch(w, g, full, &list).await {
        return;
    }
    loop {
        let d = match changes.recv().await {
            Ok(d) => d,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        let list: Vec<(String, u64)> = {
            let st = book.lock();
            let mut v: Vec<(String, u64)> = d.upserted.iter().filter_map(|i| st.photos.get(i).map(|h| (i.clone(), *h))).collect();
            v.extend(d.deleted.iter().map(|i| (i.clone(), 0)));
            v
        };
        if !photo_batch(w, d.g, false, &list).await {
            return;
        }
    }
}

/// `hash` 0: the photo was removed (no bytes).
async fn photo_batch<W: AsyncWriteExt + Unpin>(w: &mut W, g: u64, full: bool, list: &[(String, u64)]) -> bool {
    if !json(w, ty::BEGIN, &Begin { e: EPOCH.into(), g, full, n: Some(list.len() as u64) }).await {
        return false;
    }
    for (id, h) in list {
        let bytes = if *h == 0 { vec![] } else { data::jpeg(id, 120, 120, 70) };
        if !send(w, ty::PHOTO, &Photo { id: id.clone(), hash: *h, bytes }.encode()).await {
            return false;
        }
    }
    json(w, ty::SYNCED, &Token { e: Some(EPOCH.into()), g }).await && w.flush().await.is_ok()
}
