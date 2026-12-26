//! Collections: Pinned (Recents and Favorites), the user's albums, shared
//! albums and media types; each section folds, and the folding is remembered.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::data::{Album, AlbumKind, Ref, count, list_first, num};
use super::prefs;
use super::thumbs::Thumbs;
use super::text;
use super::widgets;
use crate::ui::css;
use crate::i18n::t;
use crate::theme::{self, PhotosColors};
use crate::ui::{Icon, Tip};

pub enum CollectionsEvent {
    Open(Album),
    NewAlbum,
}

impl EventEmitter<CollectionsEvent> for Collections {}

pub struct Collections {
    pub albums: Vec<Album>,
    pub error: SharedString,
    thumbs: Entity<Thumbs>,
    /// covers for albums from phones that send none (wire version 1)
    covers: HashMap<Arc<str>, Option<Ref>>,
    asking: HashSet<Arc<str>>,
    collapsed: HashSet<String>,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

const COVER_PX: u32 = 512;

impl Collections {
    pub fn new(thumbs: Entity<Thumbs>, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&thumbs, |_, _, cx| cx.notify())];
        Collections {
            albums: Vec::new(),
            error: SharedString::default(),
            thumbs,
            covers: HashMap::new(),
            asking: HashSet::new(),
            collapsed: prefs::get().collapsed.into_iter().collect(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    pub fn set(&mut self, albums: Vec<Album>, error: SharedString, cx: &mut Context<Self>) {
        self.albums = albums;
        self.error = error;
        self.ask_covers(cx);
        cx.notify();
    }

    fn cover(&self, a: &Album) -> Option<Ref> {
        a.cover.clone().or_else(|| self.covers.get(&a.id).cloned().flatten())
    }

    fn ask_covers(&mut self, cx: &mut Context<Self>) {
        let mut want = Vec::new();
        for a in &self.albums {
            if let Some(r) = self.cover(a) {
                want.push(r);
                continue;
            }
            if a.count == 0 || self.covers.contains_key(&a.id) || !self.asking.insert(a.id.clone()) {
                continue;
            }
            let id = a.id.clone();
            cx.spawn(async move |this, cx| {
                let r = list_first(id.clone()).await;
                let _ = this.update(cx, |c, cx| {
                    c.asking.remove(&id);
                    if let Ok(r) = r {
                        if let Some(r) = &r {
                            c.thumbs.update(cx, |t, _| t.one(r, COVER_PX, false));
                        }
                        c.covers.insert(id, r);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.thumbs.update(cx, |t, _| {
            for r in &want {
                t.one(r, COVER_PX, false);
            }
        });
    }

    fn toggle(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(id) {
            self.collapsed.insert(id.to_string());
        }
        let list: Vec<String> = self.collapsed.iter().cloned().collect();
        prefs::update(|p| p.collapsed = list);
        cx.notify();
    }

    fn cover_el(&self, a: &Album, p: &PhotosColors, cx: &App) -> Div {
        let now = std::time::Instant::now();
        let motion = theme::motion(cx);
        let img_ = self.cover(a).and_then(|r| self.thumbs.read(cx).peek(&r.key()).map(|e| (e.img.clone(), e.fade(now, motion).0)));
        div()
            .relative()
            .w_full()
            .aspect_ratio(1.)
            .rounded(px(18.))
            .overflow_hidden()
            .bg(p.cell)
            .when_some(img_, |d, (i, fade)| d.child(img(ImageSource::Render(i)).absolute().inset_0().size_full().object_fit(ObjectFit::Cover).opacity(fade)))
    }

    fn section(&self, id: &'static str, title: SharedString, extra: Option<AnyElement>, body: AnyElement, p: &PhotosColors, cx: &mut Context<Self>) -> Div {
        let closed = self.collapsed.contains(id);
        let (blue, fill3, fill) = (p.blue, p.fill3, p.fill);
        div()
            .mb(px(28.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .mb(px(10.))
                    .min_h(px(34.))
                    .child(div().flex_1().text_color(p.label).child(text::line(22., 28., FontWeight::BOLD, 0.1, title).display()))
                    .children(extra)
                    .child(
                        div()
                            .id(SharedString::from(format!("ph-sec-{id}")))
                            .size(px(30.))
                            .rounded_full()
                            .bg(fill3)
                            .hover(move |s| s.bg(fill))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::F7(if closed { "chevron_right" } else { "chevron_down" }).el(px(13.), blue))
                            .tip(if closed { t("photos.expand") } else { t("photos.collapse") })
                            .on_click(cx.listener(move |c, _, _, cx| c.toggle(id, cx))),
                    ),
            )
            .when(!closed, |d| d.child(body))
    }
}

fn smart_icon(title: &str, color: Hsla) -> AnyElement {
    let low = title.to_lowercase();
    let f7 = |n: &'static str| Icon::F7(n).el(px(18.), color).into_any_element();
    if low.contains("favorite") {
        f7("heart")
    } else if low.contains("video") {
        f7("videocam")
    } else if low.contains("live") {
        widgets::live_icon(18., color).into_any_element()
    } else if low.contains("selfie") {
        f7("person_crop_square")
    } else if low.contains("screenshot") {
        f7("camera_viewfinder")
    } else if low.contains("panorama") {
        f7("pano")
    } else if low.contains("raw") {
        widgets::raw_icon(18., color).into_any_element()
    } else {
        f7("star")
    }
}

/// Columns for `repeat(auto-fill, minmax(min, 1fr))` and the cell width.
fn auto_fill(width: f32, min: f32, gap: f32) -> (usize, f32) {
    let cols = (((width + gap) / (min + gap)).floor() as usize).max(1);
    (cols, (width - gap * (cols as f32 - 1.)) / cols as f32)
}

impl Render for Collections {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::theme(cx).photos.clone();
        // the thin scrollbar's gutter once the list overflows (as at its last layout)
        let gutter = css::overflows(&self.scroll, window);
        let width = f32::from(window.viewport_size().width) - 40. - if gutter { widgets::THIN } else { 0. };
        let smart: Vec<Album> = self.albums.iter().filter(|a| a.kind == AlbumKind::Smart).cloned().collect();
        let pinned: Vec<Album> = smart.iter().filter(|a| a.title.to_lowercase().contains("favorite")).cloned().collect();
        let library = self.albums.iter().find(|a| a.kind == AlbumKind::Library).cloned();
        let user: Vec<Album> = self.albums.iter().filter(|a| a.kind == AlbumKind::User).cloned().collect();
        let shared: Vec<Album> = self.albums.iter().filter(|a| a.kind == AlbumKind::Shared).cloned().collect();
        let media: Vec<Album> = smart.iter().filter(|a| !a.title.to_lowercase().contains("favorite")).cloned().collect();
        let white = theme::hex(0xffffff);
        // covers landing now fade in: frames only while one does
        let (now, motion) = (std::time::Instant::now(), theme::motion(cx));
        if self.albums.iter().any(|a| self.cover(a).is_some_and(|r| self.thumbs.read(cx).peek(&r.key()).is_some_and(|e| e.fade(now, motion).1))) {
            window.request_animation_frame();
        }

        let mut root = div()
            .id("ph-collections")
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right(px(if gutter { widgets::THIN } else { 0. }))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .bg(p.bg)
            .pt(px(104.))
            .px(px(20.))
            // the box scrolls 13 further at the end than its padding gives
            .pb(px(125.))
            .text_size(px(17.))
            .line_height(px(widgets::WHEEL_LINE))
            .text_color(p.label);

        if !self.error.is_empty() && self.albums.is_empty() {
            root = root.child(div().my(px(4.)).text_size(px(15.)).line_height(px(20.)).text_color(p.label2).child(self.error.clone()));
        }

        if library.is_some() || !pinned.is_empty() {
            let (_, cw) = auto_fill(width, 150., 12.);
            let mut tiles: Vec<(Album, SharedString)> = Vec::new();
            if let Some(l) = &library {
                tiles.push((l.clone(), t("photos.recents")));
            }
            for a in &pinned {
                tiles.push((a.clone(), a.title.clone().into()));
            }
            let els: Vec<AnyElement> = tiles
                .into_iter()
                .enumerate()
                .map(|(i, (a, name))| {
                    let a2 = a.clone();
                    div()
                        .id(("ph-pin", i))
                        .relative()
                        .w(px(cw))
                        .rounded(px(18.))
                        .child(self.cover_el(&a, &p, cx).child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .h(relative(0.45))
                                .bg(linear_gradient(0., linear_color_stop(theme::hexa(0, 0.5), 0.), linear_color_stop(theme::hexa(0, 0.), 1.))),
                        ))
                        .child(
                            div()
                                .absolute()
                                .left(px(12.))
                                .right(px(12.))
                                .bottom(px(10.))
                                .flex()
                                .text_color(white)
                                .overflow_hidden()
                                .child(text::line(15., 20., FontWeight::SEMIBOLD, -0.1, name).ellipsis()),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(CollectionsEvent::Open(a2.clone()))))
                        .into_any_element()
                })
                .collect();
            let body = div().flex().flex_wrap().gap(px(12.)).children(els).into_any_element();
            root = root.child(self.section("pinned", t("photos.pinned"), None, body, &p, cx));
        }

        let album_tiles = |list: &[Album], prefix: &'static str, this: &Self, cx: &mut Context<Self>| -> AnyElement {
            let (_, cw) = auto_fill(width, 170., 12.);
            let els: Vec<AnyElement> = list
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    let a2 = a.clone();
                    let name: SharedString = if a.title.is_empty() { t("photos.untitled") } else { a.title.clone().into() };
                    div()
                        .id((prefix, i))
                        .w(px(cw))
                        .flex()
                        .flex_col()
                        .child(this.cover_el(a, &p, cx))
                        .child(div().mt(px(8.)).flex().overflow_hidden().child(text::line(15., 20., FontWeight::NORMAL, -0.1, name).ellipsis()))
                        .child(div().flex().text_color(p.label2).child(text::line(15., 20., FontWeight::NORMAL, -0.1, num(a.count))))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(CollectionsEvent::Open(a2.clone()))))
                        .into_any_element()
                })
                .collect();
            div().flex().flex_wrap().gap_x(px(12.)).gap_y(px(18.)).children(els).into_any_element()
        };

        let (blue, fill3, fill) = (p.blue, p.fill3, p.fill);
        let new_album = div()
            .id("ph-new-album")
            .h(px(30.))
            .px(px(12.))
            .rounded(px(15.))
            .bg(fill3)
            .hover(move |s| s.bg(fill))
            .flex()
            .items_center()
            .gap(px(5.))
            .text_color(blue)
            .child(Icon::F7("plus").el(px(13.), blue))
            .child(text::line(15., 20., FontWeight::SEMIBOLD, -0.1, t("photos.newAlbum")))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(CollectionsEvent::NewAlbum)))
            .into_any_element();
        let albums_body = if user.is_empty() {
            div().my(px(4.)).text_size(px(15.)).line_height(px(20.)).text_color(p.label2).child(t("photos.noAlbums")).into_any_element()
        } else {
            album_tiles(&user, "ph-album", self, cx)
        };
        root = root.child(self.section("albums", t("photos.albums"), Some(new_album), albums_body, &p, cx));

        if !shared.is_empty() {
            let body = album_tiles(&shared, "ph-shared", self, cx);
            root = root.child(self.section("shared", t("photos.sharedAlbums"), None, body, &p, cx));
        }

        if !media.is_empty() {
            let (_, cw) = auto_fill(width, 260., 8.);
            let (bg2, fill2, label3) = (p.bg2, p.fill2, p.label3);
            let els: Vec<AnyElement> = media
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    let a2 = a.clone();
                    div()
                        .id(("ph-media", i))
                        .w(px(cw))
                        .min_h(px(52.))
                        .px(px(16.))
                        .rounded(px(22.))
                        .bg(bg2)
                        .hover(move |s| s.bg(fill2))
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(div().w(px(24.)).flex().justify_center().child(smart_icon(&a.title, blue)))
                        .child(div().flex_1().min_w_0().flex().overflow_hidden().child(text::line(17., 22., FontWeight::NORMAL, -0.2, a.title.clone()).ellipsis()))
                        .child(div().text_color(p.label2).child(text::line(17., 22., FontWeight::NORMAL, -0.2, num(a.count))))
                        .child(Icon::F7("chevron_right").el(px(14.), label3))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(CollectionsEvent::Open(a2.clone()))))
                        .into_any_element()
                })
                .collect();
            let body = div().flex().flex_wrap().gap(px(8.)).children(els).into_any_element();
            root = root.child(self.section("media", t("photos.mediaTypes"), None, body, &p, cx));
        }

        if let Some(l) = &library {
            root = root.child(
                div().mt(px(10.)).flex().justify_center().text_color(p.label2).child(text::line(13., 18., FontWeight::MEDIUM, 0., count(l.count))),
            );
        }
        let sb = self.scroll.clone();
        div()
            .absolute()
            .inset_0()
            .bg(p.bg)
            .child(root)
            .when(gutter, |d| d.child(widgets::thin_scrollbar(&sb)))
            .child(css::overflow_watch(&self.scroll, gutter))
    }
}
