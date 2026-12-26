//! The photos client the app calls. One interactive channel for listing and change
//! notices, one bulk channel shared by every thumbnail request (the phone renders a few at a
//! time, visible ones first), and a bulk channel per download or upload job (see `jobs`).

use crate::cache;
use datalink::{Event, Link, OpenError, Priority};
use photos_ios::{rt, Reply, Rpc, RpcError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tetherly_windows::Ctx;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

/// `(event name, payload)`; the app sends these out through `App::emit`.
pub type Sink = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

pub const EV_CHANGED: &str = "photos://changed";
pub const EV_PROGRESS: &str = "photos://progress";

/// Long edge in pixels; other sizes snap up to one of these (the phone does the same).
pub const THUMB_SIZES: [u32; 4] = [128, 256, 512, 1024];
/// Thumbnails over Bluetooth: small, so a screenful still arrives in seconds.
pub const THUMB_CAP_LOW: u32 = 256;
/// Prefetch requests one call may queue: one page of the panel at its largest size.
const PREFETCH_MAX: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Control,
    Thumbs,
}

/// One asset a thumbnail is wanted for; `modified` comes from `photos_list` and keys the cache.
#[derive(Clone, Debug, Deserialize)]
pub struct ThumbRef {
    pub id: String,
    pub modified: Option<i64>,
}

pub struct Photos {
    control: tokio::sync::Mutex<Option<Arc<Rpc>>>,
    thumbs: tokio::sync::Mutex<Option<Arc<Rpc>>>,
    thumbs_low: AtomicBool,
    sink: RwLock<Option<Sink>>,
    /// the row is running: change notices are wanted
    watching: AtomicBool,
    /// prefetches on their way, by cache file name
    inflight: Mutex<HashSet<String>>,
    pub(crate) jobs: Mutex<HashMap<u64, CancellationToken>>,
    /// the notices channel ended `moved`
    moved: tokio::sync::Notify,
    /// the panel's current page; its thumbnail requests stop when the page changes
    page: Mutex<PageEpoch>,
}

struct PageEpoch {
    n: u64,
    token: CancellationToken,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A message the window can show as it is.
pub fn describe(e: &RpcError) -> String {
    let s = match e {
        RpcError::Open(OpenError::NoTransport) => i18n::t("photos.backend.notConnected").to_string(),
        RpcError::Open(OpenError::UnknownService(_)) => i18n::t("photos.backend.noService").to_string(),
        RpcError::Phone { code, msg } if code == "off" => i18n::tf("photos.backend.off", &[("msg", &msg)]),
        // an older phone app: the op is newer than it
        RpcError::Phone { code, .. } if code == "unknown" => i18n::t("photos.backend.updateApp").to_string(),
        other => other.to_string(),
    };
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => s,
    }
}

fn strip(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        o.remove("t");
        o.remove("rid");
    }
}

/// How long a request waits for a transport after the link dropped every one.
const REJOIN: std::time::Duration = std::time::Duration::from_secs(15);

/// `rx` was subscribed before the failed attempt, so an `active` in between is not missed.
/// True once the link reports a transport up again, false after `REJOIN`.
async fn wait_active(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> bool {
    let wait = async {
        loop {
            match rx.recv().await {
                Ok(Event::Active { .. }) | Err(RecvError::Lagged(_)) => return true,
                Ok(_) => {}
                Err(RecvError::Closed) => return false,
            }
        }
    };
    tokio::time::timeout(REJOIN, wait).await.unwrap_or(false)
}

pub fn snap(px: u32, low: bool) -> u32 {
    let s = THUMB_SIZES.iter().copied().find(|s| *s >= px).unwrap_or(THUMB_SIZES[THUMB_SIZES.len() - 1]);
    if low {
        s.min(THUMB_CAP_LOW)
    } else {
        s
    }
}

impl Photos {
    pub fn global() -> &'static Photos {
        static P: OnceLock<Photos> = OnceLock::new();
        P.get_or_init(|| Photos {
            control: Default::default(),
            thumbs: Default::default(),
            thumbs_low: AtomicBool::new(false),
            sink: RwLock::new(None),
            watching: AtomicBool::new(false),
            inflight: Mutex::default(),
            jobs: Mutex::default(),
            moved: tokio::sync::Notify::new(),
            page: Mutex::new(PageEpoch { n: 0, token: CancellationToken::new() }),
        })
    }

    pub fn set_sink(&self, s: Sink) {
        *self.sink.write().unwrap_or_else(|e| e.into_inner()) = Some(s);
    }

    pub(crate) fn emit(&self, ev: &'static str, v: Value) {
        let s = self.sink.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(s) = s {
            s(ev, v);
        }
    }

    async fn conn(&'static self, lane: Lane) -> Result<Arc<Rpc>, RpcError> {
        let slot = match lane {
            Lane::Control => &self.control,
            Lane::Thumbs => &self.thumbs,
        };
        let mut g = slot.lock().await;
        if let Some(r) = g.as_ref().filter(|r| r.alive()) {
            return Ok(r.clone());
        }
        let (prio, push): (Priority, Option<photos_ios::rpc::Push>) = match lane {
            Lane::Control => (Priority::Interactive, Some(Arc::new(move |v: Value| self.emit(EV_CHANGED, v)) as photos_ios::rpc::Push)),
            Lane::Thumbs => (Priority::Bulk, None),
        };
        let r = Arc::new(Rpc::open(prio, push).await?);
        match lane {
            Lane::Thumbs => self.thumbs_low.store(r.low, Ordering::Relaxed),
            Lane::Control => {
                if self.watching.load(Ordering::Relaxed) {
                    r.send(json!({"op": "subscribe"}));
                }
                let w = Arc::downgrade(&r);
                rt().spawn(async move {
                    let Some(r) = w.upgrade() else { return };
                    let moved = r.ended().await;
                    drop(r);
                    // the row's loop reopens once per move
                    if moved {
                        self.moved.notify_one();
                    }
                });
            }
        }
        *g = Some(r.clone());
        Ok(r)
    }

    /// A channel that moved is opened again once and the request repeated. With no transport up
    /// (mid switch between cable, Wi-Fi and Bluetooth) it waits for the link's next `active`
    /// event, so a view open across the switch keeps working.
    async fn call(&'static self, lane: Lane, op: Value) -> Result<Reply, RpcError> {
        let mut rx = Link::global().events();
        let first = match self.conn(lane).await {
            Ok(r) => r.call(op.clone()).await,
            Err(e) => Err(e),
        };
        match first {
            Err(RpcError::Moved) | Err(RpcError::Closed) => {}
            Err(RpcError::Open(OpenError::NoTransport)) => {
                if !wait_active(&mut rx).await {
                    return Err(RpcError::Open(OpenError::NoTransport));
                }
            }
            other => return other,
        }
        match self.conn(lane).await {
            Ok(r) => r.call(op).await,
            Err(RpcError::Open(OpenError::NoTransport)) if wait_active(&mut rx).await => self.conn(lane).await?.call(op).await,
            Err(e) => Err(e),
        }
    }

    /// `{id, name, size, uti, w, h, kind, created, dur?, lat?, lon?, place?, make?, model?, lens?,
    /// focal?, focal35?, aperture?, exposure?, iso?, ev?, fav}`; camera fields only when the
    /// photo has them.
    pub async fn info(&'static self, id: String) -> Result<Value, String> {
        let mut r = self.call(Lane::Control, json!({"op": "info", "id": id})).await.map_err(|e| describe(&e))?;
        strip(&mut r.msg);
        Ok(r.msg)
    }

    /// Marks or unmarks a favorite on the phone; returns the new state.
    pub async fn favorite(&'static self, id: String, on: bool) -> Result<bool, String> {
        let r = self.call(Lane::Control, json!({"op": "favorite", "id": id, "on": on})).await.map_err(|e| describe(&e))?;
        Ok(r.msg["fav"].as_bool().unwrap_or(on))
    }

    /// A new user album: `{id, title}`.
    pub async fn create_album(&'static self, title: String) -> Result<Value, String> {
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(i18n::t("photos.backend.albumNeedsName").into());
        }
        let mut r = self.call(Lane::Control, json!({"op": "create_album", "title": title})).await.map_err(|e| describe(&e))?;
        strip(&mut r.msg);
        Ok(r.msg)
    }

    pub async fn albums(&'static self) -> Result<Value, String> {
        let r = self.call(Lane::Control, json!({"op": "albums"})).await.map_err(|e| describe(&e))?;
        Ok(r.msg["albums"].clone())
    }

    /// `{total, offset, items: [{id, kind, created, modified, w, h, dur?, fav}]}`, newest first.
    /// `album` None or empty is the whole library.
    pub async fn list(&'static self, album: Option<String>, offset: u32, limit: u32) -> Result<Value, String> {
        let op = json!({"op": "list", "album": album.unwrap_or_default(), "offset": offset, "limit": limit.clamp(1, 2000)});
        let mut r = self.call(Lane::Control, op).await.map_err(|e| describe(&e))?;
        strip(&mut r.msg);
        Ok(r.msg)
    }

    /// The JPEG thumbnail, from the disk cache when it is there. `prefetch` (the rows around the
    /// visible range) is queued behind it at the phone's lower tier and only fills the cache.
    pub async fn thumb(&'static self, id: String, modified: Option<i64>, px: u32, prefetch: Vec<ThumbRef>) -> Result<Vec<u8>, String> {
        let low = self.thumbs_low.load(Ordering::Relaxed);
        let px = snap(px, low);
        let hit = cache::get(&id, modified, px).await;
        if !prefetch.is_empty() {
            self.prefetch(prefetch, px, CancellationToken::new());
        }
        if let Some(b) = hit {
            return Ok(b);
        }
        let r = self.call(Lane::Thumbs, json!({"op": "thumb", "id": id, "px": px, "prefetch": false})).await.map_err(|e| describe(&e))?;
        let bytes = r.data.unwrap_or_default();
        // the size the phone used (capped on Bluetooth) keys the cache
        let got = r.msg["px"].as_u64().map_or(px, |p| p as u32);
        // in memory now, so the same thumbnail asked again does not race its own file write
        cache::remember(&id, modified, got, &bytes);
        let b = bytes.clone();
        rt().spawn(async move { cache::put(&id, modified, got, &b).await });
        Ok(bytes)
    }

    fn prefetch(&'static self, items: Vec<ThumbRef>, px: u32, stop: CancellationToken) {
        for t in items.into_iter().take(PREFETCH_MAX) {
            let key = format!("{px}/{}", cache::key(&t.id, t.modified));
            if cache::has(&t.id, t.modified, px) || !lock(&self.inflight).insert(key.clone()) {
                continue;
            }
            let stop = stop.clone();
            rt().spawn(async move {
                let op = json!({"op": "thumb", "id": t.id, "px": px, "prefetch": true});
                // dropping the call on cancel tells the phone to skip it
                let got = tokio::select! {
                    _ = stop.cancelled() => None,
                    r = self.call(Lane::Thumbs, op) => r.ok(),
                };
                if let Some(Reply { data: Some(b), msg }) = got {
                    let got = msg["px"].as_u64().map_or(px, |p| p as u32);
                    cache::put(&t.id, t.modified, got, &b).await;
                }
                lock(&self.inflight).remove(&key);
            });
        }
    }

    /// The token for the panel's page `n` (any number that grows with each page change). A newer
    /// page cancels everything the older one still has on its way; an older one gets None.
    fn page_token(&self, n: u64) -> Option<CancellationToken> {
        let mut p = lock(&self.page);
        if n > p.n {
            p.token.cancel();
            *p = PageEpoch { n, token: CancellationToken::new() };
        }
        (n == p.n).then(|| p.token.clone())
    }

    /// `thumb` for the panel's page `page`: fails with "cancelled" once a newer page starts.
    pub async fn page_thumb(&'static self, page: u64, id: String, modified: Option<i64>, px: u32) -> Result<Vec<u8>, String> {
        let Some(stop) = self.page_token(page) else { return Err("cancelled".into()) };
        tokio::select! {
            _ = stop.cancelled() => Err("cancelled".into()),
            r = self.thumb(id, modified, px, Vec::new()) => r,
        }
    }

    /// Fills the disk cache for the next page while page `page` is open; stops when it closes.
    pub fn page_prefetch(&'static self, page: u64, items: Vec<ThumbRef>, px: u32) {
        if let Some(stop) = self.page_token(page) {
            let low = self.thumbs_low.load(Ordering::Relaxed);
            self.prefetch(items, snap(px, low), stop);
        }
    }

    /// The panel left page `page` (or closed): its requests stop.
    pub fn page_leave(&self, page: u64) {
        let mut p = lock(&self.page);
        if page >= p.n {
            p.token.cancel();
            *p = PageEpoch { n: page + 1, token: CancellationToken::new() };
        }
    }

    /// Change notices on (the row runs) or off.
    pub async fn watch(&'static self, on: bool) -> Result<(), String> {
        self.watching.store(on, Ordering::Relaxed);
        if on {
            let r = self.conn(Lane::Control).await.map_err(|e| describe(&e))?;
            r.send(json!({"op": "subscribe"}));
        } else {
            // closing the channel ends the subscription; commands open a fresh one
            self.control.lock().await.take();
        }
        Ok(())
    }

    pub fn cancel(&self, job: u64) -> bool {
        match lock(&self.jobs).get(&job) {
            Some(t) => {
                t.cancel();
                true
            }
            None => false,
        }
    }
}

/// The row: keeps change notices coming (`photos://changed`) until stopped. Commands work with
/// the row off too; they open their channels on demand.
pub fn run(ctx: Ctx) -> i32 {
    let p = Photos::global();
    let stop = CancellationToken::new();
    let s = stop.clone();
    ctx.stop.on_stop(move || s.cancel());
    if let Err(e) = rt().block_on(p.watch(true)) {
        ctx.out(&e);
    }
    ctx.ready("");
    let c = ctx.clone();
    rt().spawn(async move {
        let mut rx = Link::global().events();
        loop {
            let reason = tokio::select! {
                _ = stop.cancelled() => break,
                _ = p.moved.notified() => "moved",
                ev = rx.recv() => match ev {
                    // a transport came up: the notices channel can open again
                    Ok(Event::Active { .. }) | Err(RecvError::Lagged(_)) => "reconnected",
                    Ok(_) => continue,
                    Err(RecvError::Closed) => break,
                },
            };
            let up = p.control.lock().await.as_ref().is_some_and(|r| r.alive());
            if up {
                continue;
            }
            // changes while it was down are unknown, so the window re-lists
            match p.watch(true).await {
                Ok(()) => p.emit(EV_CHANGED, json!({"t": "changed", "reset": true, "reason": reason})),
                Err(e) => c.out(&e),
            }
        }
    });
    ctx.stop.wait_forever();
    let _ = rt().block_on(p.watch(false));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_page_cancels_older() {
        let p = Photos::global();
        let a = p.page_token(5).unwrap();
        assert!(p.page_token(3).is_none(), "an older page is refused");
        assert!(!p.page_token(5).unwrap().is_cancelled());
        let b = p.page_token(6).unwrap();
        assert!(a.is_cancelled() && !b.is_cancelled());
        p.page_leave(6);
        assert!(b.is_cancelled());
        assert!(p.page_token(6).is_none());
        assert!(!p.page_token(7).unwrap().is_cancelled(), "the next page after leaving starts fresh");
    }
}
