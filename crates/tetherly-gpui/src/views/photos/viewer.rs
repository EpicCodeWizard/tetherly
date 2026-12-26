//! The viewer: one item between the bars, its neighbours ready on both sides.
//! The grid's thumbnail shows at once, a sharper 1024 px one next, and the original after a short
//! pause (flicking through stays on thumbnails). Videos play in place with the player bar
//! (player.rs), Live Photos play on hold or on the badge. Zoom with the wheel, a double click or
//! the keys; drag to pan, swipe to turn, pull down to close, up for details.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::data::{AlbumData, Date, Info, Item, Key, Kind, bg_try, bytes, dur};
use super::originals::{Originals, State};
use super::player::{self, Film};
use super::strip::{Strip, StripEvent};
use super::text;
use super::thumbs::Thumbs;
use super::video::{self, Video};
use super::widgets::{self, Glass};
use crate::i18n::{t, tf};
use crate::theme::{self, PhotosColors};
use crate::ui::motion::ease;
use crate::ui::{Icon, Tip};

/// Pause on a photo before its original is fetched.
const DWELL: Duration = Duration::from_millis(350);
const SLIDE_MS: f32 = 240.;
const GAP: f32 = 24.;
/// Controls leave a playing video after this long without the pointer or a key.
const HIDE_MS: u64 = 3000;
const SEEK_S: f64 = 5.;
const STAGE_TOP: f32 = 100.;
const STAGE_BOTTOM: f32 = 132.;

thread_local! {
    static INFOS: RefCell<HashMap<Arc<str>, Result<Info, String>>> = RefCell::new(HashMap::new());
}

pub enum ViewerEvent {
    Close(usize),
    Index(usize),
    Download(Vec<Arc<str>>),
    Favorite(Item),
}

impl EventEmitter<ViewerEvent> for Viewer {}

#[derive(Clone, Copy, Default)]
struct Zoom {
    z: f32,
    x: f32,
    y: f32,
}

struct SlideAnim {
    from: (f32, f32),
    to: (f32, f32),
    at: Instant,
    /// the page turns this way once it lands
    turn: Option<isize>,
}

struct PointerDrag {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    at: Instant,
    moved: bool,
    axis: Option<bool>,
    hold: Option<Task<()>>,
}

/// The playing video's texture and the task that feeds it.
pub(super) struct Playback {
    pub key: Key,
    pub video: Video,
    pub tex: Option<DynamicTexture>,
    pub tex_size: (u32, u32),
    _pump: Task<()>,
}

pub struct Viewer {
    pub(super) data: Entity<AlbumData>,
    pub(super) thumbs: Entity<Thumbs>,
    pub(super) originals: Entity<Originals>,
    strip: Entity<Strip>,
    pub(super) index: usize,
    pub(super) chrome: bool,
    pub(super) show_info: bool,
    zoom: Zoom,
    slide: (f32, f32),
    anim: Option<SlideAnim>,
    pub(super) playing: bool,
    live_play: bool,
    pub(super) video_err: Option<SharedString>,
    pub(super) decodes: bool,
    live_broken: bool,
    pub(super) want_video: bool,
    pub(super) vmenu: bool,
    pub(super) playback: Option<Playback>,
    live: Option<Playback>,
    pub(super) film: Film,
    held: Option<Key>,
    dwell: Option<Task<()>>,
    drag: Option<PointerDrag>,
    click: Option<Task<()>>,
    swipe_acc: f32,
    swipe_at: Instant,
    poke: Instant,
    auto_hidden: bool,
    hide_task: Option<Task<()>>,
    pub(super) bottom_hovered: bool,
    hovered: bool,
    opened: Instant,
    pub(super) scrub: Option<bool>,
    item_id: Option<Arc<str>>,
    info_key: Option<Arc<str>>,
    window: AnyWindowHandle,
    pub(super) focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl Viewer {
    pub fn new(data: Entity<AlbumData>, thumbs: Entity<Thumbs>, originals: Entity<Originals>, index: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let strip = cx.new(|cx| Strip::new(data.clone(), thumbs.clone(), index, cx));
        let subs = vec![
            cx.observe(&data, |this: &mut Self, _, cx| {
                this.item_changed(cx);
                cx.notify();
            }),
            cx.observe(&thumbs, |_, _, cx| cx.notify()),
            cx.observe(&originals, |this: &mut Self, _, cx| {
                this.sync_video(cx);
                cx.notify();
            }),
            cx.subscribe(&strip, |this: &mut Self, _, e: &StripEvent, cx| match e {
                StripEvent::Pick(i) => this.set_index(*i, cx),
            }),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut v = Viewer {
            data,
            thumbs,
            originals,
            strip,
            index,
            chrome: true,
            show_info: false,
            zoom: Zoom { z: 1., x: 0., y: 0. },
            slide: (0., 0.),
            anim: None,
            playing: false,
            live_play: false,
            video_err: None,
            decodes: true,
            live_broken: false,
            want_video: false,
            vmenu: false,
            playback: None,
            live: None,
            film: Film::default(),
            held: None,
            dwell: None,
            drag: None,
            click: None,
            swipe_acc: 0.,
            swipe_at: Instant::now() - Duration::from_secs(1),
            poke: Instant::now(),
            auto_hidden: false,
            hide_task: None,
            bottom_hovered: false,
            hovered: false,
            opened: Instant::now(),
            scrub: None,
            item_id: None,
            info_key: None,
            window: window.window_handle(),
            focus,
            _subs: subs,
        };
        v.item_changed(cx);
        v
    }

    pub(super) fn item(&self, cx: &App) -> Option<Item> {
        self.data.read(cx).item(self.index).cloned()
    }

    fn total(&self, cx: &App) -> usize {
        self.data.read(cx).total.unwrap_or(0)
    }

    pub fn set_index(&mut self, i: usize, cx: &mut Context<Self>) {
        if self.index == i {
            return;
        }
        self.index = i;
        cx.emit(ViewerEvent::Index(i));
        self.strip.update(cx, |s, cx| s.set_index(i, cx));
        self.item_changed(cx);
        cx.notify();
    }

    /// The listing, thumbnails and original for the item now showing.
    fn item_changed(&mut self, cx: &mut Context<Self>) {
        let index = self.index as isize;
        self.data.update(cx, |d, cx| d.ensure(index - 60, index + 60, cx));
        let total = self.total(cx);
        let it = self.item(cx);
        let id = it.as_ref().map(|i| i.id.clone());
        // the 1024 px thumbnail for this one and its neighbours
        {
            let d = self.data.read(cx);
            let mut refs = Vec::new();
            if let Some(i) = &it {
                refs.push(i.as_ref());
            }
            if self.index > 0
                && let Some(n) = d.item(self.index - 1)
            {
                refs.push(n.as_ref());
            }
            if self.index + 1 < total
                && let Some(p) = d.item(self.index + 1)
            {
                refs.push(p.as_ref());
            }
            self.thumbs.update(cx, |t, _| {
                for (k, r) in refs.iter().enumerate() {
                    t.one(r, 1024, k == 0);
                }
            });
        }
        if id == self.item_id {
            return;
        }
        // a new item: everything per item starts over
        self.item_id = id;
        self.thumbs.update(cx, |t, _| {
            t.pinned.clear();
            if let Some(i) = &it {
                t.pinned.insert(i.key());
                t.touch(&i.key());
            }
        });
        self.playing = false;
        self.live_play = false;
        self.live = None;
        self.video_err = None;
        self.decodes = true;
        self.live_broken = false;
        self.want_video = false;
        self.vmenu = false;
        self.zoom = Zoom { z: 1., x: 0., y: 0. };
        self.stop_playback(cx);
        self.film = Film::default();
        self.hold_original(cx);
    }

    /// Photos and Live Photos fetch their original after DWELL; videos only once they play.
    fn hold_original(&mut self, cx: &mut Context<Self>) {
        if let Some(k) = self.held.take() {
            self.originals.update(cx, |o, cx| o.release(&k, cx));
        }
        self.dwell = None;
        let Some(it) = self.item(cx) else { return };
        if it.kind == Kind::Video && !self.want_video {
            return;
        }
        let wait = if it.kind == Kind::Video { Duration::ZERO } else { DWELL };
        self.dwell = Some(cx.spawn(async move |this, cx| {
            if !wait.is_zero() {
                cx.background_executor().timer(wait).await;
            }
            let _ = this.update(cx, |v, cx| {
                if v.item_id.as_deref() != Some(&*it.id) {
                    return;
                }
                v.originals.update(cx, |o, cx| o.want(&it, cx));
                v.held = Some(it.key());
            });
        }));
    }

    pub(super) fn orig_state(&self, cx: &App) -> Option<(State, f32, bool, bool, bool, Option<SharedString>)> {
        let it = self.item(cx)?;
        let o = self.originals.read(cx).peek(&it.key())?;
        Some((o.state, o.fraction, o.icloud, o.video.is_some(), o.h264, o.error.clone()))
    }

    /// The video's path once the original is in and the player should show.
    fn player_path(&self, cx: &App) -> Option<(Key, std::path::PathBuf)> {
        let it = self.item(cx)?;
        if it.kind != Kind::Video || !self.playing || self.video_err.is_some() {
            return None;
        }
        let o = self.originals.read(cx).peek(&it.key())?;
        if o.state != State::Ready {
            return None;
        }
        Some((it.key(), o.video.clone()?))
    }

    pub(super) fn player_on(&self, cx: &App) -> bool {
        self.player_path(cx).is_some() && self.playback.is_some()
    }

    fn stop_playback(&mut self, cx: &mut Context<Self>) {
        let _ = cx;
        self.playback = None;
        self.hide_task = None;
        if self.auto_hidden {
            self.auto_hidden = false;
            self.chrome = true;
        }
    }

    /// Starts or stops the engine to match what should play.
    fn sync_video(&mut self, cx: &mut Context<Self>) {
        let want = self.player_path(cx);
        match (&want, &self.playback) {
            (Some((k, _)), Some(p)) if &p.key == k => return,
            (None, None) => return,
            _ => {}
        }
        self.playback = None;
        let Some((key, path)) = want else { return };
        let (muted, looped, rate) = player::prefs();
        self.playback = Some(self.open_video(key, &path, true, muted, looped, rate, false, cx));
        // the scrubber's frames, from a second muted engine
        self.film = Film::default();
        if self.decodes {
            self.film = player::start_film(path, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_video(&mut self, key: Key, path: &std::path::Path, autoplay: bool, muted: bool, looped: bool, rate: f64, live: bool, cx: &mut Context<Self>) -> Playback {
        let (tx, mut rx) = futures::channel::mpsc::channel::<()>(1);
        let video = Video::open(path, autoplay, muted, looped, rate, (1920, 1080), tx);
        let status = video.status.clone();
        let handle = self.window;
        let pump = cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                let frame = status.lock().ok().and_then(|mut s| s.frame.take());
                let ok = cx
                    .update_window(handle, |_, window, cx| this.update(cx, |v, cx| v.video_tick(frame, live, window, cx)).is_ok())
                    .unwrap_or(false);
                if !ok {
                    break;
                }
            }
        });
        Playback { key, video, tex: None, tex_size: (0, 0), _pump: pump }
    }

    /// A frame or a state change from the engine.
    fn video_tick(&mut self, frame: Option<video::Frame>, live: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = frame {
            let slot = if live { self.live.as_mut() } else { self.playback.as_mut() };
            if let Some(pb) = slot {
                let old = pb.tex.filter(|_| pb.tex_size == (f.w, f.h));
                let size = gpui_kit::size(DevicePixels(f.w as i32), DevicePixels(f.h as i32));
                match old {
                    Some(tex) => {
                        let b = Bounds::new(point(DevicePixels(0), DevicePixels(0)), size);
                        if let Err(e) = window.update_dynamic_texture(tex, b, &f.bytes, f.w * 4) {
                            eprintln!("photos video frame: {e}");
                        }
                    }
                    None => {
                        if let Some(t) = pb.tex.take() {
                            window.remove_dynamic_texture(t);
                        }
                        match window.create_dynamic_texture(size, &f.bytes, f.w * 4) {
                            Ok(t) => {
                                pb.tex = Some(t);
                                pb.tex_size = (f.w, f.h);
                            }
                            Err(e) => eprintln!("photos video texture: {e}"),
                        }
                    }
                }
            }
        }
        if live {
            let ended = self.live.as_ref().is_some_and(|p| p.video.status.lock().map(|s| s.ended || s.error.is_some()).unwrap_or(false));
            if ended {
                self.live_play = false;
                self.live = None;
            }
            cx.notify();
            return;
        }
        // a picture that never decodes (HEVC without the extension): H.264 next, once
        let (err, frames, time, has_video, ready, paused) = match &self.playback {
            Some(p) => match p.video.status.lock() {
                Ok(s) => (s.error, s.frames, s.time, s.has_video, s.ready, s.paused),
                Err(_) => return,
            },
            None => return,
        };
        let black = ready && time > 0.8 && (frames == 0 || !has_video);
        if matches!(err, Some(3) | Some(4)) || black {
            self.undecodable(cx);
        } else if err.is_some() {
            self.video_err = Some(t("photos.viewer.cantPlay"));
            self.playback = None;
        }
        self.schedule_hide(!paused, cx);
        cx.notify();
    }

    fn undecodable(&mut self, cx: &mut Context<Self>) {
        video::hevc_failed();
        let h264 = self.orig_state(cx).is_some_and(|o| o.4);
        self.playback = None;
        if let (Some(it), false) = (self.item(cx), h264) {
            let key = it.key();
            if let Some(k) = self.held.take() {
                self.originals.update(cx, |o, cx| o.release(&k, cx));
            }
            self.originals.update(cx, |o, cx| o.drop_original(&key, cx));
            self.hold_original(cx);
        } else {
            self.decodes = false;
            self.video_err = Some(t("photos.viewer.hevcMissing"));
        }
    }

    pub(super) fn vid_playing(&self) -> bool {
        self.playback.as_ref().is_some_and(|p| !p.video.paused())
    }

    /// While a video plays the controls go after a while; they come back on a move or a key.
    fn schedule_hide(&mut self, playing: bool, cx: &mut Context<Self>) {
        if !playing {
            self.hide_task = None;
            if self.auto_hidden {
                self.auto_hidden = false;
                self.chrome = true;
            }
            return;
        }
        if !self.chrome || self.vmenu || self.show_info || self.hide_task.is_some() {
            return;
        }
        self.hide_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let done = this
                    .update(cx, |v, cx| {
                        if !v.vid_playing() || !v.chrome || v.vmenu || v.show_info {
                            v.hide_task = None;
                            return true;
                        }
                        if v.poke.elapsed() >= Duration::from_millis(HIDE_MS) && !v.bottom_hovered && v.scrub.is_none() {
                            v.auto_hidden = true;
                            v.chrome = false;
                            v.hide_task = None;
                            cx.notify();
                            return true;
                        }
                        false
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        }));
    }

    pub(super) fn poke(&mut self, cx: &mut Context<Self>) {
        self.poke = Instant::now();
        if self.auto_hidden {
            self.auto_hidden = false;
            self.chrome = true;
            cx.notify();
        }
        let playing = self.vid_playing();
        self.schedule_hide(playing, cx);
    }

    pub(super) fn play_video(&mut self, cx: &mut Context<Self>) {
        let Some(it) = self.item(cx) else { return };
        match it.kind {
            Kind::Video => {
                if !self.want_video {
                    self.want_video = true;
                    self.hold_original(cx);
                }
                match &self.playback {
                    Some(p) => {
                        if p.video.paused() {
                            p.video.play();
                        } else {
                            p.video.pause();
                        }
                    }
                    None => self.playing = true,
                }
                self.sync_video(cx);
            }
            Kind::Live => self.set_live(true, cx),
            Kind::Photo => {}
        }
        cx.notify();
    }

    fn set_live(&mut self, on: bool, cx: &mut Context<Self>) {
        if on == self.live_play {
            return;
        }
        if !on {
            self.live_play = false;
            self.live = None;
            cx.notify();
            return;
        }
        let Some(it) = self.item(cx) else { return };
        let path = self.originals.read(cx).peek(&it.key()).and_then(|o| o.video.clone());
        let Some(path) = path.filter(|_| !self.live_broken) else { return };
        self.live_play = true;
        self.live = Some(self.open_video(it.key(), &path, true, false, false, 1.0, true, cx));
        cx.notify();
    }

    pub(super) fn go(&mut self, dir: isize, stage_w: f32, cx: &mut Context<Self>) {
        let total = self.total(cx);
        let target = if dir > 0 { self.index.checked_sub(1) } else { Some(self.index + 1).filter(|i| *i < total) };
        if target.is_none() || self.anim.is_some() {
            return;
        }
        self.animate_to((-(dir as f32) * (stage_w + GAP), 0.), Some(dir), cx);
    }

    fn animate_to(&mut self, to: (f32, f32), turn: Option<isize>, cx: &mut Context<Self>) {
        if !theme::motion(cx) {
            self.land(turn, cx);
            return;
        }
        self.anim = Some(SlideAnim { from: self.slide, to, at: Instant::now(), turn });
        cx.notify();
    }

    fn land(&mut self, turn: Option<isize>, cx: &mut Context<Self>) {
        self.anim = None;
        self.slide = (0., 0.);
        if let Some(dir) = turn {
            let i = (self.index as isize - dir).max(0) as usize;
            self.set_index(i, cx);
        }
        cx.notify();
    }

    fn fit(x: Option<&Item>, stage: (f32, f32)) -> (f32, f32) {
        let Some(x) = x else { return (0., 0.) };
        if stage.0 <= 0. {
            return (0., 0.);
        }
        let (w, h) = (if x.w > 0 { x.w as f32 } else { 4. }, if x.h > 0 { x.h as f32 } else { 3. });
        let s = (stage.0 / w).min(stage.1 / h);
        (w * s, h * s)
    }

    fn clamp(&self, z: f32, x: f32, y: f32, bx: (f32, f32), stage: (f32, f32)) -> Zoom {
        let mx = ((bx.0 * z - stage.0) / 2.).max(0.);
        let my = ((bx.1 * z - stage.1) / 2.).max(0.);
        Zoom { z, x: x.clamp(-mx, mx), y: y.clamp(-my, my) }
    }

    fn zoom_at(&mut self, z: f32, cx_: f32, cy: f32, bx: (f32, f32), stage: (f32, f32), max_z: f32) {
        let nz = z.clamp(1., max_z);
        if nz <= 1.0 {
            self.zoom = Zoom { z: 1., x: 0., y: 0. };
            return;
        }
        // the point under the pointer stays put
        let px_ = cx_ - stage.0 / 2.;
        let py = cy - stage.1 / 2.;
        let k = nz / self.zoom.z;
        self.zoom = self.clamp(nz, px_ - (px_ - self.zoom.x) * k, py - (py - self.zoom.y) * k, bx, stage);
    }

    fn info_for(&mut self, it: &Item, cx: &mut Context<Self>) -> Option<Result<Info, String>> {
        let have = INFOS.with(|m| m.borrow().get(&it.id).cloned());
        if have.as_ref().is_some_and(|r| r.is_ok()) {
            return have;
        }
        if self.info_key.as_deref() != Some(&*it.id) {
            self.info_key = Some(it.id.clone());
            let id = it.id.clone();
            cx.spawn(async move |this, cx| {
                let r = bg_try(tetherly_core::features::photos::photos_info(id.to_string()))
                    .await
                    .and_then(|v| serde_json::from_value::<Info>(v).map_err(|e| e.to_string()));
                INFOS.with(|m| m.borrow_mut().insert(id, r));
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        have
    }

    fn key_down(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = e.keystroke.key.as_str();
        let ch = e.keystroke.key_char.as_deref().unwrap_or("");
        let stage = self.stage(window);
        let it = self.item(cx);
        let on = self.player_on(cx);
        if on {
            self.poke(cx);
        }
        let bx = Self::fit(it.as_ref(), stage);
        let max_z = it.as_ref().filter(|_| bx.0 > 0.).map_or(3., |i| (3f32).max(i.w as f32 / bx.0 * 2.));
        let mut used = true;
        match k {
            "right" => match self.playback.as_ref().filter(|_| on) {
                Some(p) => seek_by(&p.video, SEEK_S),
                None => self.go(1, stage.0, cx),
            },
            "left" => match self.playback.as_ref().filter(|_| on) {
                Some(p) => seek_by(&p.video, -SEEK_S),
                None => self.go(-1, stage.0, cx),
            },
            "pagedown" => self.go(1, stage.0, cx),
            "pageup" => self.go(-1, stage.0, cx),
            "m" if it.as_ref().is_some_and(|i| i.kind == Kind::Video) => {
                player::toggle_mute(self.playback.as_ref().map(|p| &p.video));
            }
            "escape" => {
                if self.zoom.z > 1. {
                    self.zoom = Zoom { z: 1., x: 0., y: 0. };
                } else if self.show_info {
                    self.show_info = false;
                } else {
                    cx.emit(ViewerEvent::Close(self.index));
                }
            }
            "space" => {
                if it.as_ref().is_some_and(|i| i.kind != Kind::Photo) {
                    self.play_video(cx);
                } else {
                    self.chrome = !self.chrome;
                }
            }
            "i" => self.show_info = !self.show_info,
            _ if ch == "." => {
                if let Some(i) = it {
                    cx.emit(ViewerEvent::Favorite(i));
                }
            }
            _ if ch == "+" || ch == "=" || k == "=" => self.zoom_at(self.zoom.z * 1.5, stage.0 / 2., stage.1 / 2., bx, stage, max_z),
            _ if ch == "-" || k == "-" => self.zoom_at(self.zoom.z / 1.5, stage.0 / 2., stage.1 / 2., bx, stage, max_z),
            "0" => self.zoom = Zoom { z: 1., x: 0., y: 0. },
            _ => used = false,
        }
        if used {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn stage(&self, window: &Window) -> (f32, f32) {
        let vp = window.viewport_size();
        let (w, h) = (f32::from(vp.width), f32::from(vp.height));
        if self.show_info { (w, h * 0.4) } else { (w, (h - STAGE_TOP - STAGE_BOTTOM).max(1.)) }
    }

    fn down(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
        let mut d = PointerDrag { x, y, vx: self.zoom.x, vy: self.zoom.y, at: Instant::now(), moved: false, axis: None, hold: None };
        // press and hold plays a Live Photo, as on the phone
        if self.item(cx).is_some_and(|i| i.kind == Kind::Live) {
            d.hold = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(300)).await;
                let _ = this.update(cx, |v, cx| v.set_live(true, cx));
            }));
        }
        self.drag = Some(d);
    }

    fn moved(&mut self, e: &MouseMoveEvent, window: &Window, cx: &mut Context<Self>) {
        if self.playback.is_some() {
            self.poke(cx);
        }
        if e.pressed_button != Some(MouseButton::Left) {
            if self.drag.is_some() {
                self.drag = None;
            }
            return;
        }
        let stage = self.stage(window);
        let it = self.item(cx);
        let bx = Self::fit(it.as_ref(), stage);
        let total = self.total(cx);
        let (has_prev, has_next) = (self.index + 1 < total, self.index > 0);
        let Some(g) = self.drag.as_mut() else { return };
        let (dx, dy) = (f32::from(e.position.x) - g.x, f32::from(e.position.y) - g.y);
        if !g.moved && dx.hypot(dy) > 5. {
            g.moved = true;
            g.hold = None;
            g.axis = Some(dx.abs() > dy.abs());
        }
        if !g.moved {
            return;
        }
        let (vx, vy, axis_x) = (g.vx, g.vy, g.axis == Some(true));
        if self.zoom.z > 1. {
            self.zoom = self.clamp(self.zoom.z, vx + dx, vy + dy, bx, stage);
        } else if axis_x {
            // resistance past the ends
            let end = (dx > 0. && !has_prev) || (dx < 0. && !has_next);
            self.slide = (if end { dx / 3. } else { dx }, 0.);
        } else {
            self.slide = (0., dy);
        }
        cx.notify();
    }

    fn up(&mut self, e: &MouseUpEvent, window: &Window, cx: &mut Context<Self>) {
        let Some(g) = self.drag.take() else { return };
        let stage = self.stage(window);
        if self.live_play && !g.moved && self.item(cx).is_some_and(|i| i.kind == Kind::Live) {
            self.set_live(false, cx);
            return;
        }
        if !g.moved {
            // with the details up, a click on the photo puts them away
            if self.show_info {
                self.show_info = false;
                cx.notify();
                return;
            }
            // a single click toggles the bars; a double click zooms
            if self.click.take().is_some() {
                let it = self.item(cx);
                let bx = Self::fit(it.as_ref(), stage);
                let max_z = it.as_ref().filter(|_| bx.0 > 0.).map_or(3., |i| (3f32).max(i.w as f32 / bx.0 * 2.));
                if self.zoom.z > 1. {
                    self.zoom = Zoom { z: 1., x: 0., y: 0. };
                } else {
                    self.zoom_at(max_z.min(2.5), f32::from(e.position.x), f32::from(e.position.y) - STAGE_TOP, bx, stage, max_z);
                }
                cx.notify();
                return;
            }
            self.click = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(230)).await;
                let _ = this.update(cx, |v, cx| {
                    v.click = None;
                    v.auto_hidden = false;
                    v.chrome = !v.chrome;
                    cx.notify();
                });
            }));
            return;
        }
        if self.zoom.z > 1. {
            return;
        }
        let (dx, dy) = (f32::from(e.position.x) - g.x, f32::from(e.position.y) - g.y);
        let fast = g.at.elapsed() < Duration::from_millis(250);
        let total = self.total(cx);
        if g.axis == Some(true) {
            let dir: isize = if dx < 0. { 1 } else { -1 };
            let ok = if dir > 0 { self.index > 0 } else { self.index + 1 < total };
            if ok && (dx.abs() > stage.0 * 0.18 || (fast && dx.abs() > 40.)) {
                self.animate_to((-(dir as f32) * (stage.0 + GAP), 0.), Some(dir), cx);
                return;
            }
        } else if dy > 120. || (fast && dy > 60.) {
            cx.emit(ViewerEvent::Close(self.index));
            return;
        } else if dy < -60. {
            self.show_info = true;
        }
        self.animate_to((0., 0.), None, cx);
    }

    fn wheel(&mut self, e: &ScrollEvent, window: &Window, cx: &mut Context<Self>) {
        let stage = self.stage(window);
        let it = self.item(cx);
        let bx = Self::fit(it.as_ref(), stage);
        let max_z = it.as_ref().filter(|_| bx.0 > 0.).map_or(3., |i| (3f32).max(i.w as f32 / bx.0 * 2.));
        let d = e.delta.pixel_delta(window.line_height());
        let (dx, dy) = (-f32::from(d.x), -f32::from(d.y));
        if !e.modifiers.control && dx.abs() > dy.abs() {
            if self.zoom.z > 1. {
                self.zoom = self.clamp(self.zoom.z, self.zoom.x - dx, self.zoom.y, bx, stage);
                cx.notify();
                return;
            }
            if self.swipe_at.elapsed() < Duration::from_millis(450) {
                return;
            }
            self.swipe_acc += dx;
            if self.swipe_acc.abs() > 70. {
                let dir = if self.swipe_acc > 0. { 1 } else { -1 };
                self.swipe_acc = 0.;
                self.swipe_at = Instant::now();
                self.go(dir, stage.0, cx);
            }
            return;
        }
        let k = if e.modifiers.control { 0.01 } else { 0.0022 };
        let (px_, py) = (f32::from(e.position.x), f32::from(e.position.y) - STAGE_TOP);
        self.zoom_at(self.zoom.z * (-dy * k).exp(), px_, py, bx, stage, max_z);
        cx.notify();
    }
}

fn seek_by(v: &Video, s: f64) {
    let (t, d) = v.status.lock().map(|x| (x.time, x.duration)).unwrap_or((0., 0.));
    v.seek((t + s).clamp(0., d.max(0.)));
}

impl Drop for Playback {
    fn drop(&mut self) {
        // the texture goes with the video that fed it
        if let Some(t) = self.tex.take() {
            t.remove();
        }
    }
}

fn lens_name(i: &Info) -> Option<String> {
    let l = i.lens.clone().unwrap_or_default().to_lowercase();
    let mm = match (i.focal35, i.focal) {
        (Some(f), _) if f > 0. => tf("photos.info.mm", &[("n", &(f.round() as i64))]).to_string(),
        (_, Some(f)) if f > 0. => tf("photos.info.mm", &[("n", &format!("{f:.1}"))]).to_string(),
        _ => String::new(),
    };
    let f = match i.aperture {
        Some(a) if a > 0. => tf("photos.info.aperture", &[("n", &if a < 10. { format!("{a:.1}") } else { format!("{a:.0}") })]).to_string(),
        _ => String::new(),
    };
    let name = if l.contains("front") {
        t("photos.info.frontCamera").to_string()
    } else if l.contains("ultra wide") {
        t("photos.info.ultraWideCamera").to_string()
    } else if l.contains("telephoto") {
        t("photos.info.telephotoCamera").to_string()
    } else if l.contains("back") || l.contains("wide") {
        t("photos.info.mainCamera").to_string()
    } else {
        i.lens.clone().unwrap_or_default()
    };
    let rest = [mm, f].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if name.is_empty() && rest.is_empty() {
        return None;
    }
    Some(if !name.is_empty() && !rest.is_empty() {
        tf("photos.info.lensWithSpecs", &[("name", &name), ("rest", &rest)]).to_string()
    } else if name.is_empty() {
        rest
    } else {
        name
    })
}

fn format_name(i: &Info) -> Option<&'static str> {
    let u = i.uti.clone().or_else(|| i.name.clone()).unwrap_or_default().to_lowercase();
    // format names are file types, the same in every language
    if u.contains("heic") || u.contains("heif") {
        Some("HEIF")
    } else if u.contains("jpeg") || u.contains("jpg") {
        Some("JPEG")
    } else if u.contains("png") {
        Some("PNG")
    } else if u.contains("dng") || u.contains("raw") {
        Some("RAW")
    } else if u.contains("quicktime") || u.contains("mov") {
        Some("MOV")
    } else if u.contains("mpeg-4") || u.contains("mp4") {
        Some("MP4")
    } else {
        None
    }
}

fn exposure(s: f64) -> String {
    if s >= 1. {
        tf("photos.info.seconds", &[("n", &if s < 10. { format!("{s:.1}") } else { format!("{s:.0}") })]).to_string()
    } else {
        tf("photos.info.fraction", &[("n", &((1. / s).round() as i64))]).to_string()
    }
}

impl Viewer {
    fn info_panel(&mut self, it: &Item, p: &PhotosColors, cx: &mut Context<Self>) -> AnyElement {
        let info = self.info_for(it, cx);
        let i = info.as_ref().and_then(|r| r.as_ref().ok()).cloned();
        let d = it.created.map(Date::from_ms);
        let mp = if it.w > 0 && it.h > 0 { ((it.w as f64 * it.h as f64) / 1e6).round() as u64 } else { 0 };
        let cam = i.as_ref().filter(|i| i.make.is_some() || i.model.is_some()).map(|i| {
            let model = i.model.clone().unwrap_or_default();
            let make = i.make.clone().filter(|m| !model.starts_with(m.as_str())).unwrap_or_default();
            [make, model].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
        });
        let lens = i.as_ref().and_then(lens_name);
        let fmt_name = i.as_ref().and_then(format_name);
        let specs: Vec<String> = match &i {
            Some(i) => vec![
                i.iso.map(|n| tf("photos.info.iso", &[("n", &(n as i64))]).to_string()).unwrap_or_default(),
                match (i.focal35, i.focal) {
                    (Some(f), _) if f > 0. => tf("photos.info.mm", &[("n", &(f.round() as i64))]).to_string(),
                    (_, Some(f)) if f > 0. => tf("photos.info.mm", &[("n", &format!("{f:.1}"))]).to_string(),
                    _ => String::new(),
                },
                i.ev.map(|e| tf("photos.info.ev", &[("n", &if e == 0. { "0".to_string() } else { format!("{e:.1}") })]).to_string()).unwrap_or_default(),
                i.aperture.filter(|a| *a > 0.).map(|a| tf("photos.info.aperture", &[("n", &format!("{a:.1}"))]).to_string()).unwrap_or_default(),
                i.exposure.filter(|e| *e > 0.).map(exposure).unwrap_or_default(),
            ],
            None => vec![String::new(); 5],
        };
        let line = [
            if it.kind == Kind::Video {
                dur(it.dur.unwrap_or(0.))
            } else if mp > 0 {
                tf("photos.info.megapixels", &[("n", &mp)]).to_string()
            } else {
                String::new()
            },
            if it.w > 0 && it.h > 0 { tf("photos.info.dimensions", &[("w", &it.w), ("h", &it.h)]).to_string() } else { String::new() },
            i.as_ref().and_then(|i| i.size).map(|s| bytes(s).to_string()).unwrap_or_default(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("  \u{2022}  ");
        let head = cam.unwrap_or_else(|| if it.kind == Kind::Video { t("photos.info.video").to_string() } else { t("photos.alt.photo").to_string() });

        let muted = p.label2;
        let mut inner = div().max_w(px(600.)).mx_auto().pt(px(22.)).px(px(20.)).pb(px(104.)).w_full();
        if let Some(d) = d {
            inner = inner.child(
                div()
                    .text_size(px(17.))
                    .line_height(px(22.))
                    .child(format!("{} \u{2022} {} \u{2022} {}", d.weekday_name(), d.short_day_year(), d.time())),
            );
        }
        if let Some(name) = i.as_ref().and_then(|i| i.name.clone()) {
            let stem = match name.rfind('.') {
                Some(k) if k > 0 => name[..k].to_string(),
                _ => name,
            };
            inner = inner.child(div().mt(px(2.)).mb(px(14.)).text_size(px(15.)).line_height(px(20.)).text_color(muted).child(stem));
        }
        let mut card = div().bg(p.card).rounded(px(16.)).overflow_hidden().mt(px(12.)).child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .gap(px(10.))
                .min_h(px(44.))
                .px(px(14.))
                .text_size(px(15.))
                .line_height(px(20.))
                .bg(p.fill3)
                .child(head)
                .when_some(fmt_name, |d, f| {
                    d.child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .px(px(5.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(p.fill)
                            .text_color(muted)
                            .child(f),
                    )
                }),
        );
        card = card.child(
            div()
                .py(px(10.))
                .px(px(14.))
                .text_size(px(15.))
                .line_height(px(20.))
                .text_color(muted)
                .when_some(lens, |d, l| d.child(div().mb(px(3.)).child(l)))
                .child(div().child(line)),
        );
        if specs.iter().any(|s| !s.is_empty()) {
            let sep = p.sep;
            card = card.child(
                div().flex().border_t(px(0.33)).border_color(sep).text_size(px(12.)).line_height(px(16.)).text_color(muted).children(
                    specs.into_iter().enumerate().map(move |(k, s)| {
                        div()
                            .flex_1()
                            .text_center()
                            .py(px(10.))
                            .px(px(2.))
                            .when(k > 0, |d| d.border_l(px(0.33)).border_color(sep))
                            .child(if s.is_empty() { "-".to_string() } else { s })
                    }),
                ),
            );
        }
        inner = inner.child(card);
        if let Some(i) = &i
            && (i.place.is_some() || i.lat.is_some())
        {
            let place: SharedString = i.place.clone().map(SharedString::from).unwrap_or_else(|| t("photos.info.location"));
            let coords = match (i.lat, i.lon) {
                (Some(lat), Some(lon)) => Some(tf(
                    "photos.info.coordinates",
                    &[
                        ("lat", &format!("{:.4}", lat.abs())),
                        ("ns", &if lat >= 0. { t("photos.info.north") } else { t("photos.info.south") }),
                        ("lon", &format!("{:.4}", lon.abs())),
                        ("ew", &if lon >= 0. { t("photos.info.east") } else { t("photos.info.west") }),
                    ],
                )),
                _ => None,
            };
            inner = inner.child(
                div()
                    .bg(p.card)
                    .rounded(px(16.))
                    .mt(px(12.))
                    .py(px(12.))
                    .px(px(14.))
                    .text_size(px(15.))
                    .line_height(px(20.))
                    .child(div().text_size(px(17.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD).child(place))
                    .when_some(coords, |d, c| d.child(div().text_color(muted).child(c))),
            );
        }
        let note = |d: Div| d.flex().items_center().gap(px(6.)).text_size(px(13.)).line_height(px(18.)).mt(px(12.)).text_color(muted);
        if i.as_ref().is_some_and(|i| i.edited == Some(true)) {
            inner = inner.child(note(div()).child(t("photos.info.edited")));
        }
        match &info {
            None => inner = inner.child(note(div()).child(widgets::spinner("ph-info-spin", 14., muted)).child(t("photos.info.loadingDetails"))),
            Some(Err(e)) => inner = inner.child(note(div()).child(e.clone())),
            _ => {}
        }
        div()
            .id("ph-info")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .bg(p.sheet)
            .mt(px(14.))
            .rounded_tl(px(34.))
            .rounded_tr(px(34.))
            .shadow(vec![theme::shadow(0., -0.33, 0., 0., p.sep), theme::shadow(0., -10., 30., 0., theme::hexa(0, 0.06))])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(inner)
            .into_any_element()
    }

    fn pane(&self, x: &Item, b: (f32, f32), left: f32, top: f32, current: bool, cx: &App) -> AnyElement {
        let o = self.originals.read(cx).peek(&x.key());
        let src = o.and_then(|o| o.image.clone()).or_else(|| self.thumbs.read(cx).peek(&x.key()).map(|e| e.img.clone()));
        let mut d = div().absolute().left(px(left)).top(px(top)).w(px(b.0)).h(px(b.1));
        if let Some(src) = src {
            d = d.child(img(ImageSource::Render(src)).absolute().inset_0().size_full().object_fit(ObjectFit::Contain));
        }
        if current {
            // the playing video (or a Live Photo's motion) over the still
            let tex = if x.kind == Kind::Live && self.live_play {
                self.live.as_ref().and_then(|p| p.tex.map(|t| (t, p.tex_size)))
            } else if x.kind == Kind::Video {
                self.playback.as_ref().and_then(|p| p.tex.map(|t| (t, p.tex_size)))
            } else {
                None
            };
            let video_bg = x.kind == Kind::Video && self.playback.is_some();
            if video_bg {
                d = d.child(div().absolute().inset_0().bg(theme::hex(0)));
            }
            if let Some((tex, (tw, th))) = tex {
                d = d.child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            // object-fit: contain, the file's own aspect inside the item's box
                            let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                            let s = (bw / tw.max(1) as f32).min(bh / th.max(1) as f32);
                            let (w, h) = (tw as f32 * s, th as f32 * s);
                            let r = Bounds::new(bounds.origin + point(px((bw - w) / 2.), px((bh - h) / 2.)), size(px(w), px(h)));
                            let _ = window.paint_dynamic_texture(r, tex);
                        },
                    )
                    .absolute()
                    .inset_0()
                    .size_full(),
                );
            }
        }
        d.into_any_element()
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let th = theme::theme(cx);
        let p = th.photos.clone();
        let dark_mode = th.dark;
        let titlebar_h = theme::colors(window, cx).titlebar_h;
        let stage = self.stage(window);
        let total = self.total(cx);
        let it = self.item(cx);
        let white = theme::hex(0xffffff);

        // the slide's frame
        if let Some(a) = &self.anim {
            let t = (a.at.elapsed().as_secs_f32() * 1000. / SLIDE_MS).min(1.);
            let e = ease::photos(t);
            self.slide = (a.from.0 + (a.to.0 - a.from.0) * e, a.from.1 + (a.to.1 - a.from.1) * e);
            if t >= 1. {
                let turn = a.turn;
                widgets::later(cx, move |v, cx| v.land(turn, cx));
            } else {
                window.request_animation_frame();
            }
        }
        // opening fade and the dark stage when the bars go
        let open = crate::ui::motion::since(window, cx, self.opened, crate::ui::motion::dur::modal());
        let dark = crate::ui::motion::toggle(window, cx, "ph-viewer-dark", !self.chrome, Duration::from_millis(250), ease::css);
        let bars = crate::ui::motion::toggle(window, cx, "ph-viewer-bars", self.chrome, Duration::from_millis(200), ease::css);
        let bg = crate::ui::motion::lerp_color(p.bg, theme::hex(0), dark);

        let Some(it) = it else {
            return div()
                .id("ph-viewer")
                .track_focus(&self.focus)
                .absolute()
                .inset_0()
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .child(widgets::spinner("ph-viewer-spin", 22., p.label2))
                .into_any_element();
        };

        // video size follows the box it shows in
        let bx = Self::fit(Some(&it), stage);
        if let Some(pb) = &self.playback {
            let s = window.scale_factor();
            pb.video.set_size((bx.0 * self.zoom.z * s) as u32, (bx.1 * self.zoom.z * s) as u32);
        }

        let pull = self.slide.1.max(0.);
        let fade = 1. - (pull / 500.).min(0.6);
        let is_video = it.kind == Kind::Video;
        let player_on = self.player_on(cx);
        let orig = self.orig_state(cx);
        let prev = if self.index + 1 < total { self.data.read(cx).item(self.index + 1).cloned() } else { None };
        let next = if self.index > 0 { self.data.read(cx).item(self.index - 1).cloned() } else { None };

        // panes: the current one zoomed and dragged, the neighbours a stage apart
        let mut stage_el = div()
            .id("ph-stage")
            .relative()
            .w_full()
            .h(px(stage.1))
            .flex_shrink_0()
            .mt(px(STAGE_TOP))
            .when(!self.show_info, |d| d.mb(px(STAGE_BOTTOM)))
            .overflow_hidden()
            .opacity(fade);
        if stage.0 > 0. {
            for (x, off) in [(prev.as_ref(), -(stage.0 + GAP)), (next.as_ref(), stage.0 + GAP)] {
                if let Some(x) = x {
                    let b = Self::fit(Some(x), stage);
                    stage_el = stage_el.child(self.pane(x, b, (stage.0 - b.0) / 2. + self.slide.0 + off, (stage.1 - b.1) / 2., false, cx));
                }
            }
            let z = self.zoom.z * (1. - pull / 2000.);
            let (w, h) = (bx.0 * z, bx.1 * z);
            let left = (stage.0 - w) / 2. + self.slide.0 + self.zoom.x;
            let top = (stage.1 - h) / 2. + self.slide.1 + self.zoom.y;
            stage_el = stage_el.child(self.pane(&it, (w, h), left, top, true, cx));
        }
        if is_video && !player_on {
            let loading = self.want_video && orig.as_ref().is_some_and(|o| o.0 == State::Loading);
            let frac = orig.as_ref().map_or(0., |o| o.1);
            stage_el = stage_el.child(
                div().absolute().inset_0().flex().items_center().justify_center().child(
                    div()
                        .id("ph-play")
                        .size(px(72.))
                        .rounded_full()
                        .bg(theme::hexa(0x1e1e1e, 0.62))
                        .shadow(vec![theme::inset(0., 0.5, 0., 0., theme::hexa(0xffffff, 0.35))])
                        .flex()
                        .items_center()
                        .justify_center()
                        .pl(px(if loading { 0. } else { 4. }))
                        .child(if loading { widgets::ring(frac, 30., white).into_any_element() } else { Icon::F7("play_fill").el(px(28.), white).into_any_element() })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|v, _, _, cx| v.play_video(cx))),
                ),
            );
        }
        let failed_text = self.video_err.clone().or_else(|| {
            orig.as_ref().filter(|o| self.want_video && o.0 == State::Failed).and_then(|o| o.5.clone())
        });
        if let Some(msg) = failed_text {
            stage_el = stage_el.child(
                div().absolute().left_0().right_0().bottom(px(20.)).flex().justify_center().child(
                    div()
                        .max_w(px(480f32.min(stage.0 - 40.)))
                        .bg(theme::hexa(0x1e1e1e, 0.72))
                        .text_color(white)
                        .px(px(18.))
                        .py(px(10.))
                        .rounded(px(20.))
                        .text_size(px(15.))
                        .line_height(px(20.))
                        .text_center()
                        .child(msg),
                ),
            );
        }
        // previous and next: glass circles on the sides, shown on hover
        let nav_vis = if self.hovered && (self.chrome || self.hovered) { 1. } else { 0. };
        let nav_fade = crate::ui::motion::tween(window, cx, "ph-nav-fade", nav_vis, Duration::from_millis(180), ease::css);
        let glass = Glass::plain(&p, true);
        let nav = |id: &'static str, icon: &'static str, tip: SharedString, dir: isize, left_side: bool, cx: &mut Context<Self>| {
            let sw = stage.0;
            div()
                .absolute()
                .top(px(stage.1 / 2. - 22.))
                .when(left_side, |d| d.left(px(20.)))
                .when(!left_side, |d| d.right(px(20.)))
                .opacity(nav_fade)
                .child(
                    widgets::circle(id, 44., &glass, Icon::F7(icon), 19.)
                        .tip(tip)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |v, _, _, cx| v.go(dir, sw, cx))),
                )
        };
        if prev.is_some() {
            let tip = if player_on { t("photos.viewer.previousPageTip") } else { t("photos.viewer.previousArrowTip") };
            stage_el = stage_el.child(nav("ph-prev", "chevron_left", tip, -1, true, cx));
        }
        if next.is_some() {
            let tip = if player_on { t("photos.viewer.nextPageTip") } else { t("photos.viewer.nextArrowTip") };
            stage_el = stage_el.child(nav("ph-next", "chevron_right", tip, 1, false, cx));
        }
        let stage_el = stage_el
            .on_mouse_down(MouseButton::Left, cx.listener(|v, e: &MouseDownEvent, _, cx| v.down(e, cx)))
            .on_mouse_move(cx.listener(|v, e: &MouseMoveEvent, window, cx| v.moved(e, window, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|v, e: &MouseUpEvent, window, cx| v.up(e, window, cx)))
            .on_scroll(cx.listener(|v, e: &ScrollEvent, window, cx| v.wheel(e, window, cx)));

        // the top bar: back, the date on glass, the original's progress
        let d = it.created.map(Date::from_ms);
        let fg = p.label;
        let date_box = glass
            .apply(div())
            .h(px(48.))
            .min_w(px(180.))
            .px(px(22.))
            .rounded(px(24.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(text::line(17., 21., FontWeight::SEMIBOLD, -0.2, d.map(|d| SharedString::from(d.day_label())).unwrap_or_else(|| t("photos.undated"))))
            .when_some(d, |b, d| b.child(text::line(12., 15., FontWeight::NORMAL, 0., d.time())));
        let chip = orig.as_ref().filter(|o| o.0 == State::Loading && !is_video).map(|o| {
            let (frac, icloud) = (o.1, o.2);
            glass
                .apply(div().id("ph-chip"))
                .h(px(30.))
                .px(px(12.))
                .rounded(px(15.))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .line_height(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.label2)
                .child(if frac > 0. { widgets::ring(frac, 14., p.label2).into_any_element() } else { widgets::spinner("ph-chip-spin", 14., p.label2).into_any_element() })
                .child(if icloud { t("photos.viewer.icloud") } else { t("photos.viewer.hd") })
                .tip(if icloud { t("photos.viewer.icloudTip") } else { t("photos.viewer.originalTip") })
        });
        let top_bar = div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(f32::from(titlebar_h) + 4. - 8. * (1. - bars)))
            .px(px(20.))
            .flex()
            .items_center()
            .justify_between()
            .opacity(bars)
            .child(
                widgets::circle("ph-back", 44., &glass, Icon::F7("chevron_left"), 20.)
                    .tip(t("photos.viewer.backTip"))
                    .on_click(cx.listener(|v, _, _, cx| cx.emit(ViewerEvent::Close(v.index)))),
            )
            .child(div().min_w(px(44.)).flex().justify_end().children(chip));
        // absolute in a 44 high centred row: its static place is 2 above the row
        let date_layer = div().absolute().left_0().right_0().top(px(f32::from(titlebar_h) + 2. - 8. * (1. - bars))).flex().justify_center().opacity(bars).child(date_box);

        // the LIVE badge
        let live_badge = (it.kind == Kind::Live).then(|| {
            let on = self.live_play;
            let col = if on { p.yellow } else { p.label2 };
            div().absolute().left(px(20.)).top(px(f32::from(titlebar_h) + 60.)).opacity(bars).child(
                glass
                    .apply(div().id("ph-live"))
                    .h(px(24.))
                    .pl(px(6.))
                    .pr(px(9.))
                    .rounded(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(11.))
                    .line_height(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(col)
                    .child(widgets::live_icon(15., col))
                    .child(t("photos.viewer.liveBadge"))
                    .when(on, |d| d.child(Icon::F7("pause_fill").el(px(10.), col)))
                    .tip(t("photos.viewer.playLiveTip"))
                    .on_hover(cx.listener(|v, h: &bool, _, cx| v.set_live(*h, cx)))
                    .on_click(cx.listener(|v, _, _, cx| {
                        let on = !v.live_play;
                        v.set_live(on, cx);
                    })),
            )
        });

        // the bottom: the player or the strip, then the tools
        let fav = it.fav;
        let info_on = self.show_info;
        let (blue, on_bg) = (p.blue, glass.on);
        let pill_btn = |id: &'static str, icon: &'static str, active: bool| {
            div()
                .id(id)
                .w(px(48.))
                .h(px(44.))
                .rounded(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(on_bg))
                .child(Icon::F7(icon).el(px(21.), if active { blue } else { fg }))
        };
        let id_dl = it.id.clone();
        let it_fav = it.clone();
        let tools = div()
            .px(px(20.))
            .flex()
            .items_center()
            .child(
                div().flex_1().child(
                    widgets::circle("ph-dl", 48., &glass, Icon::F7("square_arrow_down"), 21.)
                        .tip(t("photos.downloadToPc"))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(ViewerEvent::Download(vec![id_dl.clone()])))),
                ),
            )
            .child(
                glass
                    .apply(div())
                    .h(px(48.))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(24.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        pill_btn("ph-fav", if fav { "heart_fill" } else { "heart" }, false)
                            .tip(if fav { t("photos.viewer.unfavoriteTip") } else { t("photos.viewer.favoriteTip") })
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(ViewerEvent::Favorite(it_fav.clone())))),
                    )
                    .child(
                        pill_btn("ph-info-btn", if info_on { "info_circle_fill" } else { "info_circle" }, info_on)
                            .tip(if info_on { t("photos.viewer.hideInfoTip") } else { t("photos.viewer.infoTip") })
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.show_info = !v.show_info;
                                cx.notify();
                            })),
                    ),
            )
            .child(div().flex_1());
        let above = if self.show_info {
            None
        } else if is_video {
            Some(self.player(&it, &p, dark_mode, window, cx))
        } else {
            Some(self.strip.clone().into_any_element())
        };
        let bottom = div()
            .id("ph-vbottom")
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(18. - 8. * (1. - bars)))
            .flex()
            .flex_col()
            .gap(px(12.))
            .opacity(bars)
            .children(above)
            .child(tools)
            .on_hover(cx.listener(|v, h: &bool, _, _| v.bottom_hovered = *h));

        let info = self.show_info.then(|| self.info_panel(&it, &p, cx));
        let interactive = self.chrome;
        div()
            .id("ph-viewer")
            .track_focus(&self.focus)
            .absolute()
            .inset_0()
            .bg(bg)
            .opacity(open)
            .flex()
            .flex_col()
            .overflow_hidden()
            .occlude()
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, window, cx| v.key_down(e, window, cx)))
            .on_hover(cx.listener(|v, h: &bool, _, cx| {
                v.hovered = *h;
                cx.notify();
            }))
            .on_mouse_move(cx.listener(|v, _: &MouseMoveEvent, _, cx| {
                if v.playback.is_some() && v.poke.elapsed() > Duration::from_millis(400) {
                    v.poke(cx);
                }
            }))
            .child(stage_el)
            .children(info)
            .when(interactive || bars > 0.01, |d| d.child(top_bar).child(date_layer).children(live_badge).child(bottom))
            .into_any_element()
    }
}
