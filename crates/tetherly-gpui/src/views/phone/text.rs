//! The phone window's text as Chromium draws it: CSS letter-spacing after every
//! glyph, mixed weights in one line (the bold family name), Chromium's exact line box and
//! baseline, the baseline on a whole device pixel but each glyph on its quarter pixel (as skia
//! places them, gray or cleartype), and `text-overflow: ellipsis` cut where Chromium cuts it.

use std::rc::Rc;

use gpui_kit::prelude::*;
use gpui_kit::{Div, Font, FontFeatureTag, FontFeatures, FontId, FontWeight, GlyphId, Hsla, SharedString, TextRun, Window, canvas, div, point, px};

use crate::fonts;
use crate::ui::css::{hstrut, strut};

// SF Pro Text, Display and Rounded share these: hhea and OS/2 agree, 2048 units per em
const ASC: f32 = 1950. / 2048.;
const DESC: f32 = 494. / 2048.;

/// The root's `font: 14px/1.4`: text with no line height of its own gets 1.4 of its size.
pub const LH: f32 = 1.4;

/// Baseline from the line box top, in Chromium (device pixels, then back to px).
pub fn baseline(size: f32, lh: f32, k: f32) -> f32 {
    let (s, l) = (size * k, lh * k);
    let (a, d) = ((s * ASC).round(), (s * DESC).round());
    // layout units are 1/64 px
    let l = (l * 64.).floor() / 64.;
    (a + ((l - a - d) / 2.).floor()) / k
}

/// The Phone window's letter spacing for each size, in px.
pub fn track(size: f32) -> f32 {
    match size as i32 {
        34 => 0.4,
        28 => 0.38,
        22 => 0.35,
        20 => 0.38,
        17 => -0.2,
        16 => -0.15,
        15 => -0.1,
        12 => 0.1,
        11 | 10 => 0.15,
        _ => 0.,
    }
}

#[derive(Clone)]
struct Span {
    text: SharedString,
    weight: FontWeight,
    color: Option<Hsla>,
}

/// One line of phone text. Build with [`text`], then [`T::el`].
#[derive(Clone)]
pub struct T {
    family: &'static str,
    size: f32,
    lh: f32,
    track: f32,
    spans: Vec<Span>,
    ellipsis: bool,
    tnum: bool,
}

/// A line at `size` and `weight` in SF Pro Text with the size's tracking and the root's 1.4 line.
pub fn text(size: f32, weight: FontWeight, s: impl Into<SharedString>) -> T {
    T { family: fonts::TEXT, size, lh: (size * LH * 64.).floor() / 64., track: track(size), spans: vec![Span { text: s.into(), weight, color: None }], ellipsis: false, tnum: false }
}

impl T {
    pub fn lh(mut self, lh: f32) -> Self {
        self.lh = lh;
        self
    }

    pub fn family(mut self, f: &'static str) -> Self {
        self.family = f;
        self
    }

    pub fn track(mut self, px: f32) -> Self {
        self.track = px;
        self
    }

    pub fn color(mut self, c: Hsla) -> Self {
        if let Some(s) = self.spans.last_mut() {
            s.color = Some(c);
        }
        self
    }

    /// `font-variant-numeric: tabular-nums`
    pub fn tnum(mut self) -> Self {
        self.tnum = true;
        self
    }

    /// Another run on the same line.
    pub fn then(mut self, weight: FontWeight, s: impl Into<SharedString>) -> Self {
        self.spans.push(Span { text: s.into(), weight, color: None });
        self
    }

    /// Cut with an ellipsis when the box is narrower than the text (`text-overflow: ellipsis`).
    pub fn ellipsis(mut self) -> Self {
        self.ellipsis = true;
        self
    }

    /// The width Chromium gives the line, spacing after the last glyph included.
    pub fn width(&self, window: &Window) -> f32 {
        shape(window, self).1
    }

    pub fn el(self, window: &Window) -> Div {
        let (glyphs, w) = shape(window, &self);
        let ell = if self.ellipsis {
            let one = T { spans: vec![Span { text: "\u{2026}".into(), weight: self.spans[0].weight, color: self.spans[0].color }], ..self.clone() };
            Some(shape(window, &one))
        } else {
            None
        };
        let glyphs = Rc::new(glyphs);
        let (size, lh, ellipsis) = (self.size, self.lh, self.ellipsis);
        div()
            .relative()
            .flex()
            .items_start()
            .min_w_0()
            .child(strut(lh))
            .child(if ellipsis { hstrut(w).flex_shrink(1.).min_w_0() } else { hstrut(w) })
            .child(
                canvas(
                    |_, _, _| (),
                    move |b, _, window, _| {
                        let k = window.scale_factor();
                        let ink = window.text_style().color;
                        let base = baseline(size, lh, k);
                        let avail = f32::from(b.size.width);
                        let snap = |v: f32| (v * k + 0.5).floor() / k;
                        let y = snap(f32::from(b.origin.y) + base);
                        let x0 = f32::from(b.origin.x);
                        let paint = |g: &[Glyph], dx: f32, window: &mut Window| {
                            for g in g {
                                let _ = window.paint_glyph(point(px(x0 + dx + g.x), px(y)), g.font, g.id, px(size), g.color.unwrap_or(ink));
                            }
                        };
                        match &ell {
                            // layout rounds the strut to whole pixels: up to a pixel short is still a fit
                            Some((e, ew)) if w > avail + 1.0 => {
                                // keep the glyphs that end before the ellipsis would start
                                let room = avail - ew;
                                let keep: Vec<Glyph> = glyphs.iter().take_while(|g| g.end <= room).cloned().collect();
                                let at = keep.last().map(|g| g.end).unwrap_or(0.);
                                paint(&keep, 0., window);
                                paint(e, at, window);
                            }
                            _ => paint(&glyphs, 0., window),
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

#[derive(Clone)]
struct Glyph {
    font: FontId,
    id: GlyphId,
    x: f32,
    /// where the next glyph starts, the spacing included
    end: f32,
    color: Option<Hsla>,
}

fn shape(window: &Window, t: &T) -> (Vec<Glyph>, f32) {
    let all: String = t.spans.iter().map(|s| s.text.as_ref()).collect();
    if all.is_empty() {
        return (Vec::new(), 0.);
    }
    let features = if t.tnum { FontFeatures::new([(FontFeatureTag::expect_valid(*b"tnum"), 1)]) } else { FontFeatures::default() };
    let runs: Vec<TextRun> = t
        .spans
        .iter()
        .filter(|s| !s.text.is_empty())
        .map(|s| TextRun { len: s.text.len(), font: Font { weight: s.weight, features: features.clone(), ..gpui_kit::font(t.family) }, color: Hsla::default(), background_color: None, underline: None, strikethrough: None })
        .collect();
    // the span a byte offset falls in, for its colour
    let mut bounds = Vec::new();
    let mut at = 0;
    for s in t.spans.iter() {
        at += s.text.len();
        bounds.push((at, s.color));
    }
    let color_at = |i: usize| bounds.iter().find(|(end, _)| i < *end).and_then(|(_, c)| *c);
    let line = window.text_system().shape_line(all.into(), px(t.size), &runs, None);
    let mut out: Vec<Glyph> = Vec::new();
    let mut n = 0.;
    for r in line.runs.iter() {
        for g in r.glyphs.iter() {
            out.push(Glyph { font: r.font_id, id: g.id, x: f32::from(g.position.x) + n * t.track, end: 0., color: color_at(g.index) });
            n += 1.;
        }
    }
    let w = f32::from(line.width) + n * t.track;
    let len = out.len();
    for i in 0..len {
        out[i].end = if i + 1 < len { out[i + 1].x } else { w };
    }
    (out, w)
}

#[cfg(test)]
mod tests {
    use super::baseline;
    use ::core::prelude::v1::test;

    #[test]
    fn baselines() {
        // 17/22: ascent 16, descent 4, a pixel of leading above
        assert_eq!(baseline(17., 22., 1.), 17.);
        assert_eq!(baseline(34., 41., 1.), 32.);
    }
}
