//! Contact photos: the photo, else initials on the iOS gray
//! gradient, else the person glyph.
//!
//! Photos decode on three of our own threads (never the UI thread or GPUI's executor), newest
//! request first, so the rows on screen win over rows already scrolled past. Decoded images stay in
//! a small cache and leave the GPU atlas when evicted or when the contact changes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use futures::channel::oneshot;
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::fonts;
use crate::theme;
use crate::ui::Icon;

use super::api::initials;
use super::text::text;

/// Decoded photos kept; well over a window of rows.
const KEEP: usize = 600;
/// Waiting jobs past this drop the oldest (they are asked again once back on screen).
const QUEUE: usize = 256;
const THREADS: usize = 3;

enum Slot {
    Loading(u64),
    Ready(Arc<RenderImage>),
    Missing,
}

pub struct Avatars {
    slots: HashMap<SharedString, Slot>,
    order: VecDeque<SharedString>,
    next: u64,
}

struct AvatarsGlobal(Entity<Avatars>);
impl Global for AvatarsGlobal {}

pub fn get(cx: &mut App) -> Entity<Avatars> {
    if let Some(g) = cx.try_global::<AvatarsGlobal>() {
        return g.0.clone();
    }
    let e = cx.new(|_| Avatars { slots: HashMap::new(), order: VecDeque::new(), next: 1 });
    cx.set_global(AvatarsGlobal(e.clone()));
    e
}

impl Avatars {
    pub fn image(&self, id: &str) -> Option<Arc<RenderImage>> {
        match self.slots.get(id) {
            Some(Slot::Ready(i)) => Some(i.clone()),
            _ => None,
        }
    }

    /// Starts loading the ones not known yet. The last id is decoded first.
    pub fn want(&mut self, ids: impl IntoIterator<Item = SharedString>, cx: &mut Context<Self>) {
        for id in ids {
            if self.slots.contains_key(&id) {
                continue;
            }
            let ticket = self.next;
            self.next += 1;
            self.slots.insert(id.clone(), Slot::Loading(ticket));
            let (tx, rx) = oneshot::channel();
            pool().push(Job { id: id.to_string(), tx });
            cx.spawn(async move |this, cx| {
                let got = rx.await;
                let _ = this.update(cx, |s, cx| s.landed(id, ticket, got.ok(), cx));
            })
            .detach();
        }
    }

    fn landed(&mut self, id: SharedString, ticket: u64, got: Option<Option<Arc<RenderImage>>>, cx: &mut Context<Self>) {
        if !matches!(self.slots.get(&id), Some(Slot::Loading(g)) if *g == ticket) {
            // forgotten meanwhile: a newer photo is on its way or the contact is gone
            if let Some(Some(img)) = got {
                cx.drop_image(img, None);
            }
            return;
        }
        match got {
            // dropped from a full queue: asked again when shown
            None => {
                self.slots.remove(&id);
            }
            Some(None) => {
                self.slots.insert(id, Slot::Missing);
            }
            Some(Some(img)) => {
                self.slots.insert(id.clone(), Slot::Ready(img));
                self.order.push_back(id);
                while self.order.len() > KEEP {
                    if let Some(old) = self.order.pop_front()
                        && let Some(Slot::Ready(img)) = self.slots.remove(&old)
                    {
                        cx.drop_image(img, None);
                    }
                }
                cx.notify();
            }
        }
    }

    /// The contacts changed: these photos (or all) are read again when next shown.
    pub fn forget(&mut self, ids: Option<&[String]>, cx: &mut Context<Self>) {
        let gone: Vec<SharedString> = match ids {
            None => self.slots.keys().cloned().collect(),
            Some(ids) => ids.iter().map(|s| SharedString::from(s.clone())).collect(),
        };
        let mut any = false;
        for id in gone {
            if let Some(slot) = self.slots.remove(&id) {
                any = true;
                if let Slot::Ready(img) = slot {
                    cx.drop_image(img, None);
                }
            }
        }
        if any {
            self.order.retain(|id| self.slots.contains_key(id));
            cx.notify();
        }
    }
}

// ---- the decode pool ----

struct Job {
    id: String,
    tx: oneshot::Sender<Option<Arc<RenderImage>>>,
}

struct Pool {
    jobs: Mutex<Vec<Job>>,
    ready: Condvar,
}

impl Pool {
    fn push(&self, job: Job) {
        let mut q = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        q.push(job);
        if q.len() > QUEUE {
            // the oldest asks are rows long scrolled past; their senders drop
            let extra = q.len() - QUEUE;
            q.drain(..extra);
        }
        drop(q);
        self.ready.notify_one();
    }
}

fn pool() -> &'static Pool {
    static P: OnceLock<&'static Pool> = OnceLock::new();
    P.get_or_init(|| {
        let p: &'static Pool = Box::leak(Box::new(Pool { jobs: Mutex::new(Vec::new()), ready: Condvar::new() }));
        for i in 0..THREADS {
            let _ = std::thread::Builder::new().name(format!("phone-avatar-{i}")).spawn(move || work(p));
        }
        p
    })
}

fn work(p: &'static Pool) {
    let svg = SvgRenderer::new(Arc::new(()));
    loop {
        let job = {
            let mut q = p.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                // newest first: the rows on screen now
                if let Some(j) = q.pop() {
                    break j;
                }
                q = p.ready.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        if job.tx.is_canceled() {
            continue;
        }
        let img = decode(&job.id, &svg);
        let _ = job.tx.send(img);
    }
}

fn decode(id: &str, svg: &SvgRenderer) -> Option<Arc<RenderImage>> {
    // contacts_photo only reads the store: no await inside, so it runs here
    let url = futures::executor::block_on(tetherly_core::features::contacts::contacts_photo(id.to_string()))?;
    let (head, data) = url.split_once(',')?;
    let format = if head.contains("image/png") {
        ImageFormat::Png
    } else if head.contains("image/gif") {
        ImageFormat::Gif
    } else {
        ImageFormat::Jpeg
    };
    let bytes = base64(data)?;
    Image::from_bytes(format, bytes).to_image_data(svg.clone()).ok()
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

// ---- the element ----

/// `.ph-avatar` at `size`: the photo when it is in, else initials, else the person glyph.
pub fn avatar(name: &str, photo: Option<Arc<RenderImage>>, size: f32, window: &Window, cx: &App) -> Div {
    let ph = &theme::theme(cx).phone;
    let el = div()
        .size(px(size))
        .flex_shrink_0()
        .rounded_full()
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .bg(linear_gradient(180., linear_color_stop(ph.avatar.0, 0.), linear_color_stop(ph.avatar.1, 1.)));
    if let Some(img) = photo {
        return el.child(img_el(img, size));
    }
    let ini = initials(name);
    if !ini.is_empty() {
        // weight 500 has no Rounded face: chromium falls back to the 400 one
        let fs = size * 0.42;
        el.text_color(theme::hex(0xffffff)).child(text(fs, FontWeight::NORMAL, ini).family(fonts::ROUNDED).track(0.).el(window))
    } else {
        el.child(div().mt(px(size * 0.12)).child(Icon::F7("person_fill").el(px(size * 0.62), theme::hex(0xffffff))))
    }
}

fn img_el(i: Arc<RenderImage>, size: f32) -> Img {
    img(ImageSource::Render(i)).size(px(size)).rounded_full().object_fit(ObjectFit::Cover)
}

/// The photo id a row asks for, when it has one.
pub fn photo_id(contact_id: Option<&str>, has_photo: bool) -> Option<SharedString> {
    contact_id.filter(|_| has_photo).filter(|s| !s.is_empty()).map(|s| SharedString::from(s.to_string()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_decodes() {
        assert_eq!(super::base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(super::base64("aGVsbG8gd29ybGQ").unwrap(), b"hello world");
        assert!(super::base64("a$").is_none());
    }
}
