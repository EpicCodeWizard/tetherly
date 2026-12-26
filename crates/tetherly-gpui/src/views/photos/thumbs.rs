//! Thumbnails by asset and modification time, the biggest size fetched so far:
//! fetched on core's runtime, decoded on the pool, kept as BGRA images. The least recently used go
//! first past [`KEEP`], and their textures leave the atlas with them.
//!
//! Page asks ([`Thumbs::request`]) carry an epoch: the backend drops an older epoch's work when a
//! newer one comes (a scroll that moved on). [`Thumbs::one`] (covers, the viewer, the strip) is
//! never cancelled.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::*;
use tetherly_core::api::ThumbRef;
use tetherly_core::features::photos as api;

use super::data::{Key, Ref};
use super::pool;

/// Images kept; a screenful at the smallest zoom is under 1000.
pub const KEEP: usize = 1800;
/// Decoded bytes kept past a screenful: 1800 thumbnails at 512 px (150% scale) were over 1 GB.
const BUDGET: usize = 160 << 20;
/// Never trimmed below this many by bytes, so the screen showing stays decoded.
const MIN_KEEP: usize = 600;
/// A failed ask waits this long before it is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(5);

pub struct Entry {
    pub img: Arc<RenderImage>,
    pub px: u32,
    /// when it landed, for the fade-in of a thumbnail that fills a showing cell
    pub at: Instant,
    /// it landed while the grid was still (a fade is allowed)
    pub still: bool,
}

impl Entry {
    /// Its opacity at `now`: one that landed with the view still fades in once; drawn again
    /// later (scrolled back, reopened) it is opaque. Also says whether the fade still runs.
    pub fn fade(&self, now: Instant, motion: bool) -> (f32, bool) {
        if !self.still {
            return (1.0, false);
        }
        let f = crate::ui::motion::Fade::new(self.at, crate::ui::motion::dur::thumb(), crate::ui::motion::ease::enter);
        (f.value(now, motion), f.is_running(now, motion))
    }
}

struct Done {
    key: Key,
    px: u32,
    epoch: u64,
    r: Result<Arc<RenderImage>, String>,
}

pub struct Thumbs {
    map: HashMap<Key, (Entry, u64)>,
    lru: BTreeMap<u64, Key>,
    /// decoded bytes in `map`
    bytes: usize,
    stamp: u64,
    inflight: HashMap<Key, (u32, u64)>,
    failed: HashMap<Key, Instant>,
    /// never evicted (the viewer's current item)
    pub pinned: HashSet<Key>,
    tx: UnboundedSender<Done>,
    window: Option<AnyWindowHandle>,
    /// bumped by [`Thumbs::retry`]: views ask again for what they show
    pub retry_gen: u64,
    /// set by the grid: thumbnails landing now do not fade
    pub scrolling: bool,
    epoch_seq: u64,
}

impl Thumbs {
    pub fn new(window: &Window, cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = unbounded::<Done>();
        // one task drains every decoded thumbnail; a burst costs one notify
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if this.update(cx, |t, cx| t.land(batch, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1);
        Thumbs {
            map: HashMap::new(),
            lru: BTreeMap::new(),
            bytes: 0,
            stamp: 0,
            inflight: HashMap::new(),
            failed: HashMap::new(),
            pinned: HashSet::new(),
            tx,
            window: Some(window.window_handle()),
            retry_gen: 0,
            scrolling: false,
            epoch_seq: start,
        }
    }

    /// A new page epoch: grows across reloads so the backend can tell the newer one.
    pub fn next_epoch(&mut self) -> u64 {
        self.epoch_seq += 1;
        self.epoch_seq
    }

    pub fn peek(&self, key: &Key) -> Option<&Entry> {
        self.map.get(key).map(|(e, _)| e)
    }

    /// Marks `key` as just used (the viewer's items stay longest).
    pub fn touch(&mut self, key: &Key) {
        if let Some((_, s)) = self.map.get_mut(key) {
            self.lru.remove(s);
            self.stamp += 1;
            *s = self.stamp;
            self.lru.insert(self.stamp, key.clone());
        }
    }

    fn land(&mut self, batch: Vec<Done>, cx: &mut Context<Self>) {
        let mut evicted = Vec::new();
        let mut changed = false;
        for d in batch {
            if self.inflight.get(&d.key).is_some_and(|(px, ep)| *px == d.px && *ep == d.epoch) {
                self.inflight.remove(&d.key);
            }
            match d.r {
                Ok(img) => changed |= self.put(d.key, img, d.px, &mut evicted),
                Err(e) => {
                    if e != "cancelled" {
                        self.failed.insert(d.key, Instant::now());
                    }
                }
            }
        }
        if !evicted.is_empty()
            && let Some(w) = self.window
        {
            let _ = cx.update_window(w, |_, window, _| {
                for img in evicted {
                    let _ = window.drop_image(img);
                }
            });
        }
        if changed {
            cx.notify();
        }
    }

    fn put(&mut self, key: Key, img: Arc<RenderImage>, px: u32, evicted: &mut Vec<Arc<RenderImage>>) -> bool {
        if let Some((old, s)) = self.map.get(&key) {
            if old.px >= px {
                evicted.push(img);
                return false;
            }
            let s = *s;
            self.lru.remove(&s);
            if let Some((old, _)) = self.map.remove(&key) {
                self.bytes = self.bytes.saturating_sub(img_bytes(&old.img));
                evicted.push(old.img);
            }
        }
        self.stamp += 1;
        self.lru.insert(self.stamp, key.clone());
        self.bytes += img_bytes(&img);
        self.map.insert(key, (Entry { img, px, at: Instant::now(), still: !self.scrolling }, self.stamp));
        while self.map.len() > KEEP || (self.bytes > BUDGET && self.map.len() > MIN_KEEP) {
            let victim = self.lru.iter().find(|(_, k)| !self.pinned.contains(*k)).map(|(s, k)| (*s, k.clone()));
            let Some((s, k)) = victim else { break };
            self.lru.remove(&s);
            if let Some((e, _)) = self.map.remove(&k) {
                self.bytes = self.bytes.saturating_sub(img_bytes(&e.img));
                evicted.push(e.img);
            }
        }
        true
    }

    fn wants(&self, key: &Key, px: u32, epoch: u64) -> bool {
        if self.map.get(key).is_some_and(|(e, _)| e.px >= px) {
            return false;
        }
        if self.inflight.get(key).is_some_and(|(p, ep)| *p >= px && (*ep == epoch || epoch == 0)) {
            return false;
        }
        !self.failed.get(key).is_some_and(|at| at.elapsed() < RETRY_AFTER)
    }

    /// The visible range's thumbnails under page `epoch`; a newer epoch cancels what is left.
    pub fn request(&mut self, refs: &[Ref], px: u32, epoch: u64) {
        for r in refs {
            let key = r.key();
            if !self.wants(&key, px, epoch) {
                continue;
            }
            self.inflight.insert(key.clone(), (px, epoch));
            let (id, modified, tx) = (r.id.to_string(), r.modified, self.tx.clone());
            tetherly_core::rt::spawn(async move {
                let r = api::photos_page_thumb(epoch, id, modified, Some(px)).await;
                deliver(r, key, px, epoch, false, tx);
            });
        }
    }

    /// One thumbnail outside the page scheme (album covers, the viewer, the strip): never cancelled.
    pub fn one(&mut self, r: &Ref, px: u32, urgent: bool) {
        let key = r.key();
        if !self.wants(&key, px, 0) {
            return;
        }
        self.inflight.insert(key.clone(), (px, 0));
        let (id, modified, tx) = (r.id.to_string(), r.modified, self.tx.clone());
        tetherly_core::rt::spawn(async move {
            let r = api::photos_thumb(id, modified, Some(px), None).await;
            deliver(r, key, px, 0, urgent, tx);
        });
    }

    /// The next screens' thumbnails into the backend's disk cache, dropped when the page moves on.
    pub fn prefetch(&self, refs: &[Ref], px: u32, epoch: u64) {
        let want: Vec<ThumbRef> = refs
            .iter()
            .filter(|r| !self.map.contains_key(&r.key()))
            .take(120)
            .map(|r| ThumbRef { id: r.id.to_string(), modified: r.modified })
            .collect();
        if !want.is_empty() {
            tetherly_core::rt::spawn(async move { api::photos_page_prefetch(epoch, want, Some(px)) });
        }
    }

    /// After a reconnect: asks that failed may succeed now.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.inflight.clear();
        self.failed.clear();
        self.retry_gen += 1;
        cx.notify();
    }
}

fn img_bytes(img: &RenderImage) -> usize {
    let s = img.size(0);
    s.width.0.max(0) as usize * s.height.0.max(0) as usize * 4
}

fn deliver(r: Result<Vec<u8>, String>, key: Key, px: u32, epoch: u64, urgent: bool, tx: UnboundedSender<Done>) {
    match r {
        Ok(bytes) => pool::submit(urgent, None, move || {
            let r = pool::decode(bytes);
            let _ = tx.unbounded_send(Done { key, px, epoch, r });
        }),
        Err(e) => {
            let _ = tx.unbounded_send(Done { key, px, epoch, r: Err(e) });
        }
    }
}
