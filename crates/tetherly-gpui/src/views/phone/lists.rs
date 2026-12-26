//! Favorites, Recents and Contacts. Each page is its own entity with its own
//! scroller, so scrolling one re-renders only it and each keeps its place. Long lists draw only
//! the rows on screen plus some overscan, each placed at its own offset; the section heads stick
//! under the bar the way CSS sticky does, computed from the scroll offset.

use std::cmp::Ordering;
use std::rc::Rc;

use gpui_kit::base::input::{Input, InputEditorStyle, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::api::{CallKind, ContactRow, Favorite, Recent, format_number, label_or, now_local, when_text};
use super::avatar::{self, Avatars, avatar, photo_id};
use super::text::{T, text};
use super::widgets::{self, NAV_H, Nav, PAGE_BOTTOM, TITLE_H, edit_pill, empty, info_button, large_title, ph, phone_only_circle, scroll_top, segmented, viewport_h};
use crate::i18n::{t, tf};
use crate::theme;
use crate::ui::Icon;

const FAV_H: f32 = 76.;
const RECENT_H: f32 = 74.;
const CONTACT_H: f32 = 60.;
const HEAD_H: f32 = 36.;
/// `.ph-search` with its margins; its 6 px top margin collapses into the title's 2 (4 + 44 + 10).
const SEARCH_H: f32 = 58.;
/// `.ph-limit`: 4 + a 13 px line at 1.4 + 8.
const LIMIT_H: f32 = 30.2;
/// rows drawn past each edge of the screen
const OVER: f32 = 480.;
const INDEX: [char; 27] = [
    'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', '#',
];
const INDEX_ROW: f32 = 13.5;

/// What a contact card opens on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardTarget {
    pub contact_id: Option<String>,
    pub has_photo: bool,
    pub name: String,
    pub number: String,
    pub label: String,
    /// From Recents: the calls of the row.
    pub calls: Option<(CallKind, Vec<String>)>,
}

pub enum ListEvent {
    Call(String),
    /// the newest Recents row, an outgoing call: AT+BLDN
    Redial,
    Info(CardTarget),
    Open(ContactRow),
    Query(String),
}

/// The rows `[from, to)` of a uniform list starting `list_top` into the page.
fn visible(scroll_top: f32, view: f32, list_top: f32, row_h: f32, n: usize) -> (usize, usize) {
    let from = ((scroll_top - list_top - OVER) / row_h).floor().max(0.) as usize;
    let to = (((scroll_top + view - list_top + OVER) / row_h).ceil().max(0.) as usize).min(n);
    (from.min(to), to)
}

/// `.ph-row`: hover gray, press fill, a hairline from `inset` to 16 from the right.
fn row(id: impl Into<ElementId>, h: f32, inset: f32, last: bool, window: &Window, cx: &App) -> Stateful<Div> {
    let ph = ph(cx);
    let f = widgets::focus(window, cx);
    let line = widgets::hairline(window);
    div()
        .id(id)
        .relative()
        .h(px(h))
        .px(px(16.))
        .flex()
        .items_center()
        .gap(px(10.))
        .hover(move |s| s.bg(ph.hover))
        .active(move |s| s.bg(ph.fill))
        .tab_index(0)
        .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 2., f)]))
        .when(!last, |d| d.child(div().absolute().bottom_0().left(px(inset)).right(px(16.)).h(line).bg(ph.sep)))
}

fn page_scroller(id: &'static str, handle: &ScrollHandle, cx: &App) -> Stateful<Div> {
    div().id(id).absolute().inset_0().overflow_y_scroll().track_scroll(handle).bg(ph(cx).bg)
}

fn want_photos(avatars: &Entity<Avatars>, ids: Vec<SharedString>, cx: &mut App) {
    if !ids.is_empty() {
        avatars.update(cx, |a, cx| a.want(ids, cx));
    }
}

// ---- Favorites ----

pub struct FavoritesPage {
    items: Rc<Vec<Favorite>>,
    error: Option<SharedString>,
    scroll: ScrollHandle,
    avatars: Entity<Avatars>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ListEvent> for FavoritesPage {}

impl FavoritesPage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let avatars = avatar::get(cx);
        let subs = vec![cx.observe(&avatars, |_, _, cx| cx.notify())];
        FavoritesPage { items: Rc::new(Vec::new()), error: None, scroll: ScrollHandle::new(), avatars, _subs: subs }
    }

    pub fn set(&mut self, items: Vec<Favorite>, error: Option<String>, cx: &mut Context<Self>) {
        if *self.items != items || self.error.as_deref() != error.as_deref() {
            self.items = Rc::new(items);
            self.error = error.map(Into::into);
            cx.notify();
        }
    }
}

impl Render for FavoritesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ph = ph(cx);
        let top = scroll_top(&self.scroll);
        let items = self.items.clone();
        let mut wanted = Vec::new();
        let n = items.len();
        let mut list = div().flex().flex_col();
        for (i, f) in items.iter().enumerate() {
            let pid = photo_id(f.contact_id.as_deref(), f.has_photo);
            let photo = pid.as_ref().and_then(|p| self.avatars.read(cx).image(p));
            if photo.is_none() {
                wanted.extend(pid);
            }
            let number = f.number.clone();
            let target = CardTarget { contact_id: f.contact_id.clone(), has_photo: f.has_photo, name: f.name.clone(), number: f.number.clone(), label: f.label.clone(), calls: None };
            let me = cx.entity().downgrade();
            let me2 = me.clone();
            list = list.child(
                row(("fav", i), FAV_H, 71., i + 1 == n, window, cx)
                    .on_click(move |_, _, cx| {
                        let _ = me.update(cx, |_, cx| cx.emit(ListEvent::Call(number.clone())));
                    })
                    .child(avatar(&f.name, photo, 44., window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().flex().min_w_0().child(text(17., FontWeight::SEMIBOLD, f.name.clone()).lh(22.).ellipsis().el(window)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.))
                                    .text_color(ph.label2)
                                    .child(Icon::F7("phone_fill").el(px(13.), ph.label3))
                                    .child(text(15., FontWeight::NORMAL, label_or(&f.label, "phone.labels.phone")).lh(20.).ellipsis().el(window)),
                            ),
                    )
                    .child(info_button(("fav-info", i), false, window, cx, move |_, cx| {
                        let _ = me2.update(cx, |_, cx| cx.emit(ListEvent::Info(target.clone())));
                    })),
            );
        }
        want_photos(&self.avatars, wanted, cx);
        div()
            .relative()
            .size_full()
            .child(
                page_scroller("fav-scroll", &self.scroll, cx)
                    .child(div().h(px(NAV_H)))
                    .child(large_title(t("phone.favorites.title"), window))
                    .map(|d| {
                        if n == 0 {
                            d.child(empty(t("phone.favorites.empty"), self.error.clone(), window, cx))
                        } else {
                            d.child(list)
                        }
                    })
                    .child(div().h(px(PAGE_BOTTOM))),
            )
            .child(
                Nav::new("fav-nav", t("phone.favorites.title"))
                    .left(edit_pill("fav-edit", window, cx))
                    .right(phone_only_circle("fav-add", Icon::F7("plus"), window, cx))
                    .render(top, window, cx),
            )
    }
}

// ---- Recents ----

pub struct RecentsPage {
    items: Rc<Vec<Recent>>,
    /// indices into `items` the filter shows
    shown: Rc<Vec<usize>>,
    missed: bool,
    error: Option<SharedString>,
    scroll: ScrollHandle,
    avatars: Entity<Avatars>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ListEvent> for RecentsPage {}

impl RecentsPage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let avatars = avatar::get(cx);
        let subs = vec![cx.observe(&avatars, |_, _, cx| cx.notify())];
        RecentsPage { items: Rc::new(Vec::new()), shown: Rc::new(Vec::new()), missed: false, error: None, scroll: ScrollHandle::new(), avatars, _subs: subs }
    }

    pub fn set(&mut self, items: Vec<Recent>, error: Option<String>, cx: &mut Context<Self>) {
        if *self.items != items || self.error.as_deref() != error.as_deref() {
            self.items = Rc::new(items);
            self.error = error.map(Into::into);
            self.filter();
            cx.notify();
        }
    }

    fn filter(&mut self) {
        self.shown = Rc::new(self.items.iter().enumerate().filter(|(_, r)| !self.missed || r.kind == CallKind::Missed).map(|(i, _)| i).collect());
    }

    fn set_missed(&mut self, missed: bool, cx: &mut Context<Self>) {
        if self.missed != missed {
            self.missed = missed;
            self.filter();
            cx.notify();
        }
    }
}

impl Render for RecentsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ph = ph(cx);
        let top = scroll_top(&self.scroll);
        let view = viewport_h(&self.scroll, window);
        let list_top = NAV_H + TITLE_H;
        let (items, shown) = (self.items.clone(), self.shown.clone());
        let n = shown.len();
        let (from, to) = visible(top, view, list_top, RECENT_H, n);
        let now = now_local();
        let mut wanted = Vec::new();
        let mut list = div().relative().h(px(n as f32 * RECENT_H));
        for (i, &ix) in shown.iter().enumerate().take(to).skip(from) {
            let r = &items[ix];
            let pid = photo_id(r.contact_id.as_deref(), r.has_photo);
            let photo = pid.as_ref().and_then(|p| self.avatars.read(cx).image(p));
            if photo.is_none() {
                wanted.extend(pid);
            }
            let title: SharedString = if !r.name.is_empty() {
                r.name.clone().into()
            } else if !r.number.is_empty() {
                format_number(&r.number).into()
            } else {
                t("phone.unknown")
            };
            // the topmost entry, if it is the last outgoing call, is what AT+BLDN redials
            let redial = ix == 0 && r.kind == CallKind::Dialed;
            let number = r.number.clone();
            let target = CardTarget {
                contact_id: r.contact_id.clone(),
                has_photo: r.has_photo,
                name: r.name.clone(),
                number: r.number.clone(),
                label: r.label.clone(),
                calls: Some((r.kind, r.times.clone())),
            };
            let me = cx.entity().downgrade();
            let me2 = me.clone();
            let sub = if !r.label.is_empty() {
                label_or(&r.label, "phone.labels.phone")
            } else if !r.name.is_empty() {
                t("phone.labels.phone")
            } else {
                t("phone.labels.unknown")
            };
            list = list.child(
                row(("recent", ix), RECENT_H, 76., i + 1 == n, window, cx)
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(i as f32 * RECENT_H))
                    .on_click(move |_, _, cx| {
                        let _ = me.update(cx, |_, cx| {
                            if redial {
                                cx.emit(ListEvent::Redial)
                            } else if !number.is_empty() {
                                cx.emit(ListEvent::Call(number.clone()))
                            }
                        });
                    })
                    .child(avatar(&r.name, photo, 50., window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .when(r.kind == CallKind::Missed, |d| d.text_color(ph.red))
                                    .child(text(17., FontWeight::SEMIBOLD, title).then(FontWeight::SEMIBOLD, if r.count > 1 { format!(" ({})", r.count) } else { String::new() }).lh(22.).ellipsis().el(window)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.))
                                    .text_color(ph.label2)
                                    .child(Icon::F7(if r.kind == CallKind::Dialed { "arrow_up_right" } else { "arrow_down_left" }).el(px(14.), ph.label2))
                                    .child(div().min_w_0().flex().child(text(15., FontWeight::NORMAL, sub).lh(20.).ellipsis().el(window))),
                            ),
                    )
                    // centred, its 21 px line sits 26.5 down the 74 px row; chromium lands that half pixel below
                    .child(div().flex_shrink_0().self_start().mt(px(27.)).text_color(ph.label2).child(text(15., FontWeight::NORMAL, when_text(r.at.as_deref(), now)).tnum().el(window)))
                    .child(info_button(("recent-info", ix), true, window, cx, move |_, cx| {
                        let _ = me2.update(cx, |_, cx| cx.emit(ListEvent::Info(target.clone())));
                    })),
            );
        }
        want_photos(&self.avatars, wanted, cx);
        let missed = self.missed;
        let me = cx.entity().downgrade();
        let seg = segmented("recents-filter", &[t("phone.recents.all"), t("phone.recents.missed")], missed as usize, window, cx, move |i, _, cx| {
            let _ = me.update(cx, |p, cx| p.set_missed(i == 1, cx));
        })
        .on_key_down(cx.listener(|p, e: &KeyDownEvent, _, cx| {
            if matches!(e.keystroke.key.as_str(), "left" | "right") {
                let m = !p.missed;
                p.set_missed(m, cx);
                cx.stop_propagation();
            }
        }));
        div()
            .relative()
            .size_full()
            .child(
                page_scroller("recents-scroll", &self.scroll, cx)
                    .child(div().h(px(NAV_H)))
                    .child(large_title(t("phone.recents.title"), window))
                    .map(|d| {
                        if n == 0 {
                            let title = if missed { t("phone.recents.emptyMissed") } else { t("phone.recents.empty") };
                            d.child(empty(title, self.error.clone(), window, cx))
                        } else {
                            d.child(list)
                        }
                    })
                    .child(div().h(px(PAGE_BOTTOM))),
            )
            .child(Nav::new("recents-nav", t("phone.recents.title")).left(edit_pill("recents-edit", window, cx)).center(seg).render(top, window, cx))
    }
}

// ---- Contacts ----

struct Section {
    /// the index letter, or none when a search hides the heads
    key: Option<char>,
    start: usize,
    len: usize,
    top: f32,
    height: f32,
}

pub struct ContactsPage {
    items: Rc<Vec<ContactRow>>,
    sections: Vec<Section>,
    height: f32,
    query: String,
    /// why the list is empty (sync state)
    state: Option<SharedString>,
    /// the line under the search field (contacts only)
    note: Option<SharedString>,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    scrub: Option<char>,
    avatars: Entity<Avatars>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<ListEvent> for ContactsPage {}

impl ContactsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let avatars = avatar::get(cx);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("phone.contacts.search")));
        let subs = vec![
            cx.observe(&avatars, |_, _, cx| cx.notify()),
            cx.subscribe(&input, |p: &mut Self, input, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    let v = input.read(cx).value().to_string();
                    p.set_query(v.clone(), cx);
                    cx.emit(ListEvent::Query(v));
                }
            }),
        ];
        ContactsPage {
            items: Rc::new(Vec::new()),
            sections: Vec::new(),
            height: 0.,
            query: String::new(),
            state: None,
            note: None,
            input,
            scroll: ScrollHandle::new(),
            scrub: None,
            avatars,
            _subs: subs,
        }
    }

    /// The rows, already sorted (`sort_contacts`), and the sync note for an empty store.
    pub fn set_items(&mut self, items: Rc<Vec<ContactRow>>, state: Option<String>, cx: &mut Context<Self>) {
        self.items = items;
        self.state = state.map(Into::into);
        self.layout();
        cx.notify();
    }

    pub fn set_note(&mut self, note: Option<SharedString>, cx: &mut Context<Self>) {
        if self.note != note {
            self.note = note;
            cx.notify();
        }
    }

    fn set_query(&mut self, q: String, cx: &mut Context<Self>) {
        if self.query != q {
            let heads = self.query.is_empty() != q.is_empty();
            self.query = q;
            // a new search starts at the top
            self.scroll.set_offset(point(px(0.), px(0.)));
            if heads {
                self.layout();
            }
            cx.notify();
        }
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
        // the caret stays in the field after its clear button
        let h = self.input.read(cx).focus_handle(cx);
        window.focus(&h, cx);
        self.set_query(String::new(), cx);
        cx.emit(ListEvent::Query(String::new()));
    }

    fn layout(&mut self) {
        let heads = self.query.is_empty();
        let head = if heads { HEAD_H } else { 0. };
        let mut out: Vec<Section> = Vec::new();
        let mut top = 0.;
        for (i, c) in self.items.iter().enumerate() {
            let key = heads.then_some(c.letter);
            match out.last_mut() {
                Some(s) if s.key == key => {
                    s.len += 1;
                    s.height += CONTACT_H;
                }
                _ => {
                    if let Some(s) = out.last() {
                        top += s.height;
                    }
                    out.push(Section { key, start: i, len: 1, top, height: head + CONTACT_H });
                }
            }
        }
        self.height = out.last().map(|s| s.top + s.height).unwrap_or(0.);
        self.sections = out;
    }

    fn list_top(&self) -> f32 {
        NAV_H + TITLE_H + SEARCH_H + if self.note.is_some() { LIMIT_H } else { 0. }
    }

    /// The letter's section (else the next one after it, else the last) right under the bar.
    fn jump(&mut self, letter: char, cx: &mut Context<Self>) {
        let at = INDEX.iter().position(|c| *c == letter).unwrap_or(0);
        let pos = |k: Option<char>| k.and_then(|k| INDEX.iter().position(|c| *c == k)).unwrap_or(INDEX.len());
        let Some(s) = self.sections.iter().find(|s| pos(s.key) >= at).or(self.sections.last()) else { return };
        // chromium keeps scroll offsets on whole pixels
        let y = (self.list_top() + s.top - NAV_H).max(0.).round();
        self.scroll.set_offset(point(px(0.), px(-y)));
        cx.notify();
    }

    fn scrub_at(&mut self, y: Pixels, index_top: Pixels, cx: &mut Context<Self>) {
        let h = INDEX_ROW * INDEX.len() as f32;
        let i = (((f32::from(y - index_top)) / h) * INDEX.len() as f32).floor().clamp(0., (INDEX.len() - 1) as f32) as usize;
        if self.scrub == Some(INDEX[i]) {
            return;
        }
        self.scrub = Some(INDEX[i]);
        self.jump(INDEX[i], cx);
    }

    fn search(&self, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let ph = ph(cx);
        let f = widgets::focus(window, cx);
        // the field's own text is hidden and drawn again with Chromium's spacing and baseline;
        // only its caret and selection show
        let style = InputEditorStyle { foreground: theme::transparent(), muted_foreground: theme::transparent(), caret: ph.blue, selection: ph.blue.opacity(0.3), ..Default::default() };
        self.input.update(cx, |s, _| s.set_editor_style(style));
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let has = !self.query.is_empty();
        // the focus ring is a border around the capsule with a 2 px gap: an outer shadow would
        // show through the translucent fill in GPUI
        div()
            .id("ph-search")
            .mb(px(6.))
            .mx(px(12.))
            .p(px(2.))
            .rounded(px(26.))
            .border_2()
            .border_color(if focused { f } else { theme::transparent() })
            .on_key_down(cx.listener(|p, e: &KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" && !p.query.is_empty() {
                    p.clear(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .h(px(44.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .rounded(px(22.))
                    .bg(ph.search)
                    .text_size(px(17.))
                    .text_color(ph.label)
                    .child(Icon::Search.el(px(17.), ph.label2))
                    .child({
                        let (shown, color) = if has { (self.query.clone(), ph.label) } else { (t("phone.contacts.search").to_string(), ph.label2) };
                        // an input's own 1 px 2 px padding
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .px(px(2.))
                            .flex()
                            .items_center()
                            .child(div().w_full().child(Input::new(&self.input)))
                            .child(div().absolute().top_0().bottom_0().left(px(2.)).right(px(2.)).flex().items_center().overflow_hidden().text_color(color).child(text(17., FontWeight::NORMAL, shown).el(window)))
                    })
                    .when(has, |d| {
                        d.child(
                            div()
                                .id("ph-search-clear")
                                .flex()
                                .items_center()
                                .justify_center()
                                .tab_index(0)
                                .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 2., f)]).rounded_full())
                                .on_click(cx.listener(|p, _, window, cx| p.clear(window, cx)))
                                .child(Icon::Clear.el(px(18.), ph.label3)),
                        )
                    }),
            )
    }
}

/// `boldFamily`: the family name in bold inside the full name, or all of it in bold.
fn name_text(c: &ContactRow) -> T {
    let name = c.name.as_ref();
    let range = if c.family_name.is_empty() { Some(0..name.len()) } else { name.rfind(c.family_name.as_ref()).map(|i| i..i + c.family_name.len()) };
    let r = range.unwrap_or(0..0);
    text(17., FontWeight::NORMAL, name[..r.start].to_string()).then(FontWeight::SEMIBOLD, name[r.clone()].to_string()).then(FontWeight::NORMAL, name[r.end..].to_string()).lh(22.).ellipsis()
}

impl Render for ContactsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ph = ph(cx);
        let top = scroll_top(&self.scroll);
        let view = viewport_h(&self.scroll, window);
        let list_top = self.list_top();
        let heads = self.query.is_empty();
        let head = if heads { HEAD_H } else { 0. };
        let (span_from, span_to) = (top - list_top - OVER, top + view - list_top + OVER);
        let items = self.items.clone();
        let mut wanted = Vec::new();
        let mut list = div().relative().h(px(self.height));
        let line = widgets::hairline(window);
        for s in &self.sections {
            if s.top >= span_to || s.top + s.height <= span_from {
                continue;
            }
            let r0 = ((span_from - s.top - head) / CONTACT_H).floor().max(0.) as usize;
            let r1 = (((span_to - s.top - head) / CONTACT_H).ceil().max(0.) as usize).min(s.len);
            for i in r0.min(r1)..r1 {
                let c = &items[s.start + i];
                let pid = photo_id(Some(&c.id), c.has_photo);
                let photo = pid.as_ref().and_then(|p| self.avatars.read(cx).image(p));
                if photo.is_none() {
                    wanted.extend(pid);
                }
                let me = cx.entity().downgrade();
                let open = c.clone();
                let el = row(ElementId::Name(c.id.clone()), CONTACT_H, 66., i + 1 == s.len, window, cx)
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(s.top + head + i as f32 * CONTACT_H))
                        .on_click(move |_, _, cx| {
                            let _ = me.update(cx, |_, cx| cx.emit(ListEvent::Open(open.clone())));
                        })
                        .child(avatar(&c.name, photo, 40., window, cx))
                        .child(div().flex_1().min_w_0().flex().child(name_text(c).el(window)));
                // the rows draw gray once the list has scrolled (the headers stay cleartype)
                list = list.child(crate::ui::css::text_mode(if top > 0.5 { TextRenderingMode::Grayscale } else { TextRenderingMode::Subpixel }, el));
            }
            // sticky under the bar, inside its own section
            if let Some(k) = s.key {
                let y = (top + NAV_H - list_top).clamp(s.top, s.top + s.height - HEAD_H);
                list = list.child(
                    div()
                        .absolute()
                        .top(px(y))
                        .left(px(16.))
                        .right(px(16.))
                        .h(px(HEAD_H))
                        .pt(px(10.))
                        .text_color(ph.label2)
                        .bg(ph.bg)
                        .border_b(line)
                        .border_color(ph.sep)
                        .child(text(15., FontWeight::NORMAL, k.to_string()).lh(20.).el(window)),
                );
            }
        }
        want_photos(&self.avatars, wanted, cx);

        let n = items.len();
        let count = if n == 1 { tf("phone.contacts.countOne", &[("count", &n)]) } else { tf("phone.contacts.countMany", &[("count", &n)]) };
        let empty_el = (n == 0).then(|| {
            let (title, note) = if self.query.is_empty() {
                (t("phone.contacts.noContacts"), self.state.clone())
            } else {
                (t("phone.contacts.noResults"), Some(tf("phone.contacts.noResultsFor", &[("query", &self.query)])))
            };
            empty(title, note, window, cx)
        });
        let search = self.search(window, cx);
        let scroller = page_scroller("contacts-scroll", &self.scroll, cx)
            .child(div().h(px(NAV_H)))
            .child(large_title(t("phone.contacts.title"), window))
            .child(search)
            .when_some(self.note.clone(), |d, note| {
                d.child(div().pt(px(4.)).pb(px(8.)).px(px(16.)).text_color(ph.label2).child(text(13., FontWeight::NORMAL, note).el(window)))
            })
            .map(|d| match empty_el {
                Some(e) => d.child(e),
                None => d.child(list).child(div().pt(px(16.)).pb(px(8.)).flex().justify_center().text_color(ph.label2).child(text(15., FontWeight::NORMAL, count).el(window))),
            })
            .child(div().h(px(PAGE_BOTTOM)));

        let index = (heads && self.sections.len() > 1).then(|| {
            // `position: fixed; top: 50%; translateY(-46%)` against the window; this page starts
            // under the 34 px title bar
            let ih = INDEX_ROW * INDEX.len() as f32;
            let index_top = px(f32::from(window.viewport_size().height) * 0.5 - 0.46 * ih - 34.);
            let mut idx = div()
                .id("ph-index")
                .absolute()
                .right(px(2.))
                .top(index_top)
                .flex()
                .flex_col()
                .items_center()
                .block_mouse_except_scroll()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |p, e: &MouseDownEvent, _, cx| {
                        p.scrub = None;
                        p.scrub_at(e.position.y, index_top + px(34.), cx);
                    }),
                )
                .on_mouse_move(cx.listener(move |p, e: &MouseMoveEvent, _, cx| {
                    if e.pressed_button == Some(MouseButton::Left) && p.scrub.is_some() {
                        p.scrub_at(e.position.y, index_top + px(34.), cx);
                    }
                }))
                .on_mouse_up(MouseButton::Left, cx.listener(|p, _, _, _| p.scrub = None))
                .on_mouse_up_out(MouseButton::Left, cx.listener(|p, _, _, _| p.scrub = None));
            for (i, k) in INDEX.iter().enumerate() {
                let k = *k;
                idx = idx.child(
                    div()
                        .id(("ph-index-key", i))
                        .px(px(4.))
                        .text_color(ph.blue)
                        .tab_index(0)
                        .on_key_down(cx.listener(move |p, e: &KeyDownEvent, _, cx| {
                            if matches!(e.keystroke.key.as_str(), "enter" | "space") {
                                p.jump(k, cx);
                            }
                        }))
                        .child(text(11., FontWeight::SEMIBOLD, k.to_string()).lh(INDEX_ROW).el(window)),
                );
            }
            // fixed and transformed: its own layer, so gray text
            crate::ui::css::text_mode(TextRenderingMode::Grayscale, idx)
        });

        div()
            .relative()
            .size_full()
            .child(scroller)
            .child(Nav::new("contacts-nav", t("phone.contacts.title")).right(phone_only_circle("contacts-add", Icon::F7("plus"), window, cx)).render(top, window, cx))
            .children(index)
    }
}

// ---- sorting ----

/// Latin letters with marks to their base letter (`Å` under A), lower case.
fn fold(c: char) -> char {
    let base = match c {
        'À'..='Å' | 'à'..='å' | 'Ā' | 'ā' | 'Ă' | 'ă' | 'Ą' | 'ą' => 'a',
        'Ç' | 'ç' | 'Ć' | 'ć' | 'Ĉ' | 'ĉ' | 'Ċ' | 'ċ' | 'Č' | 'č' => 'c',
        'Ď' | 'ď' | 'Đ' | 'đ' => 'd',
        'È'..='Ë' | 'è'..='ë' | 'Ē' | 'ē' | 'Ĕ' | 'ĕ' | 'Ė' | 'ė' | 'Ę' | 'ę' | 'Ě' | 'ě' => 'e',
        'Ĝ' | 'ĝ' | 'Ğ' | 'ğ' | 'Ġ' | 'ġ' | 'Ģ' | 'ģ' => 'g',
        'Ĥ' | 'ĥ' | 'Ħ' | 'ħ' => 'h',
        'Ì'..='Ï' | 'ì'..='ï' | 'Ĩ' | 'ĩ' | 'Ī' | 'ī' | 'Ĭ' | 'ĭ' | 'Į' | 'į' | 'İ' | 'ı' => 'i',
        'Ĵ' | 'ĵ' => 'j',
        'Ķ' | 'ķ' => 'k',
        'Ĺ' | 'ĺ' | 'Ļ' | 'ļ' | 'Ľ' | 'ľ' | 'Ŀ' | 'ŀ' | 'Ł' | 'ł' => 'l',
        'Ñ' | 'ñ' | 'Ń' | 'ń' | 'Ņ' | 'ņ' | 'Ň' | 'ň' => 'n',
        'Ò'..='Ö' | 'Ø' | 'ò'..='ö' | 'ø' | 'Ō' | 'ō' | 'Ŏ' | 'ŏ' | 'Ő' | 'ő' => 'o',
        'Ŕ' | 'ŕ' | 'Ŗ' | 'ŗ' | 'Ř' | 'ř' => 'r',
        'Ś' | 'ś' | 'Ŝ' | 'ŝ' | 'Ş' | 'ş' | 'Š' | 'š' => 's',
        'Ţ' | 'ţ' | 'Ť' | 'ť' | 'Ŧ' | 'ŧ' => 't',
        'Ù'..='Ü' | 'ù'..='ü' | 'Ũ' | 'ũ' | 'Ū' | 'ū' | 'Ŭ' | 'ŭ' | 'Ů' | 'ů' | 'Ű' | 'ű' | 'Ų' | 'ų' => 'u',
        'Ŵ' | 'ŵ' => 'w',
        'Ý' | 'ý' | 'ÿ' | 'Ŷ' | 'ŷ' | 'Ÿ' => 'y',
        'Ź' | 'ź' | 'Ż' | 'ż' | 'Ž' | 'ž' => 'z',
        _ => return c.to_lowercase().next().unwrap_or(c),
    };
    base
}

/// Compares as `Intl.Collator(undefined, { sensitivity: "base", numeric: true })` does for
/// Latin names: marks and case ignored, digit runs by value.
fn collate(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = x.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    x.next();
                }
                let mut nb = String::new();
                while let Some(c) = y.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    y.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(p), Some(q)) => {
                let o = fold(p).cmp(&fold(q));
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Family name then given name, else the whole name (companies, single names).
fn sort_name(c: &ContactRow) -> String {
    let f = c.family_name.trim();
    if f.is_empty() {
        return c.name.trim().to_string();
    }
    let given = match c.name.rfind(f) {
        Some(i) => format!("{}{}", &c.name[..i], &c.name[i + f.len()..]).split_whitespace().collect::<Vec<_>>().join(" "),
        None => String::new(),
    };
    if given.is_empty() { f.to_string() } else { format!("{f} {given}") }
}

fn letter_of(key: &str) -> char {
    let c = key.chars().next().map(fold).unwrap_or('#').to_ascii_uppercase();
    if c.is_ascii_uppercase() { c } else { '#' }
}

/// A to Z, then #; inside a letter by family name, then given name. Off the UI thread.
pub fn sort_contacts(rows: Vec<ContactRow>) -> Vec<ContactRow> {
    let mut keyed: Vec<(String, ContactRow)> = rows
        .into_iter()
        .map(|mut c| {
            let name = sort_name(&c);
            c.letter = letter_of(&name);
            (name, c)
        })
        .collect();
    keyed.sort_by(|(an, a), (bn, b)| {
        (a.letter == '#')
            .cmp(&(b.letter == '#'))
            .then_with(|| collate(an, bn))
            .then_with(|| collate(&a.name, &b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    keyed.into_iter().map(|(_, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    // the glob above brings gpui's `test` attribute; the std one wins by name
    use ::core::prelude::v1::test;

    fn c(id: &str, name: &str, family: &str) -> ContactRow {
        ContactRow { id: id.to_string().into(), name: name.to_string().into(), family_name: family.to_string().into(), ..Default::default() }
    }

    #[test]
    fn sorts_as_ios_does() {
        let rows = vec![c("1", "Zoe Adams", "Adams"), c("2", "Ångström Labs", ""), c("3", "Bob Brown", "Brown"), c("4", "555 Pizza", ""), c("5", "Ann Adams", "Adams")];
        let s = sort_contacts(rows);
        let names: Vec<&str> = s.iter().map(|c| c.name.as_ref()).collect();
        assert_eq!(names, ["Ann Adams", "Zoe Adams", "Ångström Labs", "Bob Brown", "555 Pizza"]);
        assert_eq!(s[2].letter, 'A');
        assert_eq!(s[4].letter, '#');
    }

    #[test]
    fn collates_digits_by_value() {
        assert_eq!(collate("item 9", "item 10"), Ordering::Less);
        assert_eq!(collate("Émile", "emile"), Ordering::Equal);
    }

    #[test]
    fn visible_rows() {
        assert_eq!(visible(0., 800., 101., 74., 1000), (0, 16));
        assert_eq!(visible(10_000., 800., 101., 74., 1000), (127, 152));
        assert_eq!(visible(0., 800., 101., 74., 3), (0, 3));
    }
}
