//! Setup inside the main window: owner `setup`: pairing, the app install, the
//! admin step, and the Wi-Fi probe panel with its live probe.
//!
//! What the main view embeds (it owns where they show):
//! - [`SetupScreen`]: the setup page (install step first when core says so, then the QR code and
//!   the live checklist). Emits [`SetupEvent::Done`] when every step is done and
//!   [`SetupEvent::Close`] from its Close or Cancel button (shown only when built `closable`).
//! - [`InstallScreen`]: the install step alone, for Settings > Reinstall. Emits
//!   [`InstallEvent::Continue`] and [`InstallEvent::Close`].
//! - [`AdminStore`] and [`admin_modal`]: the startup admin step's state (`useAdmin`) and its dialog.
//! - [`StepRow`], [`StepMark`] and [`live_text`]: one checklist row, for the Pair Bluetooth dialog.
//! - [`ProbePanel`]: the Wi-Fi link probe side strip.
//!
//! Host the screens in a scrolling flex column:
//! the screen centres itself with auto margins and falls back to the top when it overflows.
//!
//! Text is laid out as Chromium lays it out (`ui::css`): exact line boxes, and lines broken here at the
//! width the screen measured on its last layout ([`Measure`]).

mod admin;
mod install;
mod installflow;
mod marks;
mod otp;
mod pairing;
mod probe;
mod probeflow;
mod spin;
mod vlabel;

use std::cell::Cell;
use std::rc::Rc;

// the api main embeds; unused until main wires it
#[allow(unused_imports)]
pub use admin::{AdminState, AdminStore, admin_held, admin_items, admin_modal, admin_note, needs_admin};
#[allow(unused_imports)]
pub use install::{InstallEvent, InstallScreen};
#[allow(unused_imports)]
pub use marks::{StepMark, StepRow, live_text, state_text};
#[allow(unused_imports)]
pub use pairing::{SetupEvent, SetupScreen};
#[allow(unused_imports)]
pub use probe::ProbePanel;
pub use spin::{SpinStyle, SpinView, spinner};

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::fonts;
use crate::theme::{self, metrics};
use crate::ui::css;

/// body text: 13 px at 1.45
pub(crate) const LH13: f32 = 13. * 1.45;
pub(crate) const LH12: f32 = 12. * 1.45;

/// `@media (max-width: 600px)`
pub(crate) fn narrow(window: &Window) -> bool {
    window.viewport_size().width <= px(600.)
}

/// `.pair`: the screen's column, centred, at most 860 wide. A hair right and down as a fraction
/// (lengths are rounded before layout, fractions are not): the column lands on a half pixel at most
/// widths, and lines on halves too, and chromium rounds those up where gpui rounds toward zero.
pub(crate) fn screen(m: &Measure) -> Div {
    div()
        .relative()
        .left(relative(0.00002))
        .top(relative(0.00002))
        .w_full()
        .max_w(px(860.))
        .mx_auto()
        .my_auto()
        .pt(px(20.))
        .pb(px(8.))
        .flex()
        .flex_col()
        .gap(px(20.))
        .child(m.probe())
}

/// The width a box got at its last layout, and whether the scroller around it overflowed; a change
/// draws another frame, so text broken at that width follows the window.
#[derive(Clone, Default)]
pub(crate) struct Measure(Rc<Cell<f32>>, Rc<Cell<bool>>);

impl Measure {
    pub fn width(&self) -> Option<f32> {
        let w = self.0.get();
        (w > 0.).then_some(w)
    }

    /// Chromium gives an overflowing scroller its own opaque layer and draws its text LCD; one that
    /// fits paints with the page, grayscale.
    pub fn text_mode(&self) -> TextRenderingMode {
        if self.1.get() { TextRenderingMode::Subpixel } else { TextRenderingMode::Grayscale }
    }

    /// Lay it over the screen (its parent `relative`), inside the host's scroller.
    pub fn probe(&self) -> impl IntoElement {
        let (cell, over) = (self.0.clone(), self.1.clone());
        canvas(
            move |b, window, _| {
                let w = f32::from(b.size.width);
                // the host's 4 + 24 padding around the screen
                let o = b.size.height + px(28.) > window.content_mask().bounds.size.height + px(0.5);
                if (w - cell.get()).abs() > 0.001 || o != over.get() {
                    cell.set(w);
                    over.set(o);
                    window.on_next_frame(|w, _| w.refresh());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

/// Width of one line of SF Pro Text, as shaped.
pub(crate) fn text_w(window: &Window, size: f32, weight: FontWeight, text: &str) -> f32 {
    let font = Font { weight, ..gpui_kit::font(fonts::TEXT) };
    let run = TextRun { len: text.len(), font, color: Hsla::default(), background_color: None, underline: None, strikethrough: None };
    f32::from(window.text_system().shape_line(SharedString::from(text.to_string()), px(size), &[run], None).width)
}

/// CSS `72ch` in the given size and weight.
pub(crate) fn ch72(window: &Window, size: f32, weight: FontWeight) -> f32 {
    72. * text_w(window, size, weight, "0")
}

/// Where the screen's column really starts. Chromium keeps the fraction (the column is centred, and
/// lands on half pixels) and draws text there; gpui's layout snaps every box to whole pixels. Text
/// is painted the difference off its box.
#[derive(Clone, Copy, Default)]
pub(crate) struct Frac {
    left: f32,
    /// where gpui's box starts less where chromium's does (boxes placed from the right edge)
    off: f32,
    eps: f32,
    /// the window's scale factor
    k: f32,
    /// the screen's left edge and its width in chromium and in gpui (their scrollbars differ by a
    /// fraction at 150%)
    screen: f32,
    wc: f32,
    wg: f32,
}

impl Frac {
    /// From the window: main's body padding (16 at 640 and under), its scrollbar gutter once the
    /// screen overflows, and the hair the column is moved right ([`screen`]).
    pub fn of(window: &Window, m: &Measure) -> Frac {
        let vw = f32::from(window.viewport_size().width);
        let pad = if vw <= 640. { 16. } else { 20. };
        let k = window.scale_factor();
        // chromium's scrollbar is whole device pixels (23 at 150%)
        let gutter = if m.1.get() { (css::GUTTER * k).round() / k } else { 0. };
        let avail = (vw - 2. * pad - gutter).max(0.);
        let wc = avail.min(860.);
        let left = pad + (avail - wc) / 2.;
        Frac { left, off: 0., eps: avail * 0.00002, k, screen: left, wc, wg: m.width().unwrap_or(wc) }
    }

    /// The same column `k` px further right (a fraction where a box ends at a text's width).
    pub fn at(self, k: f32) -> Frac {
        Frac { left: self.left + k, ..self }
    }

    /// The screen's width as chromium has it (text breaks there), once gpui has measured one.
    pub fn width(self, m: &Measure) -> Option<f32> {
        m.width().map(|_| self.wc)
    }

    /// A box starting `r` px in from the screen's right edge.
    pub fn end(self, r: f32) -> Frac {
        Frac { left: self.screen + self.wc - r, off: self.wg - self.wc, ..self }
    }

    /// The glyph shift for text whose box starts here; boxes snap in device pixels.
    pub fn dx(self) -> f32 {
        let k = if self.k > 0. { self.k } else { 1. };
        let (l, x) = (self.left * k, (self.left + self.off + self.eps) * k);
        // taffy's bounds round half toward zero
        let w = x.floor();
        let snapped = w + if x - w > 0.5 { 1. } else { 0. };
        (l - snapped) / k
    }
}

/// One line of SF Pro Text on chromium's baseline and at its fractional x.
pub(crate) fn tline(window: &Window, size: f32, weight: FontWeight, text: impl Into<SharedString>, f: Frac) -> Div {
    css::spaced_line_in(window, fonts::TEXT, size, size * 1.45, weight, 0., text, None, f.dx())
}

/// Text that wraps at `width` (known) or by layout (not yet measured), in exact line boxes.
pub(crate) fn para(window: &Window, size: f32, weight: FontWeight, text: impl Into<SharedString>, width: Option<f32>, f: Frac) -> Div {
    let text: SharedString = text.into();
    match width {
        Some(w) => div().flex().flex_col().children(css::break_lines(window, size, weight, &text, w).into_iter().map(|l| tline(window, size, weight, l, f))),
        None => css::block(size, size * 1.45, text).font_weight(weight),
    }
}

/// `.pair-head h1` (22 under 600 wide): SF Pro Display Bold (650 has no face), -0.015em.
pub(crate) fn heading(text: SharedString, window: &Window, f: Frac) -> Div {
    let size = if narrow(window) { 22. } else { 26. };
    div().mb(px(4.)).child(css::spaced_line_in(window, fonts::DISPLAY, size, size * 1.1, FontWeight::BOLD, -0.015, text, None, f.dx()))
}

/// `.pair-head p`: muted, at most 72ch, `text-wrap: pretty`.
pub(crate) fn intro(text: SharedString, width: Option<f32>, window: &Window, cx: &App, f: Frac) -> Div {
    let c = theme::colors(window, cx);
    let w = width.map(|w| w.min(ch72(window, 13., FontWeight::NORMAL)));
    div().text_color(c.muted).child(para(window, 13., FontWeight::NORMAL, text, w, f))
}

/// `.pair-steps`: the rounded list on the surface.
pub(crate) fn steps_box(window: &Window, cx: &App) -> Div {
    let c = theme::colors(window, cx);
    div().flex().flex_col().py(px(4.)).rounded(metrics::R_LG).bg(c.surface).border_1().border_color(c.line)
}

/// `.pair-foot`: right aligned, the error on the left.
pub(crate) fn footer(err: &SharedString, window: &Window, cx: &App) -> Div {
    let c = theme::colors(window, cx);
    div()
        .flex()
        .justify_end()
        .items_center()
        .gap(px(8.))
        .min_h(px(32.))
        .when(!err.is_empty(), |d| d.child(div().mr_auto().text_color(c.red).child(css::block(12., LH12, err.clone()))))
}

/// `.pair-btn` (`.pair-btn-primary`): 32 high, 16 side padding, the label on Chromium's line.
pub(crate) fn pair_btn(id: impl Into<ElementId>, label: impl Into<SharedString>, primary: bool, disabled: bool, window: &Window, cx: &App) -> Stateful<Div> {
    pair_btn_at(id, label, primary, disabled, None, window, cx)
}

/// [`pair_btn`] whose box starts at `f` (the label then sits at chromium's fractional x).
pub(crate) fn pair_btn_at(id: impl Into<ElementId>, label: impl Into<SharedString>, primary: bool, disabled: bool, f: Option<Frac>, window: &Window, cx: &App) -> Stateful<Div> {
    let c = theme::colors(window, cx);
    let a = &theme::theme(cx).app;
    // the primary's border is its fill: left clear, so opacity does not stack it over the fill
    let (bg, hover, fg, border, weight) = if primary {
        (a.tether_fill, a.tether_fill_hover, a.on_fill, gpui_kit::transparent_black(), FontWeight::BOLD)
    } else {
        (c.surface, c.hover, c.fg, c.line_strong, FontWeight::NORMAL)
    };
    let ring = theme::ring(c.bg, c.focus);
    let el = div()
        .id(id.into())
        .h(px(32.))
        .px(px(16.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .rounded(metrics::R_SM)
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .whitespace_nowrap()
        .child(match f {
            Some(f) => tline(window, 13., weight, label, f.at(17.)),
            None => css::line_exact(window, 13., LH13, weight, label.into()),
        });
    if disabled {
        el.opacity(0.55)
    } else {
        el.tab_index(0).cursor_pointer().hover(move |s| s.bg(hover)).focus_visible(move |s| s.shadow(ring.clone()))
    }
}

/// Where each footer button starts: they sit right aligned with 8 between, `(label, primary)` in
/// order; the screen is `w` wide.
pub(crate) fn foot_at(window: &Window, w: Option<f32>, f: Frac, buttons: &[(&SharedString, bool)]) -> Vec<Option<Frac>> {
    let widths: Vec<f32> = buttons.iter().map(|(l, p)| text_w(window, 13., if *p { FontWeight::BOLD } else { FontWeight::NORMAL }, l) + 34.).collect();
    let mut right = 0.;
    let mut out = vec![None; widths.len()];
    for i in (0..widths.len()).rev() {
        right += widths[i];
        out[i] = w.map(|_| f.end(right));
        right += 8.;
    }
    out
}

/// `position: sticky; top: 0` for a column in a row: the child moves down with the scroll until
/// its bottom meets the row's. The box itself stretches to the row (`align-self: stretch`), so its
/// bounds are the sticky limits; the scrollport is the content mask the scroller set.
pub(crate) struct Sticky {
    width: Pixels,
    child: AnyElement,
}

pub(crate) fn sticky(width: Pixels, child: impl IntoElement) -> Sticky {
    Sticky { width, child: child.into_any_element() }
}

impl Element for Sticky {
    type RequestLayoutState = LayoutId;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, LayoutId) {
        let child = self.child.request_layout(window, cx);
        let mut style = Style::default();
        style.display = Display::Flex;
        style.flex_direction = FlexDirection::Column;
        style.align_self = Some(AlignSelf::Stretch);
        style.flex_shrink = 0.;
        style.size.width = self.width.into();
        (window.request_layout(style, [child], cx), child)
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, child: &mut LayoutId, window: &mut Window, cx: &mut App) {
        let inner = window.layout_bounds(*child);
        let port = window.content_mask().bounds;
        let room = (bounds.size.height - inner.size.height).max(px(0.));
        // chromium sticks it below the scroller's 4 px top padding
        let off = (port.origin.y + px(4.) - bounds.origin.y).max(px(0.)).min(room);
        window.with_element_offset(point(px(0.), off), |window| self.child.prepaint(window, cx));
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut LayoutId, _: &mut (), window: &mut Window, cx: &mut App) {
        self.child.paint(window, cx);
    }
}

/// `font-variant-numeric: tabular-nums`
pub(crate) fn tnum() -> FontFeatures {
    FontFeatures::new(FontFeatureTag::new(*b"tnum").map(|t| (t, 1)))
}
