//! The Phone window's own controls: glass circles and pills, the segmented control,
//! the info button, the empty state and the iOS 26 navigation bar with its large title.

use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::i18n::t;
use crate::theme::{self, PhoneColors};
use crate::ui::motion::{self, ease, ms};
use crate::ui::{Icon, Tip};
use crate::fonts;

use super::text::text;

/// Height of the sticky `.ph-nav` bar.
pub const NAV_H: f32 = 54.;
/// `.ph-large-title` with its margins (4 + 41 + 2).
pub const TITLE_H: f32 = 47.;
/// `.ph-page` bottom padding: clear of the floating tab bar.
pub const PAGE_BOTTOM: f32 = 104.;

pub fn ph(cx: &App) -> PhoneColors {
    theme::theme(cx).phone.clone()
}

/// The scope's focus colour (`--focus`).
pub fn focus(window: &Window, cx: &App) -> Hsla {
    theme::colors(window, cx).focus
}

/// One device pixel: the 0.33 px hairlines of the stylesheet.
pub fn hairline(window: &Window) -> Pixels {
    px(1.0 / window.scale_factor().max(1.0))
}

fn glass_shadow(ph: &PhoneColors) -> Vec<BoxShadow> {
    let mut s = ph.glass_shadow.clone();
    s.push(theme::inset(0., 0., 0., 0.5, ph.glass_edge));
    s
}

/// `.ph-glass-*` with the focus ring added to its shadow.
fn glass_ring(ph: &PhoneColors, focus: Hsla) -> Vec<BoxShadow> {
    let mut s = theme::ring(ph.bg, focus);
    s.extend(ph.glass_shadow.clone());
    s
}

/// `.ph-glass-circle` / `.ph-glass-pill`: a press darkens it (no scale transform in GPUI).
pub fn glass(id: impl Into<ElementId>, disabled: bool, window: &Window, cx: &App) -> Stateful<Div> {
    let ph = ph(cx);
    let f = focus(window, cx);
    let press = theme::mix(ph.label, 0.08, ph.glass);
    let ring = glass_ring(&ph, f);
    div()
        .id(id)
        .h(px(44.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(22.))
        .bg(ph.glass)
        .shadow(glass_shadow(&ph))
        .text_color(if disabled { ph.label3 } else { ph.label })
        .when(!disabled, |d| d.tab_index(0).active(move |s| s.bg(press)).focus_visible(move |s| s.shadow(ring)))
}

pub fn glass_circle(id: impl Into<ElementId>, icon: Icon, size: f32, disabled: bool, window: &Window, cx: &App) -> Stateful<Div> {
    let ph = ph(cx);
    glass(id, disabled, window, cx).w(px(44.)).child(icon.el(px(size), if disabled { ph.label3 } else { ph.label }))
}

pub fn glass_pill(id: impl Into<ElementId>, label: SharedString, disabled: bool, window: &Window, cx: &App) -> Stateful<Div> {
    glass(id, disabled, window, cx).px(px(15.)).child(text(17., FontWeight::MEDIUM, label).el(window))
}

/// The Edit pill: only on the iPhone.
pub fn edit_pill(id: &'static str, window: &Window, cx: &App) -> Stateful<Div> {
    glass_pill(id, t("phone.edit"), true, window, cx).tip(t("phone.onlyOnPhone"))
}

/// A glass circle that only works on the iPhone (`PhoneOnlyCircle`).
pub fn phone_only_circle(id: &'static str, icon: Icon, window: &Window, cx: &App) -> Stateful<Div> {
    glass_circle(id, icon, 22., true, window, cx).tip(t("phone.onlyOnPhone"))
}

/// `.ph-segmented`: two or more options in a glass capsule. `on_pick` gets the index.
pub fn segmented(
    id: &'static str,
    labels: &[SharedString],
    selected: usize,
    window: &Window,
    cx: &App,
    on_pick: impl Fn(usize, &mut Window, &mut App) + Clone + 'static,
) -> Stateful<Div> {
    let ph = ph(cx);
    let f = focus(window, cx);
    let mut el = div()
        .id(id)
        .flex()
        .h(px(44.))
        .p(px(4.))
        .rounded(px(22.))
        .bg(ph.glass)
        .shadow(glass_shadow(&ph));
    for (i, label) in labels.iter().enumerate() {
        let pick = on_pick.clone();
        let sel = i == selected;
        el = el.child(
            div()
                .id((id, i))
                .min_w(px(58.))
                .px(px(14.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(18.))
                .text_color(ph.label)
                .when(sel, |d| d.bg(ph.tab_sel))
                .tab_index(if sel { 0 } else { -1 })
                .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 2., f)]))
                .on_click(move |_, w, cx| pick(i, w, cx))
                .child(text(16., FontWeight::MEDIUM, label.clone()).el(window)),
        );
    }
    el
}

/// `.ph-info`: the blue info glyph, plain (28) or on its round plate (44).
pub fn info_button(id: impl Into<ElementId>, glass: bool, window: &Window, cx: &App, on: impl Fn(&mut Window, &mut App) + 'static) -> Stateful<Div> {
    let ph = ph(cx);
    let f = focus(window, cx);
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .map(|d| if glass { d.size(px(44.)).ml(px(4.)).rounded_full().bg(ph.info_bg) } else { d.size(px(28.)).mr(px(-2.)) })
        .tab_index(0)
        .active(|s| s.opacity(0.5))
        .focus_visible(move |s| s.shadow(theme::ring(ph.bg, f)))
        .tip(t("phone.details"))
        .on_click(move |_, w, cx| {
            cx.stop_propagation();
            on(w, cx)
        })
        .child(Icon::F7("info_circle").el(px(24.), ph.blue))
}

/// `.ph-empty`: 30% down the window, a title and a note.
pub fn empty(title: SharedString, note: Option<SharedString>, window: &Window, cx: &App) -> Div {
    let ph = ph(cx);
    div()
        .pt(window.viewport_size().height * 0.3)
        .px(px(32.))
        .flex()
        .flex_col()
        .items_center()
        .text_center()
        .child(div().w_full().flex().justify_center().text_color(ph.label2).child(text(22., FontWeight::SEMIBOLD, title).ellipsis().el(window)))
        .when_some(note, |d, n| d.child(div().mt(px(8.)).w_full().flex().justify_center().text_color(ph.label2).child(text(15., FontWeight::NORMAL, n).ellipsis().el(window))))
}

/// `.ph-large-title`
pub fn large_title(title: SharedString, window: &Window) -> Div {
    div().h(px(TITLE_H)).pt(px(4.)).px(px(16.)).flex().child(text(34., FontWeight::BOLD, title).family(fonts::DISPLAY).lh(41.).ellipsis().el(window))
}

/// The navigation bar drawn over a page's scroller (`.ph-nav`): clear at rest, the bar fill once
/// the page scrolled, the small centred title once the large one went under it.
pub struct Nav {
    pub id: &'static str,
    pub title: SharedString,
    pub left: Option<AnyElement>,
    pub center: Option<AnyElement>,
    pub right: Option<AnyElement>,
}

impl Nav {
    pub fn new(id: &'static str, title: SharedString) -> Self {
        Nav { id, title, left: None, center: None, right: None }
    }

    pub fn left(mut self, e: impl IntoElement) -> Self {
        self.left = Some(e.into_any_element());
        self
    }

    pub fn center(mut self, e: impl IntoElement) -> Self {
        self.center = Some(e.into_any_element());
        self
    }

    pub fn right(mut self, e: impl IntoElement) -> Self {
        self.right = Some(e.into_any_element());
        self
    }

    /// `scroll_top` is how far the page has scrolled, in px.
    pub fn render(self, scroll_top: f32, window: &mut Window, cx: &mut App) -> Stateful<Div> {
        let ph = ph(cx);
        let scrolled = scroll_top > 0.5;
        // the large title (54 + 4 .. 54 + 45) is gone under the bar
        let collapsed = scroll_top >= TITLE_H - 2.;
        let bar = motion::toggle(window, cx, (ElementId::from(self.id), "bar"), scrolled, Duration::from_millis(200), ease::css);
        let title = motion::toggle(window, cx, (ElementId::from(self.id), "title"), collapsed, ms(180), ease::css);
        let line = hairline(window);
        div()
            .id(self.id)
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(NAV_H))
            .block_mouse_except_scroll()
            .when(!scrolled, |d| d.bg(ph.bg))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(NAV_H))
                    .bg(ph.bar)
                    // box-shadow 0 0.33px: a third of a pixel of the line, just under the bar
                    .child(div().absolute().left_0().right_0().top(px(NAV_H)).h(line).bg(ph.sep.opacity(0.33)))
                    .opacity(bar),
            )
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .pt(px(4.))
                    .pb(px(6.))
                    .px(px(16.))
                    .child(div().flex_1().flex().gap(px(8.)).children(self.left))
                    .child(div().flex().justify_center().min_w_0().child(match self.center {
                        Some(c) => c,
                        // on the bar's translucent fill it draws gray
                        None => crate::ui::css::text_mode(TextRenderingMode::Grayscale, div().opacity(title).child(text(17., FontWeight::SEMIBOLD, self.title).el(window))).into_any_element(),
                    }))
                    .child(div().flex_1().flex().justify_end().gap(px(8.)).children(self.right)),
            )
    }
}

/// How far a page's scroller has scrolled down.
pub fn scroll_top(h: &ScrollHandle) -> f32 {
    (-f32::from(h.offset().y)).max(0.)
}

/// The scroller's height, or the window's while it has not laid out yet.
pub fn viewport_h(h: &ScrollHandle, window: &Window) -> f32 {
    let b = f32::from(h.bounds().size.height);
    if b > 1. { b } else { f32::from(window.viewport_size().height) - 34. }
}
