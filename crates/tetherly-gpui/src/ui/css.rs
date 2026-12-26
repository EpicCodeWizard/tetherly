//! Chromium's text placement for the main window, so its text lands on Chromium's pixel rows.
//!
//! Chromium keeps a line box at its exact height (13 px at 1.45 is 18.85) and puts the baseline at
//! the font's rounded ascent plus the floored half leading. GPUI rounds the line height to whole
//! pixels and centres the unrounded ascent and descent in it, and rounds every authored length
//! before layout. [`line`] gives a single line the exact height (a strut sized by an aspect ratio,
//! which layout does not round) and shifts the glyphs by the difference; [`Css::css_text`] does the
//! shift only, for text that may wrap.

use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, Div, Element, ElementId, Font, FontWeight, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, Pixels, ScrollHandle, SharedString, Styled, TextRenderingMode, TextRun, Window, canvas, div, fill, point, px, size, svg,
};

// SF Pro Text and Display: hhea and OS/2 agree, 2048 units per em
const ASC: f32 = 1950. / 2048.;
const DESC: f32 = 494. / 2048.;

/// Baseline offset from the line box top in Chromium (whole pixels).
fn chromium(size: f32, lh: f32) -> f32 {
    let (a, d) = ((size * ASC).round(), (size * DESC).round());
    // layout units are 1/64 px
    let lh = (lh * 64.).floor() / 64.;
    a + ((lh - a - d) / 2.).floor()
}

/// The same in GPUI: whole-pixel line height, glyph origin rounded half down.
fn gpui(size: f32, lh: f32) -> f32 {
    let v = (lh.round() - size * (ASC + DESC)) / 2. + size * ASC;
    let w = v.floor();
    w + if v - w > 0.5 { 1. } else { 0. }
}

/// Pixels to move GPUI's glyphs down to sit where Chromium's would.
pub fn nudge(size: f32, lh: f32) -> f32 {
    chromium(size, lh) - gpui(size, lh)
}

pub trait Css: Styled + Sized {
    /// Font size and line height, glyphs on Chromium's baseline; the box keeps GPUI's height.
    fn css_text(self, size: f32, lh: f32) -> Self {
        let d = nudge(size, lh);
        let s = self.text_size(px(size)).line_height(px(lh));
        if d == 0. { s } else { s.relative().top(px(d)) }
    }

    /// As [`Css::css_text`] for text that wraps, breaking where Chromium would.
    fn css_wrap(self, size: f32, lh: f32) -> Self {
        self.css_text(size, lh).mr(px(-wrap_slack(size)))
    }

}

impl<T: Styled> Css for T {}

/// A box exactly `h` tall and no wider than nothing: an aspect ratio is a layout relation, so its
/// length is not rounded before layout the way `h(px(..))` is.
pub fn strut(h: f32) -> Div {
    // chromium holds lengths in 1/64 px layout units, cut down from the float
    let h = ((h * 64.).floor() / 64.).max(0.01);
    div().flex_shrink_0().w(px(64.)).mr(px(-64.)).aspect_ratio(64. / h)
}

/// One line of text as Chromium lays it out: the box is `lh` tall to the fraction, the glyphs on
/// Chromium's baseline. Text styles set on the returned box reach the text; `truncate()` on it
/// clips with an ellipsis.
pub fn line(size: f32, lh: f32, content: impl IntoElement) -> Div {
    div()
        .flex()
        .items_start()
        .child(strut(lh))
        // no height of its own: the strut alone sets the line box
        .child(div().flex_1().min_w_0().h(px(0.)).css_text(size, lh).child(content))
}

/// One line of SF Pro Text at `weight`, also exactly as wide as Chromium measures it: layout rounds a
/// text's measured width up, so a row of labels drifts right by up to a pixel per label otherwise.
/// The width comes from a strut; the text paints over it.
pub fn line_exact(window: &Window, size: f32, lh: f32, weight: FontWeight, text: impl Into<SharedString>) -> Div {
    let text: SharedString = text.into();
    let font = Font { weight, ..gpui_kit::font(crate::fonts::TEXT) };
    let run = TextRun { len: text.len(), font, color: Hsla::default(), background_color: None, underline: None, strikethrough: None };
    let w = f32::from(window.text_system().shape_line(text.clone(), px(size), &[run], None).width);
    div()
        .relative()
        .flex()
        .items_start()
        .font_weight(weight)
        .child(strut(lh))
        // the width, at no height
        // the width, at no height; it may give way, so `truncate()` on the box still ellipsizes
        .child(hstrut(w).flex_shrink(1.).min_w_0())
        .child(div().absolute().top(px(nudge(size, lh))).left_0().right_0().whitespace_nowrap().text_size(px(size)).line_height(px(lh)).child(text))
}

/// One line with CSS `letter-spacing` (`em` of the size after every glyph), which GPUI's text has
/// not: the glyphs are shaped here and painted one by one, on Chromium's baseline. `max_w` cuts the
/// line with an ellipsis where Chromium's `text-overflow: ellipsis` would. The colour is the text
/// colour in force where it paints.
pub fn spaced_line(window: &Window, size: f32, lh: f32, weight: FontWeight, em: f32, text: impl Into<SharedString>, max_w: Option<f32>) -> Div {
    spaced_line_in(window, crate::fonts::TEXT, size, lh, weight, em, text, max_w, 0.)
}

/// [`spaced_line`] in another family, the glyphs `dx` off the box's whole-pixel origin: layout
/// snaps boxes to pixels, chromium keeps text at its fractional x (setup's centred column).
#[allow(clippy::too_many_arguments)]
pub fn spaced_line_in(window: &Window, family: &'static str, size: f32, lh: f32, weight: FontWeight, em: f32, text: impl Into<SharedString>, max_w: Option<f32>, dx: f32) -> Div {
    let text: SharedString = text.into();
    let font = Font { weight, ..gpui_kit::font(family) };
    let shape = |s: SharedString| {
        let run = TextRun { len: s.len(), font: font.clone(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None };
        window.text_system().shape_line(s, px(size), &[run], None)
    };
    let gap = em * size;
    // (font, glyph, x) with the spacing added after each glyph
    let place = |line: &gpui_kit::ShapedLine| -> (Vec<(gpui_kit::FontId, gpui_kit::GlyphId, f32)>, f32) {
        let mut out = Vec::new();
        let mut i = 0.;
        for r in line.runs.iter() {
            for g in r.glyphs.iter() {
                out.push((r.font_id, g.id, f32::from(g.position.x) + i * gap));
                i += 1.;
            }
        }
        (out, f32::from(line.width) + i * gap)
    };
    let (mut glyphs, mut w) = place(&shape(text.clone()));
    if let Some(max) = max_w.filter(|m| w > *m) {
        // keep what fits beside the ellipsis
        let (ell, ell_w) = place(&shape(SharedString::new_static("\u{2026}")));
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut n = chars.len();
        loop {
            n = n.saturating_sub(1);
            let head: SharedString = text[..chars.get(n).map(|c| c.0).unwrap_or(0)].trim_end().to_string().into();
            let (g, hw) = place(&shape(head.clone()));
            if hw + ell_w <= max || n == 0 {
                glyphs = g;
                glyphs.extend(ell.iter().map(|(f, id, x)| (*f, *id, x + hw)));
                w = hw + ell_w;
                break;
            }
        }
    }
    // chromium lays out in device pixels (zoom for DSF): its baseline is whole device pixels
    let k = window.scale_factor();
    let base = chromium(size * k, lh * k) / k;
    div()
        .relative()
        .flex()
        .items_start()
        .font_weight(weight)
        .child(strut(lh))
        .child(hstrut(w))
        .child(
            canvas(
                |_, _, _| (),
                move |b, _, window, _| {
                    let color = window.text_style().color;
                    for (f, id, x) in &glyphs {
                        let _ = window.paint_glyph(point(b.origin.x + px(*x + dx), b.origin.y + px(base)), *f, *id, px(size), color);
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}

/// Text `width` wide, broken into lines here the way Chromium breaks them (a line ends once the next
/// word would overflow; `text-wrap: pretty` brings a lone last word down with the one before it),
/// and stacked as exact [`line`] boxes, so every line sits on Chromium's row. For text whose width
/// is known when it is built; [`block`] wraps by layout instead.
pub fn para(window: &Window, size: f32, lh: f32, weight: FontWeight, text: impl Into<SharedString>, width: f32) -> Div {
    let lines = break_lines(window, size, weight, &text.into(), width);
    div().flex().flex_col().font_weight(weight).children(lines.into_iter().map(|l| line(size, lh, l).whitespace_nowrap()))
}

/// The lines [`para`] draws.
pub fn break_lines(window: &Window, size: f32, weight: FontWeight, text: &SharedString, width: f32) -> Vec<SharedString> {
    let font = Font { weight, ..gpui_kit::font(crate::fonts::TEXT) };
    let measure = |s: &str| -> f32 {
        let run = TextRun { len: s.len(), font: font.clone(), color: Hsla::default(), background_color: None, underline: None, strikethrough: None };
        f32::from(window.text_system().shape_line(SharedString::from(s.to_string()), px(size), &[run], None).width)
    };
    // break chances: after a space, and after a hyphen inside a word ("Wi-" "Fi")
    let mut pieces: Vec<(String, bool)> = Vec::new();
    for w in text.split(' ').filter(|w| !w.is_empty()) {
        let parts: Vec<&str> = w.split_inclusive('-').collect();
        for (i, p) in parts.iter().enumerate() {
            pieces.push((p.to_string(), i + 1 == parts.len()));
        }
    }
    let join = |l: &[(String, bool)]| -> String {
        let mut s = String::new();
        for (i, (p, _)) in l.iter().enumerate() {
            if i > 0 && l[i - 1].1 {
                s.push(' ');
            }
            s.push_str(p);
        }
        s
    };
    let mut lines: Vec<Vec<(String, bool)>> = Vec::new();
    for p in pieces {
        let fits = lines.last().is_some_and(|l| {
            let mut t = l.clone();
            t.push(p.clone());
            measure(&join(&t)) <= width
        });
        match lines.last_mut() {
            Some(l) if fits => l.push(p),
            _ => lines.push(vec![p]),
        }
    }
    let n = lines.len();
    if n >= 2 && lines[n - 1].len() == 1 && lines[n - 2].len() > 2 {
        let w = lines[n - 2].pop().unwrap();
        lines[n - 1].insert(0, w);
    }
    lines.iter().map(|l| SharedString::from(join(l))).collect()
}

/// A box exactly `w` wide and no taller than nothing (the width twin of [`strut`]).
pub fn hstrut(w: f32) -> Div {
    // a text's own width, unrounded: chromium's matched best so measured
    let w = w.max(0.01);
    div().flex_shrink_0().h(px(64.)).mb(px(-64.)).aspect_ratio(w / 64.)
}

/// Text that may wrap: at least one exact line box tall, the glyphs on Chromium's baseline, and
/// wrapped as Chromium wraps (see [`Css::css_wrap`]).
pub fn block(size: f32, lh: f32, content: impl IntoElement) -> Div {
    div().flex().items_start().child(strut(lh)).child(div().flex_1().min_w_0().css_wrap(size, lh).child(content))
}

/// GPUI's wrapper counts the space after the last word and sums unkerned advances, so it breaks
/// a line Chromium keeps; the text gets about a space more room than its box.
fn wrap_slack(size: f32) -> f32 {
    (size * 0.28125).round()
}

/// After a layout that used `gutter`, asks for another frame when the box's overflow says the
/// other: the content width the gutter leaves decides the layout, so one look is not always enough.
pub fn overflow_watch(h: &ScrollHandle, gutter: bool) -> impl IntoElement {
    let h = h.clone();
    canvas(
        move |_, window, _| {
            if (h.max_offset().y > px(0.)) != gutter {
                window.on_next_frame(|w, _| w.refresh());
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_0()
}

/// Chromium's classic scrollbar takes this much of a scrolling box once its content overflows.
pub const GUTTER: f32 = 15.;

/// Whether the box `h` tracks overflowed at its last layout. Before the first one there is nothing
/// to measure: say yes and look again next frame.
pub fn overflows(h: &ScrollHandle, window: &Window) -> bool {
    if h.bounds().size.height <= px(0.) {
        window.on_next_frame(|w, _| w.refresh());
        return true;
    }
    h.max_offset().y > px(0.)
}

/// Chromium's classic scrollbar for the box `h` tracks, in `ink`: two 9 x 7 arrows 5 px in from the
/// ends and a 9 px pill on a track 18 px in from each end, sized by the visible share. Lay it over
/// the box (its parent `relative`); it fills the right 15 px.
pub fn scrollbar(h: &ScrollHandle, ink: Hsla) -> Div {
    let arrow = |path: &'static str| svg().path(path).absolute().w(px(9.)).h(px(7.)).right(px(3.)).text_color(ink);
    let h = h.clone();
    div()
        .absolute()
        .top_0()
        .right_0()
        .w(px(GUTTER))
        .h_full()
        .child(arrow("icons/main/sb_up.svg").top(px(5.)))
        .child(arrow("icons/main/sb_down.svg").bottom(px(5.)))
        .child(
            canvas(
                |_, _, _| (),
                move |b, _, window, _| {
                    let view = b.size.height;
                    let max = h.max_offset().y;
                    let content = view + max;
                    // a gutter kept with nothing to scroll shows its arrows only
                    if content <= px(0.) || max <= px(0.) {
                        return;
                    }
                    let track = (view - px(36.)).max(px(0.));
                    let len = (track * (view / content)).round().max(px(18.)).min(track);
                    let off = (-h.offset().y).max(px(0.)).min(max);
                    let top = px(18.) + if max > px(0.) { ((track - len) * (off / max)).round() } else { px(0.) };
                    let r = Bounds { origin: point(b.origin.x + px(3.), b.origin.y + top), size: size(px(9.), len) };
                    window.paint_quad(fill(r, ink).corner_radii(px(4.5)));
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}

/// Paints `child`'s text in `mode`. Chromium draws LCD (cleartype) text only on opaque layers that
/// do not move on their own: the title bar, the status bar and the Settings dialog's scroller get
/// it, the cards' scroller and the animated dialogs stay grayscale (the app's mode).
pub fn text_mode(mode: TextRenderingMode, child: impl IntoElement) -> TextMode {
    TextMode { mode, child: child.into_any_element() }
}

pub struct TextMode {
    mode: TextRenderingMode,
    child: AnyElement,
}

impl Element for TextMode {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) {
        self.child.prepaint(window, cx);
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut App) {
        // the mode is read as each glyph is painted
        let was = cx.text_rendering_mode();
        cx.set_text_rendering_mode(self.mode);
        self.child.paint(window, cx);
        cx.set_text_rendering_mode(was);
    }
}

#[cfg(test)]
mod tests {
    use super::nudge;

    #[test]
    fn measured_lines() {
        // card title 14/16.8 sat right; card state 12/17.4 sat a pixel low
        assert_eq!(nudge(14., 16.8), 0.);
        assert_eq!(nudge(12., 17.4), -1.);
    }
}
