//! The photos client the Tauri commands call. One interactive channel for listing and change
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

/// `(event name, payload)`; the app turns these into Tauri events.
pub type Sink = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

pub const EV_CHANGED: &str = "photos://changed";
pub const EV_PROGRESS: &str = "photos://progress";

/// Long edge in pixels; other sizes snap up to one of these (the phone does the same).
pub const THUMB_SIZES: [u32; 4] = [128, 256, 512, 1024];
/// Thumbnails over Bluetooth: small, so a screenful still arrives in seconds.
pub const THUMB_CAP_LOW: u32 = 256;
/// Prefetch requests one call may queue.
const PREFETCH_MAX: usize = 150;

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
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A message the window can show as it is.
pub fn describe(e: &RpcError) -> String {
    let s = match e {
        RpcError::Open(OpenError::NoTransport) => "The phone is not connected. Connect it by cable, Wi-Fi or Bluetooth.".to_string(),
        RpcError::Open(OpenError::UnknownService(_)) => "The Tetherly app on the phone does not offer Photos yet. Update it.".to_string(),
        RpcError::Phone { code, msg } if code == "off" => format!("{msg}. Turn on Photos in the Tetherly app."),
        other => other.to_string(),
    };
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => s,
    }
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

    /// A channel that moved is opened again once and the request repeated.
    async fn call(&'static self, lane: Lane, op: Value) -> Result<Reply, RpcError> {
        let r = self.conn(lane).await?;
        match r.call(op.clone()).await {
            Err(RpcError::Moved) => self.conn(lane).await?.call(op).await,
            other => other,
        }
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
        if let Some(o) = r.msg.as_object_mut() {
            o.remove("t");
            o.remove("rid");
        }
        Ok(r.msg)
    }

    /// The JPEG thumbnail, from the disk cache when it is there. `prefetch` (the rows around the
    /// visible range) is queued behind it at the phone's lower tier and only fills the cache.
    pub async fn thumb(&'static self, id: String, modified: Option<i64>, px: u32, prefetch: Vec<ThumbRef>) -> Result<Vec<u8>, String> {
        let low = self.thumbs_low.load(Ordering::Relaxed);
        let px = snap(px, low);
        let hit = cache::get(&id, modified, px).await;
        if !prefetch.is_empty() {
            self.prefetch(prefetch, px);
        }
        if let Some(b) = hit {
            return Ok(b);
        }
        let r = self.call(Lane::Thumbs, json!({"op": "thumb", "id": id, "px": px, "prefetch": false})).await.map_err(|e| describe(&e))?;
        let bytes = r.data.unwrap_or_default();
        // the size the phone used (capped on Bluetooth) keys the cache
        let got = r.msg["px"].as_u64().map_or(px, |p| p as u32);
        let b = bytes.clone();
        rt().spawn(async move { cache::put(&id, modified, got, &b).await });
        Ok(bytes)
    }

    fn prefetch(&'static self, items: Vec<ThumbRef>, px: u32) {
        for t in items.into_iter().take(PREFETCH_MAX) {
            let key = format!("{px}/{}", cache::key(&t.id, t.modified));
            if cache::has(&t.id, t.modified, px) || !lock(&self.inflight).insert(key.clone()) {
                continue;
            }
            rt().spawn(async move {
                let op = json!({"op": "thumb", "id": t.id, "px": px, "prefetch": true});
                if let Ok(Reply { data: Some(b), msg }) = self.call(Lane::Thumbs, op).await {
                    let got = msg["px"].as_u64().map_or(px, |p| p as u32);
                    cache::put(&t.id, t.modified, got, &b).await;
                }
                lock(&self.inflight).remove(&key);
            });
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
