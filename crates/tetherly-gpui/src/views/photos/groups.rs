//! Years and Months: one card per year or month, oldest first, its cover a
//! favourite when there is one. Needs every date, so the whole listing loads first (with a count).

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::data::{AlbumData, Date, Kind, Ref, count_kinds, num, thumb_px};
use super::grid::HEAD;
use super::thumbs::Thumbs;
use super::text;
use super::widgets;
use crate::i18n::{t, tf};
use crate::theme;

#[derive(Clone, Debug)]
pub struct Group {
    pub year: i32,
    pub month: u32,
    /// list index of the group's oldest item: the top of the group in the grid
    pub first: usize,
    pub photos: u64,
    pub videos: u64,
    pub cover: Ref,
}

impl Group {
    pub fn key(&self) -> (i32, u32) {
        (self.year, self.month)
    }
}

/// Months (or years), oldest first, from a fully loaded listing.
pub fn groups(data: &AlbumData, by_year: bool) -> Vec<Group> {
    let total = data.total.unwrap_or(0);
    let mut out = Vec::new();
    let mut cur: Option<(Group, Vec<Ref>, Vec<Ref>)> = None;
    let close = |c: (Group, Vec<Ref>, Vec<Ref>), out: &mut Vec<Group>| {
        let (mut g, favs, refs) = c;
        // a favourite stands for the group when there is one, like the phone's key photo
        if let Some(r) = favs.get(favs.len() / 2).or_else(|| refs.get(refs.len() / 2)) {
            g.cover = r.clone();
        }
        out.push(g);
    };
    for li in (0..total).rev() {
        let Some(it) = data.item(li) else { continue };
        let (year, month) = match it.created {
            Some(ms) => {
                let d = Date::from_ms(ms);
                (d.year, if by_year { 0 } else { d.month })
            }
            None => (0, 0),
        };
        if cur.as_ref().is_none_or(|(g, _, _)| g.year != year || g.month != month) {
            if let Some(c) = cur.take() {
                close(c, &mut out);
            }
            cur = Some((Group { year, month, first: li, photos: 0, videos: 0, cover: it.as_ref() }, Vec::new(), Vec::new()));
        }
        if let Some((g, favs, refs)) = cur.as_mut() {
            if it.kind == Kind::Video {
                g.videos += 1;
            } else {
                g.photos += 1;
            }
            // a sample is enough to pick from
            if refs.len() < 64 {
                refs.push(it.as_ref());
            }
            if it.fav && favs.len() < 16 {
                favs.push(it.as_ref());
            }
        }
    }
    if let Some(c) = cur.take() {
        close(c, &mut out);
    }
    out
}

pub enum GroupsEvent {
    Pick(Group),
    Range(Option<i64>, Option<i64>),
}

impl EventEmitter<GroupsEvent> for Groups {}

pub struct Groups {
    data: Entity<AlbumData>,
    thumbs: Entity<Thumbs>,
    by_year: bool,
    focus: Option<(i32, u32)>,
    list: Vec<Group>,
    list_version: Option<u64>,
    err: SharedString,
    scroll: ScrollHandle,
    placed: bool,
    /// a whole-listing load is being waited on
    waiting: bool,
    _subs: Vec<Subscription>,
}

impl Groups {
    pub fn new(data: Entity<AlbumData>, thumbs: Entity<Thumbs>, by_year: bool, focus: Option<(i32, u32)>, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&data, |this: &mut Self, _, cx| {
                this.refresh(cx);
                cx.notify();
            }),
            cx.observe(&thumbs, |_, _, cx| cx.notify()),
        ];
        let mut g = Groups {
            data,
            thumbs,
            by_year,
            focus,
            list: Vec::new(),
            list_version: None,
            err: SharedString::default(),
            scroll: ScrollHandle::new(),
            placed: false,
            waiting: false,
            _subs: subs,
        };
        g.refresh(cx);
        g
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let (complete, version) = {
            let d = self.data.read(cx);
            (d.complete(), d.version)
        };
        if !complete {
            if self.waiting {
                return;
            }
            self.waiting = true;
            let task = self.data.update(cx, |d, cx| d.load_all(cx));
            cx.spawn(async move |this, cx| {
                let r = task.await;
                let _ = this.update(cx, |g, cx| {
                    g.waiting = false;
                    g.err = r.err().map(SharedString::from).unwrap_or_default();
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        if self.list_version == Some(version) {
            return;
        }
        self.list_version = Some(version);
        self.list = groups(self.data.read(cx), self.by_year);
        let px = thumb_px(if self.by_year { 700. } else { 420. }, 1.0);
        let covers: Vec<Ref> = self.list.iter().map(|g| g.cover.clone()).collect();
        self.thumbs.update(cx, |t, _| {
            let e = t.next_epoch();
            t.request(&covers, px, e);
        });
        let range = match (self.list.first(), self.list.last()) {
            (Some(a), Some(b)) => (Some(month_ms(a)), Some(month_ms(b))),
            _ => (None, None),
        };
        // after the update: a refresh from `new` runs before the parent subscribes
        widgets::later(cx, move |_, cx| cx.emit(GroupsEvent::Range(range.0, range.1)));
        self.placed = false;
    }
}

fn month_ms(g: &Group) -> i64 {
    // the first of the month, local midnight near enough for a range label
    Date::ymd(g.year.max(1970), g.month, 15).days * 86_400_000
}

impl Render for Groups {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::theme(cx).photos.clone();
        let d = self.data.read(cx);
        if !d.complete() {
            let (n, total) = (d.loaded(), d.total);
            let msg = if !self.err.is_empty() {
                self.err.clone()
            } else if let Some(total) = total.filter(|t| *t > 0) {
                tf("photos.loadingCount", &[("n", &num(n as u64)), ("total", &num(total as u64))])
            } else {
                t("photos.loading")
            };
            return div()
                .id("ph-groups-loading")
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .px(px(40.))
                .py(px(120.))
                .text_size(px(15.))
                .line_height(px(20.))
                .text_color(p.label2)
                .when(self.err.is_empty(), |d| d.child(widgets::spinner("ph-groups-spin", 22., p.label2)))
                .child(msg)
                .into_any_element();
        }

        let vp = window.viewport_size();
        let min = if self.by_year { 440. } else { 300. };
        let gap = 16.;
        let by_year = self.by_year;
        let n = self.list.len();
        let fit = |w: f32| {
            let cols = (((w + gap) / (min + gap)).floor() as usize).max(1);
            let card_w = (w - gap * (cols as f32 - 1.)) / cols as f32;
            let card_h = if by_year { card_w * 10. / 16. } else { card_w * 3. / 4. };
            (cols, card_w, card_h)
        };
        // the thin scrollbar's gutter once the cards overflow
        let (c0, _, h0) = fit(f32::from(vp.width) - 40.);
        let gutter = 108. + n.div_ceil(c0) as f32 * (h0 + gap) - gap + 104. > f32::from(vp.height);
        let (cols, card_w, card_h) = fit(f32::from(vp.width) - 40. - if gutter { widgets::THIN } else { 0. });
        let this_year = Date::now().year;

        // first showing: the newest at the bottom, or the picked year's month
        if !self.placed && !self.list.is_empty() {
            self.placed = true;
            let rows = self.list.len().div_ceil(cols);
            let content = 108. + rows as f32 * (card_h + gap) - gap + 104.;
            let target = self.focus.and_then(|k| self.list.iter().position(|g| g.key() == k));
            let y = match target {
                Some(i) => 108. + (i / cols) as f32 * (card_h + gap) - HEAD,
                None => content - f32::from(vp.height),
            };
            self.scroll.set_offset(point(px(0.), px(-y.max(0.))));
        }

        let white = theme::hex(0xffffff);
        let (now, motion) = (std::time::Instant::now(), theme::motion(cx));
        let thumbs = self.thumbs.read(cx);
        if self.list.iter().any(|g| thumbs.peek(&g.cover.key()).is_some_and(|e| e.fade(now, motion).1)) {
            window.request_animation_frame();
        }
        let cards = self.list.iter().enumerate().map(|(i, g)| {
            let th = thumbs.peek(&g.cover.key()).map(|e| (e.img.clone(), e.fade(now, motion).0));
            let date = Date::ymd(g.year.max(1601), g.month, 1);
            let title: SharedString = if by_year {
                if g.year != 0 { g.year.to_string().into() } else { t("photos.undated") }
            } else if g.year != 0 {
                date.month_name().into()
            } else {
                t("photos.undated")
            };
            let g2 = g.clone();
            div()
                .id(("ph-card", i))
                .relative()
                .w(px(card_w))
                .h(px(card_h))
                .overflow_hidden()
                .rounded(px(if by_year { 26. } else { 22. }))
                .bg(p.cell)
                .when_some(th, |d, (img_, fade)| d.child(img(ImageSource::Render(img_)).absolute().inset_0().size_full().object_fit(ObjectFit::Cover).opacity(fade)))
                // the scrim: dark at the top for the text, a little at the bottom
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(relative(0.42))
                        .bg(linear_gradient(180., linear_color_stop(theme::hexa(0, 0.42), 0.), linear_color_stop(theme::hexa(0, 0.), 1.))),
                )
                .child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .h(relative(0.30))
                        .bg(linear_gradient(180., linear_color_stop(theme::hexa(0, 0.), 0.), linear_color_stop(theme::hexa(0, 0.28), 1.))),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(16.))
                        .right(px(16.))
                        .top(px(14.))
                        .flex()
                        .flex_col()
                        .text_color(white)
                        .child(if by_year { text::line(34., 41., FontWeight::BOLD, 0.1, title) } else { text::line(28., 34., FontWeight::BOLD, 0.1, title) }.display())
                        .when(!by_year && g.year != 0 && g.year != this_year, |d| {
                            d.child(
                                div().opacity(0.9).child(text::line(17., 22., FontWeight::SEMIBOLD, -0.2, g.year.to_string())),
                            )
                        })
                        .child(
                            div().mt(px(2.)).opacity(0.9).child(text::line(13., 18., FontWeight::MEDIUM, 0., count_kinds(g.photos, g.videos))),
                        ),
                )
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(GroupsEvent::Pick(g2.clone()))))
        });

        let sb = self.scroll.clone();
        let list = div()
            .id("ph-groups")
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right(px(if gutter { widgets::THIN } else { 0. }))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .line_height(px(widgets::WHEEL_LINE))
            .bg(p.bg)
            .pt(px(108.))
            .px(px(20.))
            .pb(px(104.))
            .child(div().flex().flex_wrap().gap(px(gap)).children(cards));
        div().absolute().inset_0().bg(p.bg).child(list).when(gutter, |d| d.child(widgets::thin_scrollbar(&sb))).into_any_element()
    }
}
