//! The full-size file behind the viewer: fetched once into the PC's viewer
//! cache by the backend (`photos_open`, a `view` job), then the picture decoded on the pool at most
//! [`MAX_PX`] on its long edge, or the video's path kept for the player. Few are kept: a video can
//! be big. A transfer nobody wants any more is cancelled.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::*;
use tetherly_core::features::photos as api;

use super::data::{Item, JobKind, Key, Kind, Progress, bg, bg_try};
use super::{pool, video};
use crate::core::bus;
use crate::i18n::t;

/// Originals kept.
const KEEP: usize = 6;
/// The long edge an original is shown at, at most.
const MAX_PX: u32 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Loading,
    Ready,
    Failed,
}

pub struct Original {
    pub state: State,
    pub fraction: f32,
    /// the phone downloads it from iCloud first
    pub icloud: bool,
    pub image: Option<Arc<RenderImage>>,
    pub video: Option<PathBuf>,
    pub error: Option<SharedString>,
    /// asked the phone for H.264 video (no HEVC decoder here)
    pub h264: bool,
    job: Option<u64>,
    wanted: u32,
    stamp: u64,
}

pub struct Originals {
    slots: HashMap<Key, Original>,
    by_job: HashMap<u64, Key>,
    stamp: u64,
    window: AnyWindowHandle,
    _sub: bus::Sub,
}

fn is_image(f: &str) -> bool {
    let l = f.to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".gif", ".webp", ".avif", ".bmp"].iter().any(|e| l.ends_with(e))
}

fn is_video(f: &str) -> bool {
    let l = f.to_ascii_lowercase();
    [".mov", ".mp4", ".m4v"].iter().any(|e| l.ends_with(e))
}

impl Originals {
    pub fn new(window: &Window, cx: &mut Context<Self>) -> Self {
        let sub = bus::on_entity(&cx.entity(), "photos://progress", |this: &mut Self, p: Progress, cx| this.progress(p, cx));
        Originals { slots: HashMap::new(), by_job: HashMap::new(), stamp: 0, window: window.window_handle(), _sub: sub }
    }

    pub fn peek(&self, key: &Key) -> Option<&Original> {
        self.slots.get(key)
    }

    fn progress(&mut self, p: Progress, cx: &mut Context<Self>) {
        if p.kind != JobKind::View {
            return;
        }
        let Some(key) = self.by_job.get(&p.job).cloned() else { return };
        let Some(s) = self.slots.get_mut(&key) else { return };
        match p.state.as_str() {
            "running" => {
                s.icloud = false;
                if let Some(total) = p.total.filter(|t| *t > 0) {
                    s.fraction = (p.bytes.unwrap_or(0) as f32 / total as f32).min(1.0);
                }
            }
            "icloud" => {
                s.icloud = true;
                s.fraction = p.fraction.unwrap_or(0.0) as f32;
            }
            "item_done" => {
                self.by_job.remove(&p.job);
                s.job = None;
                self.finish(key, p.files.unwrap_or_default(), cx);
                return;
            }
            "item_error" | "failed" => {
                self.by_job.remove(&p.job);
                s.job = None;
                s.state = State::Failed;
                s.error = Some(p.error.map(SharedString::from).unwrap_or_else(|| t("photos.original.loadFailed")));
            }
            "cancelled" => {
                self.by_job.remove(&p.job);
                if s.state == State::Loading {
                    self.slots.remove(&key);
                }
            }
            _ => return,
        }
        cx.notify();
    }

    fn finish(&mut self, key: Key, files: Vec<String>, cx: &mut Context<Self>) {
        let img = files.iter().find(|f| is_image(f)).cloned();
        let vid = files.iter().find(|f| is_video(f)).cloned();
        // test seam for the player against the mock phone, whose videos are filler bytes: a real
        // file stands in for any video the phone sent
        let vid = vid.map(|v| std::env::var("TETHERLY_GPUI_PHOTOS_TEST_VIDEO").unwrap_or(v));
        if let Some(s) = self.slots.get_mut(&key) {
            s.video = vid.map(PathBuf::from);
            s.fraction = 1.0;
            if img.is_none() {
                s.state = if s.video.is_some() { State::Ready } else { State::Failed };
                if s.state == State::Failed {
                    s.error = Some(t("photos.original.unsupported"));
                }
                cx.notify();
                return;
            }
        }
        let Some(path) = img else { return };
        cx.spawn(async move |this, cx| {
            let r = match bg_try(api::photos_file(path)).await {
                Ok(bytes) => {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    pool::submit(true, None, move || {
                        let _ = tx.send(pool::decode_max(bytes, MAX_PX));
                    });
                    rx.await.unwrap_or_else(|_| Err("cancelled".into()))
                }
                Err(e) => Err(e),
            };
            let _ = this.update(cx, |o, cx| {
                let Some(s) = o.slots.get_mut(&key) else { return };
                match r {
                    Ok(img) => {
                        s.image = Some(img);
                        s.state = State::Ready;
                    }
                    // a still that will not decode: a Live Photo still plays its video
                    Err(_) if s.video.is_some() => s.state = State::Ready,
                    Err(_) => {
                        s.state = State::Failed;
                        s.error = Some(t("photos.original.unsupported"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts fetching the original (once) and holds it until [`Originals::release`].
    pub fn want(&mut self, it: &Item, cx: &mut Context<Self>) {
        let key = it.key();
        let fresh = match self.slots.get(&key) {
            None => true,
            Some(s) => s.state == State::Failed && s.job.is_none(),
        };
        if fresh {
            if let Some(old) = self.slots.remove(&key) {
                self.release_images(vec![old], cx);
            }
            let h264 = it.kind != Kind::Photo && !video::hevc_plays();
            self.slots.insert(
                key.clone(),
                Original { state: State::Loading, fraction: 0.0, icloud: false, image: None, video: None, error: None, h264, job: None, wanted: 0, stamp: 0 },
            );
            let (id, modified, k) = (it.id.to_string(), it.modified, key.clone());
            cx.spawn(async move |this, cx| {
                let r = bg(async move { api::photos_open(id, modified, Some(h264)) }).await.unwrap_or_else(|| Err("cancelled".into()));
                let _ = this.update(cx, |o, cx| {
                    let Some(s) = o.slots.get_mut(&k) else {
                        // released before the job started
                        if let Ok(job) = r {
                            let _ = api::photos_cancel(job);
                        }
                        return;
                    };
                    match r {
                        Ok(job) => {
                            if s.wanted == 0 {
                                let _ = api::photos_cancel(job);
                                o.slots.remove(&k);
                                return;
                            }
                            s.job = Some(job);
                            o.by_job.insert(job, k.clone());
                        }
                        Err(e) => {
                            s.state = State::Failed;
                            s.error = Some(e.into());
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
        }
        self.stamp += 1;
        if let Some(s) = self.slots.get_mut(&key) {
            s.wanted += 1;
            s.stamp = self.stamp;
        }
        self.evict(cx);
    }

    pub fn release(&mut self, key: &Key, cx: &mut Context<Self>) {
        let Some(s) = self.slots.get_mut(key) else { return };
        s.wanted = s.wanted.saturating_sub(1);
        if s.wanted > 0 {
            return;
        }
        if s.state == State::Loading {
            if let Some(job) = s.job {
                tetherly_core::rt::spawn(async move { api::photos_cancel(job) });
                self.by_job.remove(&job);
                self.slots.remove(key);
                cx.notify();
            } else {
                // the job id is not back yet: dropped when it comes
                self.slots.remove(key);
            }
        }
        self.evict(cx);
    }

    /// Forgets a loaded original so the next `want` fetches it again (now as H.264).
    pub fn drop_original(&mut self, key: &Key, cx: &mut Context<Self>) {
        if self.slots.get(key).is_none_or(|s| s.state == State::Loading) {
            return;
        }
        if let Some(s) = self.slots.remove(key) {
            self.release_images(vec![s], cx);
        }
        cx.notify();
    }

    fn evict(&mut self, cx: &mut Context<Self>) {
        if self.slots.len() <= KEEP {
            return;
        }
        let mut idle: Vec<(u64, Key)> = self.slots.iter().filter(|(_, s)| s.wanted == 0).map(|(k, s)| (s.stamp, k.clone())).collect();
        idle.sort();
        let mut gone = Vec::new();
        for (_, k) in idle {
            if self.slots.len() <= KEEP {
                break;
            }
            if let Some(s) = self.slots.remove(&k) {
                gone.push(s);
            }
        }
        self.release_images(gone, cx);
    }

    fn release_images(&self, gone: Vec<Original>, cx: &mut Context<Self>) {
        let imgs: Vec<Arc<RenderImage>> = gone.into_iter().filter_map(|s| s.image).collect();
        if imgs.is_empty() {
            return;
        }
        let w = self.window;
        // after this update: the window may be mid-update now
        cx.defer(move |cx| {
            let _ = cx.update_window(w, |_, window, _| {
                for i in imgs {
                    let _ = window.drop_image(i);
                }
            });
        });
    }
}
