//! The photo grid: square cells with 1 px gutters, the column count from the
//! window width and the zoom level, oldest at the top like the phone, opening at the newest. Rows
//! are a `uniform_list`, so only what is on screen is laid out; the rows on screen drive the
//! listing, the thumbnail asks (at most one per 50 ms, under a page epoch) and the date range in
//! the header. Drag across cells to select, shift for a range, Ctrl and the wheel to zoom.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::data::{AlbumData, Item, Kind, Ref, dur, thumb_px};
use super::text;
use super::thumbs::Thumbs;
use super::widgets;
use crate::theme;
use crate::ui::Icon;

/// Target cell sizes, smallest first; the column count follows the window width.
pub const LEVELS: [f32; 5] = [52., 84., 124., 190., 300.];
pub const DEFAULT_LEVEL: usize = 3;
const GAP: f32 = 1.;
/// room for the large title above the first row and the floating bar below the last
pub const HEAD: f32 = 104.;
const FOOT: f32 = 96.;
const OVERSCAN: usize = 4;
/// the shortest time between two thumbnail asks while the grid scrolls
const ASK_MS: u64 = 50;
/// how long after the last scrolled frame the grid counts as still
const STILL_MS: u64 = 150;
/// the thumbnail fade-in
const FADE_MS: f32 = 150.;

pub fn columns(width: f32, level: usize) -> usize {
    (((width + GAP) / (LEVELS[level] + GAP)).round() as usize).max(1)
}

/// What is selected, shared by the window and the grid.
#[derive(Default)]
pub struct Selection {
    pub on: bool,
    pub ids: HashSet<Arc<str>>,
}

pub enum GridEvent {
    Open(usize),
    Level(usize),
    /// the dates the visible rows span
    Range(Option<i64>, Option<i64>),
}

impl EventEmitter<GridEvent> for Grid {}

struct Drag {
    from: usize,
    base: HashSet<Arc<str>>,
    add: bool,
}

pub struct Grid {
    data: Entity<AlbumData>,
    thumbs: Entity<Thumbs>,
    sel: Entity<Selection>,
    pub level: usize,
    pub aspect: bool,
    scroll: UniformListScrollHandle,
    /// geometry of the last render
    cols: usize,
    row_h: f32,
    /// the exact row pitch (cell + 1, fractional); rows paint at it, the list steps by `row_h`
    row_exact: f32,
    rows: usize,
    view_h: f32,
    /// visible rows, as the list last reported them
    r0: usize,
    r1: usize,
    placed: bool,
    at_bottom: bool,
    pending_jump: Option<usize>,
    pending_follow: Option<usize>,
    epoch: u64,
    epoch_span: (usize, usize),
    asked: Instant,
    ask_task: Option<Task<()>>,
    dir: i32,
    last_top: f32,
    scrolled_at: Instant,
    still_task: Option<Task<()>>,
    pinch: f32,
    drag: Option<Drag>,
    anchor_sel: Option<usize>,
    last_range: (Option<i64>, Option<i64>),
    retry_gen: u64,
    /// the thumbnail size asked for at this zoom
    px: u32,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl Grid {
    pub fn new(data: Entity<AlbumData>, thumbs: Entity<Thumbs>, sel: Entity<Selection>, level: usize, aspect: bool, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&data, |this: &mut Self, _, cx| {
                this.after_data(cx);
                cx.notify();
            }),
            cx.observe(&thumbs, |this: &mut Self, t, cx| {
                // a reconnect asks again under the same epoch
                let g = t.read(cx).retry_gen;
                if g != this.retry_gen {
                    this.retry_gen = g;
                    this.ask(cx);
                }
                cx.notify();
            }),
            cx.observe(&sel, |_, _, cx| cx.notify()),
        ];
        let retry_gen = thumbs.read(cx).retry_gen;
        Grid {
            data,
            thumbs,
            sel,
            level,
            aspect,
            scroll: UniformListScrollHandle::new(),
            cols: 1,
            row_h: LEVELS[level] + GAP,
            row_exact: LEVELS[level] + GAP,
            rows: 0,
            view_h: 0.,
            r0: 0,
            r1: 0,
            placed: false,
            at_bottom: true,
            pending_jump: None,
            pending_follow: None,
            epoch: 0,
            epoch_span: (0, 0),
            asked: Instant::now() - Duration::from_secs(1),
            ask_task: None,
            dir: 1,
            last_top: 0.,
            scrolled_at: Instant::now() - Duration::from_secs(1),
            still_task: None,
            pinch: 0.,
            drag: None,
            anchor_sel: None,
            last_range: (None, None),
            retry_gen,
            px: 256,
            focus: cx.focus_handle(),
            _subs: subs,
        }
    }

    pub fn set_level(&mut self, level: usize, cx: &mut Context<Self>) {
        if self.level != level {
            self.level = level;
            cx.notify();
        }
    }

    pub fn set_aspect(&mut self, aspect: bool, cx: &mut Context<Self>) {
        if self.aspect != aspect {
            self.aspect = aspect;
            cx.notify();
        }
    }

    /// Scroll so this list index is in view (Years and Months picks).
    pub fn jump(&mut self, index: usize, cx: &mut Context<Self>) {
        self.pending_jump = Some(index);
        cx.notify();
    }

    /// The item the viewer showed last: kept in view when the viewer closes.
    pub fn follow(&mut self, index: usize, cx: &mut Context<Self>) {
        self.pending_follow = Some(index);
        cx.notify();
    }

    fn total(&self, cx: &App) -> usize {
        self.data.read(cx).total.unwrap_or(0)
    }

    fn top(&self) -> f32 {
        -f32::from(self.scroll.0.borrow().base_handle.offset().y)
    }

    fn set_top(&mut self, y: f32) {
        let content = HEAD + self.rows as f32 * self.row_h + FOOT;
        let y = y.clamp(0., (content - self.view_h).max(0.));
        self.scroll.0.borrow().base_handle.set_offset(point(px(0.), px(-y)));
        self.last_top = y;
    }

    fn after_data(&mut self, cx: &mut Context<Self>) {
        // the listing around what shows, and the range text as items arrive
        self.ensure(cx);
        self.emit_range(cx);
    }

    fn ensure(&mut self, cx: &mut Context<Self>) {
        let total = self.total(cx) as isize;
        let cols = self.cols as isize;
        let lo = (total - (total.min((self.r1 as isize + (OVERSCAN * 3) as isize) * cols))).max(0);
        let hi = total - ((self.r0 as isize - (OVERSCAN * 3) as isize).max(0) * cols);
        self.data.update(cx, |d, cx| d.ensure(lo, hi, cx));
    }

    fn display_range(&self, total: usize) -> (usize, usize) {
        let d0 = self.r0 * self.cols;
        let d1 = (self.r1 * self.cols).min(total);
        (d0.min(total), d1)
    }

    fn emit_range(&mut self, cx: &mut Context<Self>) {
        let total = self.total(cx);
        if total == 0 {
            return;
        }
        let (d0, d1) = self.display_range(total);
        let data = self.data.read(cx);
        let first = data.item(total - 1 - d0.min(total - 1)).and_then(|i| i.created);
        let last = data.item(total - 1 - d0.max(d1.saturating_sub(1)).min(total - 1)).and_then(|i| i.created);
        if (first, last) != self.last_range {
            self.last_range = (first, last);
            cx.emit(GridEvent::Range(first, last));
        }
    }

    /// From the list's item builder: the rows on screen. Work starts after this frame.
    fn on_rows(&mut self, r: Range<usize>, cx: &mut Context<Self>) {
        let top = self.top();
        if (top - self.last_top).abs() > 0.5 {
            self.dir = if top >= self.last_top { 1 } else { -1 };
            self.last_top = top;
            self.mark_scrolling(cx);
        }
        let content = HEAD + self.rows as f32 * self.row_h + FOOT;
        self.at_bottom = top + self.view_h >= content - 4.;
        // the list's range counts the padding rows away; ours is the rows that show
        let r0 = (((top - HEAD) / self.row_h).floor().max(0.)) as usize;
        let r1 = (((top + self.view_h - HEAD) / self.row_h).ceil().max(0.) as usize).min(self.rows);
        let _ = r;
        if (r0, r1) == (self.r0, self.r1) {
            return;
        }
        self.r0 = r0;
        self.r1 = r1;
        widgets::later(cx, |this, cx| {
            this.ensure(cx);
            this.emit_range(cx);
            this.schedule_ask(cx);
        });
    }

    fn mark_scrolling(&mut self, cx: &mut Context<Self>) {
        self.scrolled_at = Instant::now();
        if self.still_task.is_none() {
            self.thumbs.update(cx, |t, _| t.scrolling = true);
            self.still_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(STILL_MS)).await;
                    let done = this
                        .update(cx, |g, cx| {
                            if g.scrolled_at.elapsed() >= Duration::from_millis(STILL_MS) {
                                g.still_task = None;
                                g.thumbs.update(cx, |t, _| t.scrolling = false);
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(true);
                    if done {
                        break;
                    }
                }
            }));
        }
    }

    /// At most one ask per ASK_MS, for the latest range. Not a debounce: a reset on every row
    /// change would ask nothing until the scroll stops.
    fn schedule_ask(&mut self, cx: &mut Context<Self>) {
        if self.ask_task.is_some() {
            return;
        }
        let wait = Duration::from_millis(ASK_MS).saturating_sub(self.asked.elapsed());
        self.ask_task = Some(cx.spawn(async move |this, cx| {
            if !wait.is_zero() {
                cx.background_executor().timer(wait).await;
            }
            let _ = this.update(cx, |g, cx| {
                g.ask_task = None;
                g.ask(cx);
            });
        }));
    }

    fn refs(&self, total: usize, d0: usize, d1: usize, cx: &App) -> Vec<Ref> {
        let data = self.data.read(cx);
        (d0..d1.min(total)).filter_map(|d| data.item(total - 1 - d).map(|i| i.as_ref())).collect()
    }

    fn ask(&mut self, cx: &mut Context<Self>) {
        self.asked = Instant::now();
        let total = self.total(cx);
        if total == 0 {
            return;
        }
        let (d0, d1) = self.display_range(total);
        let cols = self.cols;
        let from = d0.saturating_sub(cols);
        let to = (d1 + cols).min(total);
        let (sf, st) = self.epoch_span;
        // a long steady scroll overlaps every ask: past three screens, what scrolled away is
        // cancelled too, so the visible cells never wait behind it
        let wide = st.max(to).saturating_sub(sf.min(from)) > 3 * to.saturating_sub(from).max(1);
        if self.epoch == 0 || to < sf || from > st || wide {
            self.epoch = self.thumbs.update(cx, |t, _| t.next_epoch());
            self.epoch_span = (from, to);
        } else {
            self.epoch_span = (sf.min(from), st.max(to));
        }
        let px = self.px;
        let vis = self.refs(total, from, to, cx);
        let screen = d1 - d0;
        let ahead = if self.dir > 0 {
            self.refs(total, d1 + cols, d1 + cols + screen * 2, cx)
        } else {
            self.refs(total, d0.saturating_sub(cols + screen * 2), d0.saturating_sub(cols), cx)
        };
        let epoch = self.epoch;
        self.thumbs.update(cx, |t, _| {
            t.request(&vis, px, epoch);
            t.prefetch(&ahead, px, epoch);
        });
    }

    fn range_ids(&self, a: usize, b: usize, cx: &App) -> Vec<Arc<str>> {
        let total = self.total(cx);
        let data = self.data.read(cx);
        (a.min(b)..=a.max(b)).filter(|d| *d < total).filter_map(|d| data.item(total - 1 - d).map(|i| i.id.clone())).collect()
    }

    fn down(&mut self, d: usize, id: Arc<str>, shift: bool, cx: &mut Context<Self>) {
        if !self.sel.read(cx).on {
            return;
        }
        if shift && let Some(a) = self.anchor_sel {
            let ids = self.range_ids(a, d, cx);
            self.sel.update(cx, |s, cx| {
                s.ids.extend(ids);
                cx.notify();
            });
            return;
        }
        let add = !self.sel.read(cx).ids.contains(&id);
        self.drag = Some(Drag { from: d, base: self.sel.read(cx).ids.clone(), add });
        self.anchor_sel = Some(d);
        self.sel.update(cx, |s, cx| {
            if add {
                s.ids.insert(id);
            } else {
                s.ids.remove(&id);
            }
            cx.notify();
        });
    }

    fn enter(&mut self, d: usize, cx: &mut Context<Self>) {
        let Some(g) = &self.drag else { return };
        if d == g.from {
            return;
        }
        let mut n = g.base.clone();
        let add = g.add;
        for id in self.range_ids(g.from, d, cx) {
            if add {
                n.insert(id);
            } else {
                n.remove(&id);
            }
        }
        self.sel.update(cx, |s, cx| {
            if s.ids != n {
                s.ids = n;
                cx.notify();
            }
        });
    }

    fn toggle(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        self.sel.update(cx, |s, cx| {
            if !s.ids.remove(&id) {
                s.ids.insert(id);
            }
            cx.notify();
        });
    }

    fn wheel(&mut self, e: &ScrollEvent, window: &Window, cx: &mut Context<Self>) {
        let dy = f32::from(e.delta.pixel_delta(window.line_height()).y);
        // wheel up zooms in, as the browser's ctrl+wheel deltaY < 0
        self.pinch -= dy;
        if self.pinch.abs() < 40. {
            return;
        }
        let step: isize = if self.pinch > 0. { 1 } else { -1 };
        self.pinch = 0.;
        let next = (self.level as isize + step).clamp(0, LEVELS.len() as isize - 1) as usize;
        if next != self.level {
            cx.emit(GridEvent::Level(next));
        }
    }

    fn cell(&self, d: usize, it: &Item, x: f32, cell: f32, cell_h: f32, sel: &Selection, p: &theme::PhotosColors, now: Instant, cx: &mut Context<Self>) -> AnyElement {
        let total = self.total(cx);
        let li = total - 1 - d;
        let motion = theme::motion(cx);
        let thumbs = self.thumbs.read(cx);
        let entry = thumbs.peek(&it.key());
        let on = sel.ids.contains(&it.id);
        let selecting = sel.on;
        let white = theme::hex(0xffffff);
        let id = it.id.clone();
        let id2 = it.id.clone();
        let blue = p.blue;
        let mut el = div()
            .id(ElementId::Name(format!("c{}", it.id).into()))
            .absolute()
            .left(px(x))
            .top(px(0.))
            .w(px(cell))
            .h(px(cell_h))
            .overflow_hidden()
            .bg(p.cell)
            .group("ph-cell")
            .tab_index(0)
            .focus_visible(move |s| s.border(px(3.)).border_color(blue))
            .when(selecting, |d| d.cursor_pointer());
        if let Some(e) = entry {
            // a thumbnail fades in only when it lands with the grid still; one already there
            // shows at once
            let age = now.saturating_duration_since(e.at).as_secs_f32() * 1000.;
            let fade = if motion && e.still && age < FADE_MS { crate::ui::motion::ease::enter(age / FADE_MS) } else { 1.0 };
            el = el.child(
                img(ImageSource::Render(e.img.clone()))
                    .absolute()
                    .inset_0()
                    .size_full()
                    .object_fit(if self.aspect { ObjectFit::Contain } else { ObjectFit::Cover })
                    .opacity(fade * if on { 0.78 } else { 1.0 }),
            );
        }
        // hover lightens a little
        el = el.child(div().absolute().inset_0().group_hover("ph-cell", |s| s.bg(theme::hexa(0xffffff, 0.08))));
        let big = cell > 60.;
        let badge_video = it.kind == Kind::Video && big;
        let badge_fav = it.fav && big;
        if badge_video {
            // text-shadow 0 0 6px: a soft dark box under the figures' ink
            el = el.child(
                div()
                    .absolute()
                    .right(px(6.))
                    .bottom(px(4.))
                    .text_color(white)
                    .child(div().absolute().left_0().right_0().top(px(4.)).bottom(px(4.)).shadow(vec![theme::shadow(0., 0., 6., 0., theme::hexa(0, 0.3))]))
                    .child(text::line(12., 16., FontWeight::SEMIBOLD, 0., dur(it.dur.unwrap_or(0.0))).tnum()),
            );
        }
        if badge_fav {
            // drop-shadow 0 0 3px under the heart
            el = el.child(
                div()
                    .absolute()
                    .left(px(5.))
                    .bottom(px(4.))
                    .size(px(12.))
                    .child(div().absolute().inset(px(2.)).shadow(vec![theme::shadow(0., 0., 3., 0., theme::hexa(0, 0.35))]))
                    .child(Icon::F7("heart_fill").el(px(12.), white)),
            );
        }
        if selecting {
            el = el.child(
                div()
                    .absolute()
                    .right(px(5.))
                    .bottom(px(5.))
                    .size(px(23.))
                    .rounded_full()
                    .border(px(1.5))
                    .border_color(white)
                    // chromium's box-shadow stays outside the ring; gpui's would fill it, so a faint outer ring stands in
                    .child(div().absolute().inset(px(-2.5)).rounded_full().border(px(1.)).border_color(theme::hexa(0, 0.12)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(on, |d| d.bg(p.blue).child(Icon::Checkmark.el(px(14.), white))),
            );
        }
        el.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |g, e: &MouseDownEvent, _, cx| g.down(d, id.clone(), e.modifiers.shift, cx)),
        )
        .on_mouse_move(cx.listener(move |g, e: &MouseMoveEvent, _, cx| {
            if e.pressed_button == Some(MouseButton::Left) {
                g.enter(d, cx);
            } else if g.drag.is_some() {
                g.drag = None;
            }
        }))
        .on_click(cx.listener(move |g, e: &ClickEvent, _, cx| {
            if g.sel.read(cx).on {
                // Enter and Space tick the cell in Select mode; a mouse press already did
                if e.is_keyboard() {
                    g.toggle(id2.clone(), cx);
                }
                return;
            }
            cx.emit(GridEvent::Open(li));
        }))
        .into_any_element()
    }
}

impl Render for Grid {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::theme(cx).photos.clone();
        let vp = window.viewport_size();
        let (vw, h) = (f32::from(vp.width), f32::from(vp.height));
        let total = self.total(cx);
        // the thin scrollbar's gutter once the rows overflow (at the width without it)
        let gutter = {
            let c = columns(vw, self.level);
            let cell = (vw - GAP * (c as f32 - 1.)) / c as f32;
            HEAD + total.div_ceil(c) as f32 * (cell + GAP) + FOOT > h
        };
        let w = if gutter { vw - widgets::THIN } else { vw };
        let cols = columns(w, self.level);
        let cell = (w - GAP * (cols as f32 - 1.)) / cols as f32;
        // whole device pixels: layout rounds each row, and a fraction lost per row drifts the
        // scroll geometry by tens of pixels over a long library
        let scale = window.scale_factor();
        let row_h = ((cell + GAP) * scale).round() / scale;
        let rows = total.div_ceil(cols);
        let old = (self.cols, self.row_h, self.rows);
        self.view_h = h;
        self.px = thumb_px(cell * if self.aspect { 1.0 } else { 1.35 }, window.scale_factor());

        // zoom keeps the row in the middle of the window where it was
        if old.0 != cols && self.placed {
            // in the exact geometry (fractional rows), then back to the whole-pixel list
            let (old_ex, new_ex) = (self.row_exact, cell + GAP);
            let top = self.top() * old_ex / old.1;
            let mid = top + h / 2.;
            let d = ((((mid - HEAD) / old_ex).floor().max(0.)) as usize * old.0).min(total.saturating_sub(1));
            self.cols = cols;
            self.row_h = row_h;
            self.rows = rows;
            if self.at_bottom {
                self.set_top(f32::MAX);
            } else {
                self.set_top((HEAD + (d / cols) as f32 * new_ex - h * 0.5) * row_h / new_ex);
            }
        }
        self.cols = cols;
        self.row_h = row_h;
        self.row_exact = cell + GAP;
        self.rows = rows;

        // first listing: start at the newest, at the bottom; keep the bottom while there
        if total > 0 && (!self.placed || (self.at_bottom && old.2 != rows)) {
            self.placed = true;
            self.set_top(f32::MAX);
        }
        if let Some(i) = self.pending_jump.take().filter(|i| *i < total) {
            let d = total - 1 - i;
            self.set_top((HEAD + (d / cols) as f32 * row_h - 12.).max(0.));
        }
        if let Some(i) = self.pending_follow.take().filter(|i| *i < total) {
            let d = total - 1 - i;
            let y = HEAD + (d / cols) as f32 * row_h;
            let top = self.top();
            if y < top + HEAD || y + row_h > top + h - FOOT {
                self.set_top(y - h / 2. + row_h / 2.);
            }
        }

        let sel_on = self.sel.read(cx).on;
        let grid = cx.entity().downgrade();
        let list = uniform_list(
            "ph-grid",
            rows,
            cx.processor(move |g: &mut Grid, range: Range<usize>, _window, cx| {
                // the list stops at its bottom padding; the rows should run on under the
                // bottom bar, so the last row also carries the ones that fill the footer
                let extra = ((FOOT / g.row_h).ceil() as usize + 1).min(g.rows.saturating_sub(range.end));
                let last = range.end.saturating_sub(1);
                // whole-pixel rows drift from the exact ones by (exact - row_h) a row; paint each row
                // where the exact layout puts it: its own share of the drift less the share the scroll
                // offset has taken, matched at both ends (chromium rounds its scroll offset)
                let frac = g.row_exact - g.row_h;
                let content_int = HEAD + g.rows as f32 * g.row_h + FOOT;
                let max_int = (content_int - g.view_h).max(0.);
                let max_ex = (HEAD + g.rows as f32 * g.row_exact + FOOT - g.view_h).max(0.).round();
                let top = g.top().clamp(0., max_int);
                let drift = if max_int > 0. { top / max_int * (max_ex - max_int) } else { 0. };
                g.on_rows(range.start..range.end + extra, cx);
                let total = g.total(cx);
                let now = Instant::now();
                let sel = g.sel.clone();
                let p = theme::theme(cx).photos.clone();
                let mut fading = false;
                // one copy of the selection per frame, not per cell
                let snap = {
                    let s = sel.read(cx);
                    Selection { on: s.on, ids: if s.on { s.ids.clone() } else { HashSet::new() } }
                };
                let mut build = |r: usize, g: &mut Grid, cx: &mut Context<Grid>| -> Div {
                        let row_box = div().w_full().h(px(g.row_h)).relative();
                        let mut row = div().absolute().left_0().right_0().top(px(r as f32 * frac - drift)).h(px(g.row_exact));
                        let cell_h = cell;
                        for c in 0..g.cols {
                            let d = r * g.cols + c;
                            if d >= total {
                                break;
                            }
                            let x = c as f32 * (cell + GAP);
                            let it = g.data.read(cx).item(total - 1 - d).cloned();
                            row = match it {
                                Some(it) => {
                                    if let Some(e) = g.thumbs.read(cx).peek(&it.key())
                                        && e.still
                                        && now.saturating_duration_since(e.at).as_secs_f32() * 1000. < FADE_MS
                                    {
                                        fading = true;
                                    }
                                    row.child(g.cell(d, &it, x, cell, cell_h, &snap, &p, now, cx))
                                }
                                None => row.child(div().absolute().left(px(x)).top_0().w(px(cell)).h(px(cell_h)).bg(p.cell)),
                            };
                        }
                        row_box.child(row)
                };
                let mut rows: Vec<AnyElement> = Vec::new();
                for r in range {
                    let mut row = build(r, g, cx);
                    if r == last {
                        for j in 1..=extra {
                            let below = build(r + j, g, cx);
                            row = row.child(div().absolute().left_0().right_0().top(px(g.row_h * j as f32)).child(below));
                        }
                    }
                    rows.push(row.into_any_element());
                }
                if fading {
                    _window.request_animation_frame();
                }
                rows
            }),
        )
        .track_scroll(&self.scroll)
        .size_full()
        .line_height(px(widgets::WHEEL_LINE))
        .pt(px(HEAD))
        .pb(px(FOOT));
        let base = self.scroll.0.borrow().base_handle.clone();

        let _ = sel_on;
        div()
            .id("ph-grid-wrap")
            .track_focus(&self.focus)
            .absolute()
            .inset_0()
            .bg(p.bg)
            .child(div().absolute().top_0().bottom_0().left_0().right(px(if gutter { widgets::THIN } else { 0. })).child(list))
            .when(gutter, |d| d.child(widgets::thin_scrollbar(&base)))
            // ctrl and the wheel step the zoom; caught before the list scrolls
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let grid = grid.clone();
                        window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture && e.modifiers.control && bounds.contains(&e.position) {
                                let _ = grid.update(cx, |g, cx| g.wheel(e, window, cx));
                                cx.stop_propagation();
                            } else if phase == DispatchPhase::Capture && bounds.contains(&e.position)
                                && let ScrollDelta::Lines(d) = e.delta
                            {
                                // a notch is three lines and chromium's 100 px; gpui would round the line
                                let _ = grid.update(cx, |g, cx| {
                                    let top = g.top();
                                    g.set_top(top - d.y * widgets::WHEEL_LINE);
                                    cx.notify();
                                });
                                cx.stop_propagation();
                            }
                        });
                    },
                )
                .absolute()
                .inset_0(),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(|g, _, _, _| g.drag = None))
    }
}
