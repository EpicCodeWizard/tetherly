//! The iOS 26 Settings grouped list both windows draw: titled groups of rows in a 26 radius cell with hairlines between the
//! text insets, rows of a label and a right-aligned control with an optional detail under both,
//! and whole-row buttons.

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::ui::css;
use crate::ui::spaced::{ROOT, st, text_width};
use crate::i18n::t;
use crate::theme::{self, IosColors};
use crate::ui::{Icon, Tip};

/// One row: a label (with an optional warning sign), a control, a detail under both.
pub struct Row {
    label: Vec<AnyElement>,
    detail: Option<AnyElement>,
    control: Option<AnyElement>,
    stacked: bool,
}

impl Row {
    /// A label in the row's 17 px text (`.av-label-text`).
    pub fn new(label: impl Into<SharedString>) -> Self {
        Row::el(st(label, 17., 22., ROOT))
    }

    pub fn el(label: impl IntoElement) -> Self {
        // a block that may shrink, so a long label wraps beside its control instead of under it
        Row { label: vec![div().min_w_0().flex_shrink(1.).child(label).into_any_element()], detail: None, control: None, stacked: false }
    }

    /// More pieces after the label text (the warning sign, the changed dot).
    pub fn label_extra(mut self, e: impl IntoElement) -> Self {
        self.label.push(e.into_any_element());
        self
    }

    /// `.av-detail`: 15/20, -0.015em
    pub fn detail(mut self, d: impl Into<SharedString>) -> Self {
        self.detail = Some(st(d, 15., 20., -0.225).pretty().into_any_element());
        self
    }

    pub fn detail_el(mut self, d: impl IntoElement) -> Self {
        self.detail = Some(d.into_any_element());
        self
    }

    pub fn detail_opt(mut self, d: Option<AnyElement>) -> Self {
        self.detail = d;
        self
    }

    pub fn control(mut self, c: impl IntoElement) -> Self {
        self.control = Some(c.into_any_element());
        self
    }

    /// The control under the label, full width (sliders).
    pub fn stacked(mut self) -> Self {
        self.stacked = true;
        self
    }

    pub fn into_div(self, ios: &IosColors) -> Div {
        let label = div().flex().items_center().gap(px(6.)).min_w_0().children(self.label);
        // lengths that land on half device pixels (11, 35, 3 at 150%) are struts: layout rounds an
        // authored length to the device grid and the error adds up down the list
        let detail = self.detail.map(|d| div().flex().flex_col().child(css::strut(3.)).child(div().text_size(px(15.)).line_height(px(20.)).text_color(ios.label2).child(d)));
        let label = label.text_size(px(17.)).line_height(px(22.));
        let has_detail = detail.is_some();
        if self.stacked {
            return div()
                .flex()
                .flex_col()
                .justify_center()
                .min_h(px(52.))
                .px(px(20.))
                .pb(px(8.))
                .gap(px(4.))
                .child(css::strut(11.).mb(px(-4.)))
                .child(label)
                .children(self.control.map(|c| div().w_full().flex().items_center().child(c)))
                .children(detail);
        }
        let control = self.control.map(|c| {
            div()
                .flex_shrink_0()
                .max_w(relative(0.66))
                .min_w_0()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .when(!has_detail, |d| d.min_h(px(30.)))
                .child(c)
        });
        div()
            .flex()
            .flex_col()
            .justify_center()
            .min_h(px(52.))
            .px(px(20.))
            .child(css::strut(11.))
            .child(div().flex().items_center().gap(px(12.)).child(label.flex_1()).children(control))
            .children(detail)
            .child(css::strut(11.))
    }
}

/// A group: title, the rows in one cell, a footer. `first` is the list's first child (12 above it
/// instead of 35).
pub fn group(title: Option<SharedString>, footer: Option<AnyElement>, rows: Vec<AnyElement>, first: bool, scale: f32, dark: bool, ios: &IosColors) -> Div {
    let (hl_h, hl_c) = theme::hairline(scale, ios, dark);
    let n = rows.len();
    div()
        .flex()
        .flex_col()
        .child(css::strut(if first { 12. } else { 35. }))
        .when_some(title, |d, title| {
            d.child(div().px(px(20.)).pb(px(8.)).text_color(ios.label2).child(st(title, 17., 22., ROOT).semibold()))
        })
        .when(n > 0, |d| {
            d.child(div().bg(ios.grouped_cell).rounded(px(26.)).overflow_hidden().children(rows.into_iter().enumerate().map(move |(i, r)| {
                div().relative().child(r).when(i > 0, |d| d.child(div().absolute().top_0().left(px(20.)).right(px(20.)).h(hl_h).bg(hl_c)))
            })))
        })
        .when_some(footer, |d, f| d.child(div().pt(px(8.)).px(px(20.)).text_size(px(13.)).line_height(px(18.)).text_color(ios.label2).child(f)))
}

/// `.av-foot`: 13/18, -0.006em, pretty
pub fn foot(text: impl Into<SharedString>) -> AnyElement {
    st(text, 13., 18., -0.078).pretty().into_any_element()
}

/// `.av-btn`: a 34 px capsule, gray with blue text or filled blue; 15 px semibold, -0.015em. Its
/// width is the text's to the fraction, so the capsule is painted here from the right edge: layout
/// would round its left edge to a whole pixel where chromium antialiases it.
pub fn av_btn(id: impl Into<ElementId>, label: SharedString, primary: bool, disabled: bool, ios: &IosColors, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Stateful<Div> {
    let (bg, hover, fg) = if primary {
        (ios.blue, theme::mix(ios.blue, 0.92, theme::hex(0xffffff)), theme::hex(0xffffff))
    } else {
        (ios.fill3, ios.fill2, ios.blue)
    };
    let text = label.clone();
    let capsule = canvas(
        move |_, window, _| text_width(window, text.clone(), 15., FontWeight::SEMIBOLD, -0.225) + 28.,
        move |b, w, window, _| {
            let hovered = !disabled && b.contains(&window.mouse_position());
            let r = Bounds::new(point(b.right() - px(w), b.origin.y), size(px(w), b.size.height));
            window.paint_quad(fill(r, if hovered { hover } else { bg }).corner_radii(px(17.)));
        },
    )
    .absolute()
    .inset_0();
    let el = div()
        .id(id)
        .relative()
        .h(px(34.))
        .px(px(14.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .text_color(fg)
        .child(capsule)
        // right aligned in its box, so the text keeps chromium's fractional x as the capsule does
        .child(div().flex().flex_col().child(st(label, 15., 22., -0.225).semibold().nowrap().right()));
    if disabled {
        el.opacity(0.4)
    } else {
        // a hover style, so a pointer moving in or out paints again
        el.tab_index(0).cursor_pointer().hover(|s| s.cursor_pointer()).on_click(on_click)
    }
}

/// The warning sign after a label: picking asks first.
pub fn warn_icon(id: impl Into<ElementId>, ios: &IosColors) -> impl IntoElement {
    div().id(id).flex_shrink_0().rounded(px(4.)).tab_index(0).tip(t("settings.asksFirst")).child(Icon::Warning.el(px(15.), ios.orange))
}

/// The blue dot after a label: changed from the default.
pub fn changed_dot(id: impl Into<ElementId>, ios: &IosColors) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .tab_index(0)
        .tip(t("settings.changedFromDefault"))
        .child(div().size(px(8.)).rounded_full().bg(ios.blue))
}

/// A whole row that is a button (Reset).
pub fn action_row(id: impl Into<ElementId>, label: SharedString, destructive: bool, disabled: bool, ios: &IosColors, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Stateful<Div> {
    let (hover, pressed, blue) = (ios.fill3, ios.cell_pressed, ios.blue);
    let el = div()
        .id(id)
        .w_full()
        .min_h(px(52.))
        .px(px(20.))
        .py(px(11.))
        .flex()
        .items_center()
        .text_color(if destructive { ios.red } else { ios.blue })
        .child(st(label, 17., 22., ROOT));
    if disabled {
        el.opacity(0.4)
    } else {
        el.tab_index(0)
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .active(move |s| s.bg(pressed))
            .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 2., blue)]))
            .on_click(on_click)
    }
}

/// A paragraph in the list (`.av-empty`, `.av-error`).
pub fn note(text: impl Into<SharedString>, color: Hsla, error: bool) -> Div {
    let d = div().text_color(color).child(st(text, 15., 22., ROOT));
    if error { d.mt(px(16.)).mx(px(20.)) } else { d.my(px(24.)).mx(px(20.)) }
}
