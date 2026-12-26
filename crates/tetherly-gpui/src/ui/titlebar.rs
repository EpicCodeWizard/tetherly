//! The custom title bar.
//!
//! The left side is a native caption (`WindowControlArea::Drag`): drag to move and snap,
//! double-click to maximize, right-click and Alt+Space for Windows' own window menu. The three
//! buttons are native caption buttons too (`Min`, `Max`, `Close`), so Snap Layouts show on the
//! maximize button and a click runs the system command; the close button's click goes through the
//! window manager's close request (hide to tray, or hide a kept window).
//!
//! ```ignore
//! TitleBar::new(window, cx).child(brand)                  // the window's scope colours
//! TitleBar::main(cx).child(brand)                         // main: the blue bar
//! TitleBar::new(window, cx).height(px(34.)).button_width(px(48.)).no_maximize()
//! ```

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::css;
use crate::theme::{self, metrics};

mod caption;
use caption::Glyph;

#[derive(IntoElement)]
pub struct TitleBar {
    content: Vec<AnyElement>,
    no_maximize: bool,
    height: Pixels,
    padding_left: Pixels,
    button_width: Pixels,
    bg: Option<Hsla>,
    fg: Option<Hsla>,
    button: Hsla,
    button_hover_bg: Hsla,
    button_hover_fg: Hsla,
    close_hover_bg: Hsla,
    /// an opaque bar's text is drawn with cleartype, except phone and photos, whose bar text
    /// sits in an opacity layer or over the content
    lcd: bool,
}

impl TitleBar {
    /// A title bar in the window's scope colours: transparent, muted buttons (`.titlebar`).
    pub fn new(window: &Window, cx: &App) -> Self {
        let c = theme::colors(window, cx);
        let iphone = c.titlebar_h == metrics::TITLEBAR_H_IPHONE;
        TitleBar {
            content: Vec::new(),
            no_maximize: false,
            height: c.titlebar_h,
            padding_left: if iphone { px(14.) } else { px(16.) },
            button_width: metrics::TB_BTN_W,
            bg: None,
            fg: None,
            button: c.muted,
            button_hover_bg: c.hover,
            button_hover_fg: c.fg,
            close_hover_bg: c.close_hover,
            lcd: !iphone,
        }
    }

    /// The main window's blue bar.
    pub fn main(cx: &App) -> Self {
        let a = &theme::theme(cx).app;
        TitleBar {
            content: Vec::new(),
            no_maximize: false,
            height: metrics::TITLEBAR_H,
            padding_left: px(16.),
            button_width: metrics::TB_BTN_W,
            bg: Some(a.bar),
            fg: Some(a.on_fill),
            button: a.on_fill_soft,
            button_hover_bg: a.on_fill_hover,
            button_hover_fg: a.on_fill,
            close_hover_bg: a.close_hover,
            lcd: true,
        }
    }

    /// Fixed-size windows: no maximize button.
    pub fn no_maximize(mut self) -> Self {
        self.no_maximize = true;
        self
    }

    pub fn height(mut self, h: Pixels) -> Self {
        self.height = h;
        self
    }

    pub fn padding_left(mut self, p: Pixels) -> Self {
        self.padding_left = p;
        self
    }

    pub fn button_width(mut self, w: Pixels) -> Self {
        self.button_width = w;
        self
    }

    pub fn bg(mut self, c: Hsla) -> Self {
        self.bg = Some(c);
        self
    }

    pub fn fg(mut self, c: Hsla) -> Self {
        self.fg = Some(c);
        self
    }

    /// The caption buttons' glyph colour, and on hover their fill and glyph.
    pub fn buttons(mut self, color: Hsla, hover_bg: Hsla, hover_fg: Hsla) -> Self {
        self.button = color;
        self.button_hover_bg = hover_bg;
        self.button_hover_fg = hover_fg;
        self
    }

    pub fn close_hover(mut self, c: Hsla) -> Self {
        self.close_hover_bg = c;
        self
    }
}

impl ParentElement for TitleBar {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.content.extend(elements);
    }
}

/// Where a caption button sits in css terms: chromium keeps fractional layout and snaps only the
/// glyph, while GPUI snaps each button's bounds, so at 125% or 175% the glyph is placed from these.
#[derive(Clone, Copy)]
struct Slot {
    /// from the bar's right edge to the button's left edge
    from_right: Pixels,
    bar_h: Pixels,
}

#[allow(clippy::too_many_arguments)]
fn caption_button(
    id: &'static str,
    glyph: Glyph,
    area: WindowControlArea,
    w: Pixels,
    slot: Slot,
    color: Hsla,
    hover_bg: Hsla,
    hover_fg: Hsla,
) -> Stateful<Div> {
    // one glyph per colour, the hover swaps which one shows (a canvas has no hover style)
    let layer = |c: Hsla, on_hover: bool| {
        div()
            .absolute()
            .inset_0()
            .map(|mut d| {
                if on_hover {
                    d.style().visibility = Some(Visibility::Hidden);
                }
                d
            })
            .group_hover(id, move |mut s| {
                s.visibility = Some(if on_hover { Visibility::Visible } else { Visibility::Hidden });
                s
            })
            .child(
                canvas(|_, _, _| (), move |b, _, window, _| {
                    let vw = window.viewport_size().width;
                    let x = vw - slot.from_right + (w - px(caption::BOX)) / 2.;
                    let y = b.origin.y + (slot.bar_h - px(caption::BOX)) / 2.;
                    caption::paint(point(x, y), glyph, c, window)
                })
                .size_full(),
            )
    };
    div()
        .id(id)
        .relative()
        .w(w)
        .h_full()
        .flex_shrink_0()
        .group(id)
        .window_control_area(area)
        .hover(move |s| s.bg(hover_bg))
        .child(layer(color, false))
        .child(layer(hover_fg, true))
}

impl RenderOnce for TitleBar {
    fn render(self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let maximized = window.is_maximized();
        let (w, c, hb, mut hf) = (self.button_width, self.button, self.button_hover_bg, self.button_hover_fg);
        // Phone's title bar colour outranks the hover colours, so Phone's glyphs keep their colour on hover, the red close included
        let keep = self.height == metrics::TITLEBAR_H_PHONE;
        let close_fg = if keep { c } else { hex_white() };
        if keep {
            hf = c;
        }
        let lcd = self.lcd && self.bg.is_some_and(|b| b.a >= 1.);
        let bar_h = self.height;
        let slot = |k: f32| Slot { from_right: w * k, bar_h };
        let n = if self.no_maximize { 2. } else { 3. };
        let bar = div()
            .id("titlebar")
            .h(self.height)
            .w_full()
            .flex()
            .items_center()
            .flex_shrink_0()
            .pl(self.padding_left)
            .when_some(self.bg, |d, bg| d.bg(bg))
            .when_some(self.fg, |d, fg| d.text_color(fg))
            .child(
                div()
                    .id("titlebar-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .window_control_area(WindowControlArea::Drag)
                    .children(self.content),
            )
            .child(
                div()
                    .h_full()
                    .flex()
                    .flex_shrink_0()
                    .child(caption_button("tb-min", Glyph::Minimize, WindowControlArea::Min, w, slot(n), c, hb, hf))
                    .when(!self.no_maximize, |d| {
                        d.child(caption_button(
                            "tb-max",
                            if maximized { Glyph::Restore } else { Glyph::Maximize },
                            WindowControlArea::Max,
                            w,
                            slot(2.),
                            c,
                            hb,
                            hf,
                        ))
                    })
                    .child(caption_button("tb-close", Glyph::Close, WindowControlArea::Close, w, slot(1.), c, self.close_hover_bg, close_fg)),
            );
        if lcd { css::text_mode(TextRenderingMode::Subpixel, bar).into_any_element() } else { bar.into_any_element() }
    }
}

fn hex_white() -> Hsla {
    theme::hex(0xffffff)
}
