//! The scrubber under the viewer's photo, as on the phone: narrow crops, the
//! current one at its own aspect with room on both sides, newest on the right. The current photo
//! stays centred (the first placement jumps, later ones glide); the wheel scrolls it sideways.

use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::data::{AlbumData, thumb_px};
use super::thumbs::Thumbs;
use crate::theme;
use crate::ui::motion::ease;

const H: f32 = 44.;
const W: f32 = 30.;
const GAP: f32 = 2.;
const SIDE: f32 = 8.;
const OVERSCAN: usize = 8;
const GLIDE: Duration = Duration::from_millis(300);

pub enum StripEvent {
    Pick(usize),
}

impl EventEmitter<StripEvent> for Strip {}

pub struct Strip {
    data: Entity<AlbumData>,
    thumbs: Entity<Thumbs>,
    index: usize,
    left: f32,
    glide: Option<(f32, f32, Instant)>,
    placed_for: Option<(usize, u32, u32)>,
    _subs: Vec<Subscription>,
}

impl Strip {
    pub fn new(data: Entity<AlbumData>, thumbs: Entity<Thumbs>, index: usize, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&data, |_, _, cx| cx.notify()), cx.observe(&thumbs, |_, _, cx| cx.notify())];
        Strip { data, thumbs, index, left: 0., glide: None, placed_for: None, _subs: subs }
    }

    pub fn set_index(&mut self, i: usize, cx: &mut Context<Self>) {
        if self.index != i {
            self.index = i;
            cx.notify();
        }
    }

    fn wheel(&mut self, e: &ScrollEvent, window: &Window, max: f32, cx: &mut Context<Self>) {
        let d = e.delta.pixel_delta(window.line_height());
        let (dx, dy) = (f32::from(d.x), f32::from(d.y));
        // a mouse wheel scrolls it sideways
        let step = if dy.abs() > dx.abs() { -dy } else { -dx };
        self.glide = None;
        self.left = (self.left + step).clamp(0., max.max(0.));
        cx.notify();
    }
}

impl Render for Strip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::theme(cx).photos.clone();
        let vw = f32::from(window.viewport_size().width);
        let data = self.data.read(cx);
        let total = data.total.unwrap_or(0);
        if total == 0 {
            return div().h(px(H)).into_any_element();
        }
        let index = self.index.min(total - 1);
        let dc = total - 1 - index;
        let cur_w = data
            .item(index)
            .filter(|c| c.w > 0 && c.h > 0)
            .map(|c| (H * c.w as f32 / c.h as f32).clamp(W, H * 1.8).round())
            .unwrap_or(W);
        let pad = vw / 2.;
        let pitch = W + GAP;
        let x = |d: usize| pad + d as f32 * pitch + if d > dc { cur_w - W + 2. * SIDE } else if d == dc { SIDE } else { 0. };
        let width = 2. * pad + total as f32 * pitch - GAP + cur_w - W + 2. * SIDE;
        let max = width - vw;

        // the current photo centred: jump the first time, glide after
        let target = (x(dc) + cur_w / 2. - vw / 2.).clamp(0., max.max(0.));
        let key = (index, total as u32, vw as u32);
        if self.placed_for != Some(key) {
            let first = self.placed_for.is_none() || !theme::motion(cx);
            self.placed_for = Some(key);
            if first {
                self.left = target;
                self.glide = None;
            } else {
                self.glide = Some((self.left, target, Instant::now()));
            }
        }
        if let Some((from, to, at)) = self.glide {
            let t = (at.elapsed().as_secs_f32() / GLIDE.as_secs_f32()).min(1.);
            self.left = from + (to - from) * ease::css(t);
            if t >= 1. {
                self.glide = None;
            } else {
                window.request_animation_frame();
            }
        }
        let left = self.left;

        let d0 = (((left - pad - cur_w - 2. * SIDE) / pitch).floor().max(0.) as usize).saturating_sub(OVERSCAN);
        let d1 = (((left + 4. * pitch + vw - pad) / pitch).ceil().max(0.) as usize + OVERSCAN).min(total);

        // listing and thumbnails for the slice on screen
        let lo = total as isize - d1 as isize;
        let hi = total as isize - d0 as isize;
        let px_ = thumb_px(H * 1.8, window.scale_factor());
        let mut want = Vec::new();
        let mut cells = Vec::new();
        let thumbs = self.thumbs.read(cx);
        let hover = p.cell;
        for d in d0..d1 {
            let li = total - 1 - d;
            let on = d == dc;
            let cw = if on { cur_w } else { W };
            let cell = div().absolute().top_0().left(px(x(d) - left)).w(px(cw)).h(px(H)).rounded(px(2.)).overflow_hidden().bg(hover);
            if let Some(it) = data.item(li) {
                let th = thumbs.peek(&it.key()).map(|e| e.img.clone());
                if th.is_none() {
                    want.push(it.as_ref());
                }
                let group: SharedString = "ph-strip-cell".into();
                let el = cell
                    .id(("ph-strip", d))
                    .group(group.clone())
                    .when_some(th, |c, i| {
                        c.child(
                            img(ImageSource::Render(i))
                                .size_full()
                                .object_fit(ObjectFit::Cover)
                                .when(!on, |im| im.group_hover(group.clone(), |s| s.opacity(0.8))),
                        )
                    })
                    .when(!on, |c| c.on_click(cx.listener(move |_, _, _, cx| cx.emit(StripEvent::Pick(li)))));
                cells.push(el.into_any_element());
            } else {
                cells.push(cell.into_any_element());
            }
        }
        let _ = thumbs;
        if d1 > d0 {
            let data_e = self.data.clone();
            let thumbs_e = self.thumbs.clone();
            cx.defer(move |cx| {
                data_e.update(cx, |d, cx| d.ensure(lo, hi, cx));
                thumbs_e.update(cx, |t, _| {
                    for r in &want {
                        t.one(r, px_, false);
                    }
                });
            });
        }

        let bg = p.bg;
        let this = cx.entity().downgrade();
        div()
            .id("ph-strip")
            .relative()
            .w_full()
            .h(px(H))
            .overflow_hidden()
            .children(cells)
            // the ends fade out (the CSS mask): the viewer's colour over them
            .child(div().absolute().left_0().top_0().bottom_0().w(px(64.)).bg(linear_gradient(90., linear_color_stop(bg, 0.), linear_color_stop(bg.opacity(0.), 1.))))
            .child(div().absolute().right_0().top_0().bottom_0().w(px(64.)).bg(linear_gradient(270., linear_color_stop(bg, 0.), linear_color_stop(bg.opacity(0.), 1.))))
            .on_scroll(move |e, window, cx| {
                let _ = this.update(cx, |s, cx| s.wheel(e, window, max, cx));
            })
            .into_any_element()
    }
}
