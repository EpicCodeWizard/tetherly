//! The Photos window, after the iOS 26 Photos app:
//! plain glass bars over an edge-to-edge grid. Library (Years, Months, All) and Collections, the
//! viewer with the strip and the video player, the upload sheet, jobs and drops.
//!
//! The window is built ahead (core prewarms it) and only hidden on close, so an opening shows a
//! page that already rendered. Each hide starts a clean view for the next opening; no listing, refresh or retry runs while hidden. The library's listing and the
//! thumbnails are kept for the window's life.

mod collections;
mod data;
mod grid;
mod groups;
mod originals;
mod player;
mod pool;
mod prefs;
mod strip;
mod text;
mod thumbs;
mod upload;
mod video;
mod viewer;
mod widgets;

/// The decode pool, for the phone's avatars (GPUI-DESIGN.md 4.8).
#[allow(unused_imports)]
pub use pool::{decode as decode_image, submit as decode_submit};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use tetherly_core::features::photos as api;
use tetherly_core::uiwin::PHOTOS;

use crate::core::bus;
use crate::core::types::Gate;
use crate::i18n::{t, tf};
use crate::theme::{self, PhotosColors};
use crate::ui::{Icon, Tip, TitleBar};
use crate::windows;

use collections::{Collections, CollectionsEvent};
use data::{Album, AlbumData, AlbumKind, Date, Item, JobKind, Progress, bg_try, count, num, range_text};
use grid::{Grid, GridEvent, LEVELS, Selection};
use groups::{Group, Groups, GroupsEvent};
use originals::Originals;
use thumbs::Thumbs;
use upload::{NewAlbumSheet, SheetEvent, UploadSheet};
use viewer::{Viewer, ViewerEvent};
use widgets::Glass;

/// Change notices, reconnects and failures all retry through whatever link is up now; this only
/// catches what the gate listener misses.
const RETRY: Duration = Duration::from_secs(15);
/// Finished jobs leave after this long.
const JOB_LINGER: Duration = Duration::from_secs(8);

pub fn register() {
    windows::register(PHOTOS, |window, cx| cx.new(|cx| PhotosApp::new(window, cx)).into());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Library,
    Collections,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibView {
    Years,
    Months,
    All,
}

impl LibView {
    fn name(self) -> &'static str {
        match self {
            LibView::Years => "years",
            LibView::Months => "months",
            LibView::All => "all",
        }
    }

    fn from_pref(s: &str) -> LibView {
        match s {
            "years" => LibView::Years,
            "months" => LibView::Months,
            _ => LibView::All,
        }
    }
}

pub struct PhotosApp {
    shown: bool,
    tab: Tab,
    lib_view: LibView,
    level: usize,
    aspect: bool,
    albums: Vec<Album>,
    albums_err: SharedString,
    album: Option<Album>,
    library: Entity<AlbumData>,
    album_data: Option<Entity<AlbumData>>,
    thumbs: Entity<Thumbs>,
    originals: Entity<Originals>,
    sel: Entity<Selection>,
    collections: Entity<Collections>,
    grid: Option<(Arc<str>, Entity<Grid>)>,
    groups: Option<(LibView, Entity<Groups>)>,
    viewer: Option<Entity<Viewer>>,
    sheet: Option<Entity<UploadSheet>>,
    new_album: Option<Entity<NewAlbumSheet>>,
    /// Collections asked for the New album alert; opened on the next render (it needs the window)
    new_album_open: bool,
    jobs: BTreeMap<u64, Progress>,
    range: SharedString,
    jump: Option<usize>,
    month_focus: Option<(i32, u32)>,
    menu: bool,
    selecting_all: bool,
    gate_key: Option<String>,
    retry_task: Option<Task<()>>,
    job_task: Option<Task<()>>,
    toast_task: Option<Task<()>>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
    _bus: Vec<bus::Sub>,
    _child_subs: Vec<Subscription>,
}

impl PhotosApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let p = prefs::get();
        let thumbs = cx.new(|cx| Thumbs::new(window, cx));
        let originals = cx.new(|cx| Originals::new(window, cx));
        let library = cx.new(|_| AlbumData::new(Arc::from("")));
        let sel = cx.new(|_| Selection::default());
        let collections = cx.new(|cx| Collections::new(thumbs.clone(), cx));
        let me = cx.entity();
        let bus_subs = vec![
            bus::on_signal(&me, "photos://changed", |this: &mut Self, cx| this.refresh_if_shown(cx)),
            bus::on_entity(&me, "photos://progress", |this: &mut Self, p: Progress, cx| this.progress(p, cx)),
            // a transport came or went: failed requests get another try. Only Photos' own gate
            bus::on_entity(&me, "features://gate", |this: &mut Self, gates: Vec<Gate>, cx| {
                let key = gates
                    .iter()
                    .find(|g| g.feature == "photos")
                    .map(|g| format!("{}|{}|{}|{:?}", g.ready, g.allowed, g.link, g.transport))
                    .unwrap_or_default();
                if this.gate_key.as_deref() == Some(key.as_str()) {
                    return;
                }
                this.gate_key = Some(key);
                this.refresh_if_shown(cx);
            }),
            bus::on_signal(&me, "photos://window-hidden", |this: &mut Self, cx| this.hidden(cx)),
            bus::on_signal(&me, "photos://window-shown", |this: &mut Self, cx| this.set_shown(cx)),
        ];
        let subs = vec![
            cx.observe(&library, |this: &mut Self, _, cx| {
                this.update_retry(cx);
                cx.notify();
            }),
            cx.observe(&sel, |_, _, cx| cx.notify()),
            cx.subscribe(&collections, |this: &mut Self, _, e: &CollectionsEvent, cx| match e {
                CollectionsEvent::Open(a) => this.open_album(a.clone(), cx),
                CollectionsEvent::NewAlbum => {
                    this.new_album_open = true;
                    cx.notify();
                }
            }),
            // a window opened cold (not prewarmed) is shown without a shown event
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if window.is_window_active() && !this.shown && windows::is_visible(PHOTOS) {
                    this.set_shown(cx);
                }
                if window.is_window_active() && this.viewer.is_none() && this.sheet.is_none() && this.new_album.is_none() {
                    window.focus(&this.focus, cx);
                }
            }),
        ];
        let tab = if p.tab == "collections" { Tab::Collections } else { Tab::Library };
        let level = if p.zoom_level < LEVELS.len() { p.zoom_level } else { grid::DEFAULT_LEVEL };
        let mut app = PhotosApp {
            shown: false,
            tab,
            lib_view: LibView::from_pref(&p.view),
            level,
            aspect: p.aspect,
            albums: Vec::new(),
            albums_err: SharedString::default(),
            album: None,
            library,
            album_data: None,
            thumbs,
            originals,
            sel,
            collections,
            grid: None,
            groups: None,
            viewer: None,
            sheet: None,
            new_album: None,
            new_album_open: false,
            jobs: BTreeMap::new(),
            range: SharedString::default(),
            jump: None,
            month_focus: None,
            menu: false,
            selecting_all: false,
            gate_key: None,
            retry_task: None,
            job_task: None,
            toast_task: None,
            focus: cx.focus_handle(),
            _subs: subs,
            _bus: bus_subs,
            _child_subs: Vec::new(),
        };
        // the first page and the albums load while the window is still hidden (prewarm), so the
        // first opening has content
        app.library.update(cx, |d, cx| d.ensure(0, 1, cx));
        app.load_albums(cx);
        app.check_knob(window, cx);
        app
    }

    /// Screenshots without a pointer: `TETHERLY_GPUI_PHOTOS=open|viewer|video|live|info|collections|
    /// years|months|upload|newalbum|select` opens the window and that screen once the listing is in.
    fn check_knob(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(mode) = std::env::var("TETHERLY_GPUI_PHOTOS") else { return };
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(800)).await;
            crate::core::send(|_| {
                let _ = tetherly_core::uiwin::open(crate::core::app(), PHOTOS);
            });
            for _ in 0..100 {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let ready = this.update(cx, |a, cx| a.library.read(cx).total.is_some()).unwrap_or(true);
                if ready {
                    break;
                }
            }
            cx.background_executor().timer(Duration::from_millis(600)).await;
            let _ = this.update_in(cx, |a, window, cx| {
                let first = |a: &Self, cx: &App, kind: Option<data::Kind>| {
                    let d = a.library.read(cx);
                    (0..d.total.unwrap_or(0).min(2000)).find(|i| d.item(*i).is_some_and(|x| kind.is_none_or(|k| x.kind == k)))
                };
                match mode.as_str() {
                    "viewer" | "info" => {
                        if let Some(i) = first(a, cx, None) {
                            a.open_viewer(i, window, cx);
                            if mode == "info"
                                && let Some(v) = &a.viewer
                            {
                                v.update(cx, |v, cx| {
                                    v.show_info = true;
                                    cx.notify();
                                });
                            }
                        }
                    }
                    "video" | "live" => {
                        let k = if mode == "video" { data::Kind::Video } else { data::Kind::Live };
                        if let Some(i) = first(a, cx, Some(k)) {
                            a.open_viewer(i, window, cx);
                            if let Some(v) = &a.viewer {
                                v.update(cx, |v, cx| v.play_video(cx));
                            }
                        }
                    }
                    "collections" => a.set_tab(Tab::Collections),
                    "years" => a.set_view(LibView::Years),
                    "months" => a.set_view(LibView::Months),
                    "upload" => a.open_sheet(Vec::new(), window, cx),
                    "newalbum" => a.open_new_album(window, cx),
                    "select" => {
                        a.set_selecting(true, cx);
                        let ids: Vec<Arc<str>> = {
                            let d = a.library.read(cx);
                            let t = d.total.unwrap_or(0);
                            (t.saturating_sub(5)..t).filter_map(|i| d.item(i).map(|x| x.id.clone())).collect()
                        };
                        a.sel.update(cx, |s, cx| {
                            s.ids.extend(ids);
                            cx.notify();
                        });
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_shown(&mut self, cx: &mut Context<Self>) {
        if self.shown {
            return;
        }
        self.shown = true;
        self.refresh(cx);
        cx.notify();
    }

    /// Hidden: the next opening starts clean, and nothing is asked meanwhile.
    fn hidden(&mut self, cx: &mut Context<Self>) {
        self.shown = false;
        let p = prefs::get();
        self.tab = if p.tab == "collections" { Tab::Collections } else { Tab::Library };
        self.lib_view = LibView::from_pref(&p.view);
        self.album = None;
        self.album_data = None;
        self.grid = None;
        self.groups = None;
        self.viewer = None;
        self.sheet = None;
        self.new_album = None;
        self.new_album_open = false;
        self.jobs.clear();
        self.range = SharedString::default();
        self.jump = None;
        self.month_focus = None;
        self.menu = false;
        self.selecting_all = false;
        self.retry_task = None;
        self.job_task = None;
        self._child_subs.clear();
        self.sel.update(cx, |s, _| {
            s.on = false;
            s.ids.clear();
        });
        cx.notify();
    }

    fn active(&self) -> &Entity<AlbumData> {
        match (&self.album_data, self.tab) {
            (Some(d), Tab::Collections) => d,
            _ => &self.library,
        }
    }

    fn in_album(&self) -> bool {
        self.tab == Tab::Collections && self.album.is_some()
    }

    fn grid_shown(&self) -> bool {
        (self.tab == Tab::Library && self.lib_view == LibView::All) || self.in_album()
    }

    fn load_albums(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let r = data::albums().await;
            let _ = this.update(cx, |a, cx| {
                match r {
                    Ok(list) => {
                        // keep the open album's title and count fresh
                        if let Some(cur) = &a.album
                            && let Some(n) = list.iter().find(|x| x.id == cur.id)
                        {
                            a.album = Some(n.clone());
                        }
                        a.albums = list;
                        a.albums_err = SharedString::default();
                    }
                    Err(e) => a.albums_err = e.into(),
                }
                let (albums, err) = (a.albums.clone(), a.albums_err.clone());
                a.collections.update(cx, |c, cx| c.set(albums, err, cx));
                a.update_retry(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_if_shown(&mut self, cx: &mut Context<Self>) {
        if self.shown {
            self.refresh(cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_albums(cx);
        self.library.update(cx, |d, cx| {
            d.invalidate(cx);
            // nothing listed yet: no view is mounted to ask, so ask here
            if d.total.is_none() {
                d.ensure(0, 1, cx);
            }
        });
        if let Some(d) = &self.album_data {
            d.update(cx, |d, cx| {
                d.invalidate(cx);
                if d.total.is_none() {
                    d.ensure(0, 1, cx);
                }
            });
        }
        self.thumbs.update(cx, |t, cx| t.retry(cx));
    }

    /// A background retry while something could not reach the phone.
    fn update_retry(&mut self, cx: &mut Context<Self>) {
        let failing = !self.albums_err.is_empty()
            || !self.library.read(cx).error.is_empty()
            || self.album_data.as_ref().is_some_and(|d| !d.read(cx).error.is_empty());
        if !(failing && self.shown) {
            self.retry_task = None;
            return;
        }
        if self.retry_task.is_some() {
            return;
        }
        self.retry_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(RETRY).await;
                if this.update(cx, |a, cx| a.refresh_if_shown(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn progress(&mut self, p: Progress, cx: &mut Context<Self>) {
        if p.kind == JobKind::View {
            return;
        }
        let folder = p.folder.clone().or_else(|| self.jobs.get(&p.job).and_then(|o| o.folder.clone()));
        let refresh = p.kind == JobKind::Upload && p.state == "finished";
        self.jobs.insert(p.job, Progress { folder, ..p });
        if refresh {
            self.refresh_if_shown(cx);
        }
        // finished jobs leave a while after the last change
        if self.jobs.values().any(|j| j.ended()) {
            self.job_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(JOB_LINGER).await;
                let _ = this.update(cx, |a, cx| {
                    a.jobs.retain(|_, j| !j.ended());
                    cx.notify();
                });
            }));
        }
        cx.notify();
    }

    fn open_album(&mut self, a: Album, cx: &mut Context<Self>) {
        self.set_selecting(false, cx);
        self.range = SharedString::default();
        if a.kind == AlbumKind::Library {
            self.set_tab(Tab::Library);
            self.set_view(LibView::All);
            self.album = None;
            self.album_data = None;
            cx.notify();
            return;
        }
        let d = cx.new(|_| AlbumData::new(a.id.clone()));
        d.update(cx, |d, cx| d.ensure(0, 1, cx));
        self._child_subs.push(cx.observe(&d, |this: &mut Self, _, cx| {
            this.update_retry(cx);
            cx.notify();
        }));
        self.album_data = Some(d);
        self.album = Some(a);
        cx.notify();
    }

    fn close_album(&mut self, cx: &mut Context<Self>) {
        self.album = None;
        self.album_data = None;
        self.range = SharedString::default();
        cx.notify();
    }

    fn set_tab(&mut self, t: Tab) {
        self.tab = t;
        prefs::update(|p| p.tab = if t == Tab::Collections { "collections".into() } else { "library".into() });
    }

    fn set_view(&mut self, v: LibView) {
        self.lib_view = v;
        prefs::update(|p| p.view = v.name().into());
    }

    fn set_level(&mut self, l: usize, cx: &mut Context<Self>) {
        let l = l.min(LEVELS.len() - 1);
        if l == self.level {
            return;
        }
        self.level = l;
        prefs::update(|p| p.zoom_level = l);
        if let Some((_, g)) = &self.grid {
            g.update(cx, |g, cx| g.set_level(l, cx));
        }
        cx.notify();
    }

    fn set_aspect(&mut self, a: bool, cx: &mut Context<Self>) {
        self.aspect = a;
        prefs::update(|p| p.aspect = a);
        if let Some((_, g)) = &self.grid {
            g.update(cx, |g, cx| g.set_aspect(a, cx));
        }
        cx.notify();
    }

    fn set_selecting(&mut self, on: bool, cx: &mut Context<Self>) {
        self.sel.update(cx, |s, cx| {
            s.on = on;
            s.ids.clear();
            cx.notify();
        });
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selecting_all = true;
        let data = self.active().clone();
        let task = data.update(cx, |d, cx| d.load_all(cx));
        cx.spawn(async move |this, cx| {
            let r = task.await;
            let _ = this.update(cx, |a, cx| {
                if r.is_ok() {
                    let d = data.read(cx);
                    let ids = (0..d.total.unwrap_or(0)).filter_map(|i| d.item(i).map(|x| x.id.clone())).collect();
                    a.sel.update(cx, |s, cx| {
                        s.ids = ids;
                        cx.notify();
                    });
                }
                // a failure: the retry loop picks it up
                a.selecting_all = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn show_error(&mut self, e: String, linger: bool, cx: &mut Context<Self>) {
        self.albums_err = e.into();
        if linger {
            self.toast_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = this.update(cx, |a, cx| {
                    a.albums_err = SharedString::default();
                    cx.notify();
                });
            }));
        }
        cx.notify();
    }

    fn download(&mut self, ids: Vec<Arc<str>>, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        cx.spawn(async move |this, cx| {
            if let Err(e) = bg_try(api::photos_download(ids, None, None, None, None)).await {
                let _ = this.update(cx, |a, cx| a.show_error(e, false, cx));
            }
        })
        .detach();
    }

    fn patch_fav(&mut self, id: &Arc<str>, v: bool, cx: &mut Context<Self>) {
        self.library.update(cx, |d, cx| d.patch_fav(id, v, cx));
        if let Some(d) = &self.album_data {
            d.update(cx, |d, cx| d.patch_fav(id, v, cx));
        }
    }

    fn favorite(&mut self, it: Item, cx: &mut Context<Self>) {
        let on = !it.fav;
        self.patch_fav(&it.id, on, cx);
        let id = it.id.clone();
        cx.spawn(async move |this, cx| {
            let r = bg_try(api::photos_favorite(id.to_string(), on)).await;
            let _ = this.update(cx, |a, cx| match r {
                Ok(v) if v != on => a.patch_fav(&id, v, cx),
                Ok(_) => {}
                Err(e) => {
                    a.patch_fav(&id, !on, cx);
                    a.show_error(e, true, cx);
                }
            });
        })
        .detach();
    }

    fn open_viewer(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let data = self.active().clone();
        let (thumbs, originals) = (self.thumbs.clone(), self.originals.clone());
        let v = cx.new(|cx| Viewer::new(data, thumbs, originals, index, window, cx));
        self._child_subs.push(cx.subscribe_in(&v, window, |this: &mut Self, _, e: &ViewerEvent, window, cx| match e {
            ViewerEvent::Close(i) => {
                if let Some((_, g)) = &this.grid {
                    let i = *i;
                    g.update(cx, |g, cx| g.follow(i, cx));
                }
                this.viewer = None;
                window.focus(&this.focus, cx);
                cx.notify();
            }
            ViewerEvent::Index(_) => {}
            ViewerEvent::Download(ids) => this.download(ids.clone(), cx),
            ViewerEvent::Favorite(it) => this.favorite(it.clone(), cx),
        }));
        self.viewer = Some(v);
        self.menu = false;
        cx.notify();
    }

    fn open_sheet(&mut self, paths: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = &self.sheet {
            s.update(cx, |s, cx| s.add_paths(paths, cx));
            return;
        }
        let target: Arc<str> = match &self.album {
            Some(a) if self.in_album() && a.kind == AlbumKind::User => a.id.clone(),
            _ => Arc::from(""),
        };
        let albums = self.albums.clone();
        let s = cx.new(|cx| UploadSheet::new(albums, target, paths, window, cx));
        self._child_subs.push(cx.subscribe_in(&s, window, |this: &mut Self, _, e: &SheetEvent, window, cx| match e {
            SheetEvent::Close | SheetEvent::Started => {
                this.sheet = None;
                window.focus(&this.focus, cx);
                cx.notify();
            }
            SheetEvent::AlbumCreated => this.load_albums(cx),
        }));
        self.sheet = Some(s);
        self.menu = false;
        cx.notify();
    }

    fn open_new_album(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = cx.new(|cx| NewAlbumSheet::new(window, cx));
        self._child_subs.push(cx.subscribe_in(&s, window, |this: &mut Self, _, e: &SheetEvent, window, cx| match e {
            SheetEvent::Close | SheetEvent::Started => {
                this.new_album = None;
                window.focus(&this.focus, cx);
                cx.notify();
            }
            SheetEvent::AlbumCreated => this.load_albums(cx),
        }));
        self.new_album = Some(s);
        cx.notify();
    }

    fn pick_group(&mut self, g: Group, cx: &mut Context<Self>) {
        if self.lib_view == LibView::Years {
            // the year's first month with photos
            let first = self.library.read(cx).item(g.first).and_then(|i| i.created).map(Date::from_ms);
            self.month_focus = Some((g.year, first.map_or(0, |d| d.month)));
            self.set_view(LibView::Months);
        } else {
            self.set_view(LibView::All);
            self.jump = Some(g.first);
        }
        cx.notify();
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.viewer.is_some() || self.sheet.is_some() || self.new_album.is_some() {
            return;
        }
        let k = e.keystroke.key.as_str();
        let ctrl = e.keystroke.modifiers.control;
        let selecting = self.sel.read(cx).on;
        match k {
            "escape" => {
                if self.menu {
                    self.menu = false;
                } else if selecting {
                    self.set_selecting(false, cx);
                } else if self.in_album() {
                    self.close_album(cx);
                }
            }
            "a" if ctrl && self.grid_shown() => {
                self.set_selecting(true, cx);
                self.select_all(cx);
            }
            "=" | "+" if ctrl => self.set_level(self.level + 1, cx),
            "-" if ctrl => self.set_level(self.level.saturating_sub(1), cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

fn job_text(p: &Progress) -> SharedString {
    let verb = if p.kind == JobKind::Upload { t("photos.job.adding") } else { t("photos.job.downloading") };
    let pos = tf("photos.job.position", &[("n", &(p.done + p.failed + 1).min(p.count)), ("count", &p.count)]);
    match p.state.as_str() {
        "started" => {
            if p.kind == JobKind::Upload {
                t("photos.job.preparing")
            } else {
                t("photos.job.starting")
            }
        }
        "icloud" => tf("photos.job.fromICloud", &[("verb", &verb), ("pos", &pos)]),
        "moved" => t("photos.job.reconnecting"),
        "saving" => tf("photos.job.savingOnIPhone", &[("pos", &pos)]),
        "finished" => {
            if p.failed > 0 {
                tf("photos.job.doneFailed", &[("done", &p.done), ("failed", &p.failed)])
            } else if p.kind == JobKind::Upload {
                if p.count == 1 { tf("photos.job.addedOne", &[("count", &p.count)]) } else { tf("photos.job.addedMany", &[("count", &p.count)]) }
            } else if p.done == 1 {
                tf("photos.job.savedOne", &[("count", &p.done)])
            } else {
                tf("photos.job.savedMany", &[("count", &p.done)])
            }
        }
        "failed" => p.error.clone().map(SharedString::from).unwrap_or_else(|| t("photos.job.stopped")),
        "cancelled" => t("photos.job.cancelled"),
        _ => {
            if p.count > 1 {
                tf("photos.job.verbPosition", &[("verb", &verb), ("pos", &pos)])
            } else {
                verb
            }
        }
    }
}

fn job_fraction(p: &Progress) -> f32 {
    if p.ended() {
        return 1.;
    }
    let part = match p.total.filter(|t| *t > 0) {
        Some(t) => (p.bytes.unwrap_or(0) as f32 / t as f32).min(1.),
        None => 0.,
    };
    (((p.done + p.failed) as f32 + part) / p.count.max(1) as f32).min(1.)
}

impl PhotosApp {
    fn empty(&self, p: &PhotosColors) -> Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .px(px(40.))
            .py(px(120.))
            .text_center()
            .text_size(px(15.))
            .line_height(px(20.))
            .text_color(p.label2)
            .bg(p.bg)
    }

    fn empty_title(text: SharedString, p: &PhotosColors) -> Div {
        div().max_w(px(440.)).font_family(widgets::display()).text_size(px(22.)).line_height(px(28.)).font_weight(FontWeight::BOLD).text_color(p.label).child(text)
    }

    fn body(&mut self, window: &mut Window, cx: &mut Context<Self>, p: &PhotosColors) -> AnyElement {
        if self.tab == Tab::Collections && self.album.is_none() {
            return self.collections.clone().into_any_element();
        }
        let active = self.active().clone();
        let (total, error) = {
            let d = active.read(cx);
            (d.total, d.error.clone())
        };
        if !error.is_empty() && total.is_none() {
            return self
                .empty(p)
                .child(Self::empty_title(t("photos.cantReach"), p))
                .child(div().max_w(px(440.)).child(error))
                .child(div().flex().items_center().gap(px(6.)).text_size(px(13.)).child(widgets::spinner("ph-retry-spin", 13., p.label2)).child(t("photos.tryingAgain")))
                .into_any_element();
        }
        if total == Some(0) {
            return self
                .empty(p)
                .child(Self::empty_title(t("photos.empty"), p))
                .child(
                    div()
                        .id("ph-empty-add")
                        .h(px(36.))
                        .min_w(px(64.))
                        .px(px(18.))
                        .rounded(px(18.))
                        .bg(p.blue)
                        .text_color(theme::hex(0xffffff))
                        .text_size(px(17.))
                        .line_height(px(22.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(t("photos.addPhotos"))
                        .on_click(cx.listener(|a, _, window, cx| a.open_sheet(Vec::new(), window, cx))),
                )
                .into_any_element();
        }
        if total.is_none() {
            return self.empty(p).child(widgets::spinner("ph-load-spin", 22., p.label2)).into_any_element();
        }
        if self.grid_shown() {
            let key = active.read(cx).album.clone();
            if self.grid.as_ref().is_none_or(|(k, _)| *k != key) {
                let (thumbs, sel, level, aspect) = (self.thumbs.clone(), self.sel.clone(), self.level, self.aspect);
                let g = cx.new(|cx| Grid::new(active.clone(), thumbs, sel, level, aspect, cx));
                self._child_subs.push(cx.subscribe_in(&g, window, |this: &mut Self, _, e: &GridEvent, window, cx| match e {
                    GridEvent::Open(i) => this.open_viewer(*i, window, cx),
                    GridEvent::Level(l) => this.set_level(*l, cx),
                    GridEvent::Range(a, b) => {
                        let r = range_text(*a, *b);
                        if r != this.range {
                            this.range = r;
                            cx.notify();
                        }
                    }
                }));
                self.grid = Some((key, g));
                self.groups = None;
            }
            let g = self.grid.as_ref().map(|(_, g)| g.clone()).expect("grid just made");
            if let Some(i) = self.jump.take() {
                g.update(cx, |g, cx| g.jump(i, cx));
            }
            return g.into_any_element();
        }
        // Years or Months
        self.grid = None;
        if self.groups.as_ref().is_none_or(|(v, _)| *v != self.lib_view) {
            let focus = if self.lib_view == LibView::Months { self.month_focus } else { None };
            let by_year = self.lib_view == LibView::Years;
            let (library, thumbs) = (self.library.clone(), self.thumbs.clone());
            let gr = cx.new(|cx| Groups::new(library, thumbs, by_year, focus, cx));
            self._child_subs.push(cx.subscribe(&gr, |this: &mut Self, _, e: &GroupsEvent, cx| match e {
                GroupsEvent::Pick(g) => this.pick_group(g.clone(), cx),
                GroupsEvent::Range(a, b) => {
                    let r = range_text(*a, *b);
                    if r != this.range {
                        this.range = r;
                        cx.notify();
                    }
                }
            }));
            self.groups = Some((self.lib_view, gr));
        }
        self.groups.as_ref().map(|(_, g)| g.clone().into_any_element()).unwrap_or_else(|| div().into_any_element())
    }

    fn header(&mut self, over: bool, p: &PhotosColors, dark: bool, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let titlebar_h = f32::from(theme::colors(window, cx).titlebar_h);
        let glass = if over { Glass::smoked(p) } else { Glass::plain(p, true) };
        let in_album = self.in_album();
        let selecting = self.sel.read(cx).on;
        let sel_n = self.sel.read(cx).ids.len() as u64;
        let grid_shown = self.grid_shown();
        let title: SharedString = if in_album {
            self.album.as_ref().map(|a| if a.title.is_empty() { t("photos.untitled") } else { a.title.clone().into() }).unwrap_or_default()
        } else if self.tab == Tab::Collections {
            t("photos.collections")
        } else {
            t("photos.library")
        };
        let total = self.active().read(cx).total;
        let subtitle: SharedString = if self.tab == Tab::Collections && self.album.is_none() {
            SharedString::default()
        } else if selecting {
            if sel_n > 0 { tf("photos.selectedCount", &[("count", &num(sel_n))]) } else { t("photos.selectItems") }
        } else {
            let mut parts: Vec<String> = Vec::new();
            if !self.range.is_empty() {
                parts.push(self.range.to_string());
            }
            if let (Some(n), true) = (total, grid_shown) {
                parts.push(count(n as u64).to_string());
            }
            parts.join(" \u{00b7} ").into()
        };
        let (title_c, sub_c) = if over { (theme::hex(0xffffff), theme::hexa(0xffffff, 0.92)) } else { (p.label, p.label2) };

        // the scroll edge: the window colour fading out, or dark over photos
        let (a, b, c, mid) = if over {
            (theme::hexa(0, 0.5), theme::hexa(0, 0.28), theme::hexa(0, 0.), 0.58)
        } else {
            (p.bg, theme::mix(p.bg, 0.82, theme::transparent()), theme::transparent(), 0.62)
        };
        let edge = div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .child(div().w_full().h(relative(mid)).bg(linear_gradient(180., linear_color_stop(a, 0.), linear_color_stop(b, 1.))))
            .child(div().w_full().flex_1().bg(linear_gradient(180., linear_color_stop(b, 0.), linear_color_stop(c, 1.))));

        // the header passes presses through to the grid except on its two groups (pointer-events)
        let mut left = div().flex().items_center().gap(px(12.)).min_w_0().block_mouse_except_scroll();
        if in_album {
            left = left.child(
                widgets::circle("ph-back", 44., &glass, Icon::F7("chevron_left"), 20.)
                    .tip(t("photos.collections"))
                    .on_click(cx.listener(|a, _, _, cx| a.close_album(cx))),
            );
        }
        left = left.child(
            div()
                .min_w_0()
                .child(div().text_color(title_c).overflow_hidden().child(text::line(34., 41., FontWeight::BOLD, 0.1, title).display().ellipsis()))
                .when(!subtitle.is_empty(), |d| {
                    d.child(div().mt(px(-2.)).text_color(sub_c).overflow_hidden().child(text::line(15., 20., FontWeight::SEMIBOLD, -0.1, subtitle)))
                }),
        );

        let mut right = div().flex().items_center().gap(px(10.)).flex_shrink_0().block_mouse_except_scroll();
        if !selecting {
            right = right.child(
                widgets::circle("ph-add", 44., &glass, Icon::F7("plus"), 18.)
                    .tip(t("photos.addPhotosAndVideos"))
                    .on_click(cx.listener(|a, _, window, cx| a.open_sheet(Vec::new(), window, cx))),
            );
        }
        if grid_shown && !selecting {
            let menu_open = self.menu;
            let mut wrap = div().relative().child(
                widgets::circle("ph-view-opts", 44., &glass, Icon::F7("square_grid_2x2"), 18.)
                    .when(menu_open, |d| d.bg(glass.on))
                    .when(!menu_open, |d| d.tip(t("photos.viewOptions")))
                    .on_click(cx.listener(|a, _, _, cx| {
                        a.menu = !a.menu;
                        cx.notify();
                    })),
            );
            if menu_open {
                let mg = if over { Glass::menu(p, dark) } else { Glass::plain(p, false) };
                let fade = crate::ui::motion::appear(window, cx, "ph-menu-in", crate::ui::motion::dur::pop());
                let level = self.level;
                let aspect = self.aspect;
                let panel = widgets::menu_panel(&mg, fade)
                    .id("ph-menu")
                    .child(
                        widgets::menu_row("ph-zoom-in", t("photos.zoomIn"), Some(Icon::F7("plus")), None, level >= LEVELS.len() - 1, &mg)
                            .on_click(cx.listener(|a, _, _, cx| a.set_level(a.level + 1, cx))),
                    )
                    .child(
                        widgets::menu_row("ph-zoom-out", t("photos.zoomOut"), Some(Icon::F7("minus")), None, level == 0, &mg)
                            .on_click(cx.listener(|a, _, _, cx| a.set_level(a.level.saturating_sub(1), cx))),
                    )
                    .child(widgets::menu_sep(p))
                    .child(
                        widgets::menu_row("ph-aspect", t("photos.aspectGrid"), Some(Icon::F7("square_grid_2x2")), Some(aspect), false, &mg)
                            .on_click(cx.listener(|a, _, _, cx| a.set_aspect(!a.aspect, cx))),
                    )
                    .on_mouse_down_out(cx.listener(|a, _, _, cx| {
                        a.menu = false;
                        cx.notify();
                    }));
                wrap = wrap.child(div().absolute().right_0().top(px(52.)).child(panel));
            }
            right = right.child(wrap);
        }
        if grid_shown {
            right = right.child(
                widgets::capsule("ph-select", &glass, if selecting { t("common.cancel") } else { t("photos.select") }, selecting.then_some(p.blue))
                    .on_click(cx.listener(move |a, _, _, cx| {
                        let on = !a.sel.read(cx).on;
                        a.set_selecting(on, cx);
                    })),
            );
        }

        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .child(edge)
            .child(
                div()
                    .relative()
                    .pt(px(titlebar_h - 2.))
                    .px(px(20.))
                    .pb(px(22.))
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.))
                    .child(left)
                    .child(right),
            )
    }

    fn bottom(&mut self, p: &PhotosColors, cx: &mut Context<Self>) -> Div {
        let glass_bar = Glass::plain(p, false);
        let glass = Glass::plain(p, true);
        let selecting = self.sel.read(cx).on;
        let sel_n = self.sel.read(cx).ids.len() as u64;
        let fg = p.label;
        let blue = p.blue;
        let on_bg = p.on;

        // jobs: the newest three
        let live: Vec<Progress> = self.jobs.values().rev().take(3).cloned().collect();
        let fill3 = p.fill3;
        let jobs = div().flex().flex_col().items_center().gap(px(6.)).children(live.into_iter().map(|j| {
            let job = j.job;
            let small = |id: (&'static str, usize)| {
                div()
                    .id(id)
                    .h(px(26.))
                    .min_w(px(26.))
                    .px(px(7.))
                    .rounded(px(14.))
                    .bg(fill3)
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
            };
            let row = glass_bar
                .apply(div())
                .flex()
                .items_center()
                .gap(px(10.))
                .pt(px(8.))
                .pb(px(8.))
                .pr(px(10.))
                .pl(px(14.))
                .rounded(px(22.))
                .text_size(px(13.))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .child(widgets::ring(job_fraction(&j), 16., blue))
                .child(job_text(&j));
            if !j.ended() {
                row.child(small(("ph-job-x", job as usize)).child(Icon::F7("xmark").el(px(11.), fg)).tip(t("common.cancel")).on_click(move |_, _, _| {
                    tetherly_core::rt::spawn(async move { api::photos_cancel(job) });
                }))
            } else if j.kind == JobKind::Download && j.done > 0 && j.folder.is_some() {
                let folder = j.folder.clone().unwrap_or_default();
                row.child(small(("ph-job-show", job as usize)).px(px(10.)).text_color(blue).child(Icon::F7("folder").el(px(15.), blue)).child(t("photos.show")).on_click(
                    move |_, _, _| {
                        let f = folder.clone();
                        tetherly_core::rt::spawn_blocking(move || {
                            let _ = api::photos_reveal(f);
                        });
                    },
                ))
            } else {
                row
            }
        }));

        let bar = if selecting {
            let n = sel_n;
            div().flex().items_center().gap(px(10.)).justify_center().child(
                glass_bar
                    .apply(div())
                    .h(px(52.))
                    .px(px(6.))
                    .py(px(4.))
                    .rounded(px(26.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    // with a tip, the tooltip's anchor span matches `.ph-select-bar > span` too: 150 wide,
                    // the button at its left; with nothing selected there is no tip and no span
                    .child(div().when(n > 0, |d| d.min_w(px(150.))).flex().child(
                        div()
                            .id("ph-sel-dl")
                            .size(px(44.))
                            .rounded(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(n == 0, |d| d.opacity(0.3))
                            .when(n > 0, |d| {
                                d.hover(move |s| s.bg(on_bg)).tip(t("photos.downloadToPc")).on_click(cx.listener(|a, _, _, cx| {
                                    let ids: Vec<Arc<str>> = a.sel.read(cx).ids.iter().cloned().collect();
                                    a.download(ids, cx);
                                }))
                            })
                            .child(Icon::F7("square_arrow_down").el(px(21.), fg)),
                    ))
                    .child(div().min_w(px(150.)).flex().justify_center().child(text::line(
                        15.,
                        20.,
                        FontWeight::SEMIBOLD,
                        -0.1,
                        if n == 0 {
                            t("photos.selectItems")
                        } else if n == 1 {
                            tf("photos.itemSelectedOne", &[("count", &num(n))])
                        } else {
                            tf("photos.itemSelectedMany", &[("count", &num(n))])
                        },
                    )))
                    .child(
                        div()
                            .id("ph-sel-all")
                            .h(px(44.))
                            .min_w(px(108.))
                            .px(px(16.))
                            .rounded(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(blue)
                            .hover(move |s| s.bg(on_bg))
                            .child(if self.selecting_all {
                                widgets::spinner("ph-sel-spin", 14., blue).into_any_element()
                            } else if n > 0 {
                                text::line(17., 22., FontWeight::NORMAL, -0.2, t("photos.deselectAll")).into_any_element()
                            } else {
                                text::line(17., 22., FontWeight::NORMAL, -0.2, t("photos.selectAll")).into_any_element()
                            })
                            .on_click(cx.listener(|a, _, _, cx| {
                                if a.sel.read(cx).ids.is_empty() {
                                    a.select_all(cx);
                                } else {
                                    a.sel.update(cx, |s, cx| {
                                        s.ids.clear();
                                        cx.notify();
                                    });
                                }
                            })),
                    ),
            )
        } else {
            let tab = self.tab;
            let tab_btn = |id: &'static str, on: bool, icon: &'static str, label: SharedString| {
                div()
                    .id(id)
                    .w(px(94.))
                    .h(px(54.))
                    .pt(px(5.))
                    .rounded(px(27.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(1.))
                    .text_color(if on { blue } else { fg })
                    .when(on, |d| d.bg(on_bg))
                    .child(Icon::F7(icon).el(px(24.), if on { blue } else { fg }))
                    .child(text::line(10., 12., FontWeight::SEMIBOLD, 0.1, label))
            };
            let tabs = glass_bar
                .apply(div())
                .flex()
                .p(px(4.))
                .rounded(px(31.))
                .h(px(62.))
                .child(tab_btn("ph-tab-lib", tab == Tab::Library, "photo_fill_on_rectangle_fill", t("photos.library")).on_click(cx.listener(|a, _, _, cx| {
                    if a.tab == Tab::Library && a.lib_view != LibView::All {
                        a.set_view(LibView::All);
                    }
                    a.set_tab(Tab::Library);
                    cx.notify();
                })))
                .child(tab_btn("ph-tab-col", tab == Tab::Collections, "rectangle_stack_fill", t("photos.collections")).on_click(cx.listener(|a, _, _, cx| {
                    a.set_tab(Tab::Collections);
                    cx.notify();
                })));
            let mut row = div().flex().items_center().gap(px(10.)).child(tabs);
            if tab == Tab::Library {
                let cur = self.lib_view;
                let mut seg = glass_bar.apply(div()).flex().p(px(4.)).rounded(px(26.)).h(px(52.));
                for (v, label) in [(LibView::Years, t("photos.years")), (LibView::Months, t("photos.months")), (LibView::All, t("photos.all"))] {
                    let on = cur == v;
                    seg = seg.child(
                        div()
                            .id(SharedString::from(format!("ph-seg-{}", v.name())))
                            .px(px(20.))
                            .min_w(px(84.))
                            .rounded(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(on, |d| d.bg(on_bg))
                            .child(text::line(15., 20., if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }, -0.1, label))
                            .on_click(cx.listener(move |a, _, _, cx| {
                                a.set_view(v);
                                cx.notify();
                            })),
                    );
                }
                row = row.child(seg);
            }
            row = row.child(div().flex_1());
            if self.grid_shown() {
                let level = self.level;
                let zbtn = |id: &'static str, icon: &'static str, disabled: bool| {
                    div()
                        .id(id)
                        .size(px(44.))
                        .rounded(px(22.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(disabled, |d| d.opacity(0.3))
                        .when(!disabled, |d| d.hover(move |s| s.bg(on_bg)))
                        .child(Icon::F7(icon).el(px(17.), fg))
                };
                row = row.child(
                    glass
                        .apply(div())
                        .flex()
                        .items_center()
                        .p(px(4.))
                        .rounded(px(26.))
                        .child(
                            zbtn("ph-zoom-minus", "minus", level == 0)
                                .tip(t("photos.zoomOutTip"))
                                .when(level > 0, |d| d.on_click(cx.listener(|a, _, _, cx| a.set_level(a.level.saturating_sub(1), cx)))),
                        )
                        .child(
                            zbtn("ph-zoom-plus", "plus", level >= LEVELS.len() - 1)
                                .tip(t("photos.zoomInTip"))
                                .when(level < LEVELS.len() - 1, |d| d.on_click(cx.listener(|a, _, _, cx| a.set_level(a.level + 1, cx)))),
                        ),
                );
            }
            row
        };

        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .px(px(20.))
            .pb(px(18.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(jobs.block_mouse_except_scroll())
            .child(bar.block_mouse_except_scroll())
    }
}

impl Render for PhotosApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let th = theme::theme(cx);
        let p = th.photos.clone();
        let dark = th.dark;
        if self.new_album_open {
            self.new_album_open = false;
            self.open_new_album(window, cx);
        }
        let body = self.body(window, cx, &p);
        // a new view (tab, album, Years/Months/All, loaded or not) fades in; scrolling keeps the key
        let body_key = format!(
            "ph-body-{:?}-{:?}-{}-{}",
            self.tab,
            self.lib_view,
            self.album.as_ref().filter(|_| self.in_album()).map(|a| &*a.id).unwrap_or(""),
            self.active().read(cx).total.map_or(0, |n| if n == 0 { 1 } else { 2 })
        );
        let body_fade = crate::ui::motion::appear(window, cx, ElementId::Name(body_key.into()), crate::ui::motion::dur::swap());
        let grid_has = self.grid_shown() && self.active().read(cx).total.unwrap_or(0) > 0;
        let has_viewer = self.viewer.is_some();
        let over = grid_has && !has_viewer;
        let header = self.header(grid_has, &p, dark, window, cx);
        let bottom = self.bottom(&p, cx);

        let toast_on = !self.albums_err.is_empty() && self.library.read(cx).total.is_some();
        let toast_fade = if toast_on { crate::ui::motion::appear(window, cx, "ph-toast-in", crate::ui::motion::dur::banner()) } else { 1. };
        let toast = toast_on.then(|| {
            let g = Glass::plain(&p, false);
            div().absolute().top(px(104.)).left_0().right_0().flex().justify_center().opacity(toast_fade).child(
                g.apply(div())
                    .max_w(relative(0.7))
                    .px(px(18.))
                    .py(px(10.))
                    .rounded(px(22.))
                    .text_size(px(15.))
                    .line_height(px(20.))
                    .block_mouse_except_scroll()
                    .child(self.albums_err.clone()),
            )
        });

        // the title bar floats over the content; over photos its controls go white
        let sc = theme::colors(window, cx).clone();
        let (name_c, btn, hover_bg, hover_fg) = if over {
            (theme::hexa(0xffffff, 0.86), theme::hexa(0xffffff, 0.86), theme::hexa(0xffffff, 0.16), theme::hex(0xffffff))
        } else {
            // .tb-btn takes --muted, which photos maps to its secondary label, viewer or not
            (p.label2, p.label2, sc.hover, p.label)
        };
        let titlebar = div().absolute().top_0().left_0().right_0().child(
            TitleBar::new(window, cx)
                .bg(theme::transparent())
                .buttons(btn, hover_bg, hover_fg)
                .child(div().text_color(name_c).child(text::line(12., 16., FontWeight::SEMIBOLD, 0., t("photos.appName")))),
        );

        let user_album = match &self.album {
            Some(a) if self.in_album() && a.kind == AlbumKind::User => Some(a.title.clone()),
            _ => None,
        };
        let target: SharedString = user_album.map(SharedString::from).unwrap_or_else(|| t("photos.dropLibrary"));
        let drop_label = tf("photos.dropToAdd", &[("target", &target)]);
        let blue = p.blue;
        let dropzone = self.sheet.is_none().then(|| {
            let g = Glass::plain(&p, false);
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .invisible()
                .group_drag_over::<ExternalPaths>("ph-root", move |s| s.visible().bg(blue.opacity(0.1)).border(px(3.)).border_color(blue))
                .child(g.apply(div()).px(px(22.)).py(px(14.)).rounded(px(22.)).font_weight(FontWeight::SEMIBOLD).text_size(px(17.)).child(drop_label))
        });

        div()
            .id("ph-root")
            .group("ph-root")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(p.bg)
            .text_color(p.label)
            .text_size(px(17.))
            .line_height(px(22.))
            .on_key_down(cx.listener(|a, e: &KeyDownEvent, _, cx| a.key(e, cx)))
            .on_drop(cx.listener(|a, paths: &ExternalPaths, window, cx| {
                let list: Vec<String> = paths.paths().iter().map(|p| p.to_string_lossy().into_owned()).collect();
                if !list.is_empty() {
                    a.open_sheet(list, window, cx);
                }
            }))
            .child(div().absolute().inset_0().opacity(body_fade).child(body))
            .child(header)
            .child(bottom)
            .children(toast)
            .children(self.viewer.clone())
            .child(titlebar)
            .children(self.sheet.clone())
            .children(self.new_album.clone())
            .children(dropzone)
    }
}
