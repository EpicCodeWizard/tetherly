//! Photos' text as Chromium draws it: CSS letter-spacing after every glyph,
//! Chromium's line box and baseline, glyphs on whole device pixels (chromium has no subpixel glyph
//! positions at 100%), and `text-overflow: ellipsis` cut where Chromium cuts it. The colour is the
//! text colour in force where it paints.

use std::rc::Rc;

use gpui_kit::prelude::*;
use gpui_kit::{Div, Font, FontFeatures, FontId, FontWeight, GlyphId, SharedString, TextRun, Window, canvas, div, point, px};

use crate::fonts;
use crate::ui::css::{hstrut, strut};

// SF Pro Text and Display share these: hhea and OS/2 agree, 2048 units per em
const ASC: f32 = 1950. / 2048.;
const DESC: f32 = 494. / 2048.;

/// Baseline from the line box top in Chromium (device pixels, then back to px).
pub fn baseline(size: f32, lh: f32, k: f32) -> f32 {
    let (s, l) = (size * k, lh * k);
    let (a, d) = ((s * ASC).round(), (s * DESC).round());
    // layout units are 1/64 px
    let l = (l * 64.).floor() / 64.;
    (a + ((l - a - d) / 2.).floor()) / k
}

/// One line of photos text. Build with [`line`]; it is an element itself, or [`L::el`] for the box.
#[derive(Clone, IntoElement)]
pub struct L {
    family: &'static str,
    size: f32,
    lh: f32,
    track: f32,
    weight: FontWeight,
    text: SharedString,
    ellipsis: bool,
    tnum: bool,
}

/// A line of SF Pro Text at `size`/`lh` and `weight`, `track` px of letter-spacing per glyph.
pub fn line(size: f32, lh: f32, weight: FontWeight, track: f32, s: impl Into<SharedString>) -> L {
    L { family: fonts::TEXT, size, lh, track, weight, text: s.into(), ellipsis: false, tnum: false }
}

impl L {
    /// SF Pro Display (`--ph-font-display`).
    pub fn display(mut self) -> Self {
        self.family = fonts::DISPLAY;
        self
    }

    /// Cut with an ellipsis when the box is narrower than the text.
    pub fn ellipsis(mut self) -> Self {
        self.ellipsis = true;
        self
    }

    /// Tabular figures (`font-variant-numeric: tabular-nums`).
    pub fn tnum(mut self) -> Self {
        self.tnum = true;
        self
    }

    /// The width Chromium gives the line, the spacing after the last glyph included.
    pub fn width(&self, window: &Window) -> f32 {
        shape(window, self, &self.text).1
    }

    pub fn el(self, window: &Window) -> Div {
        let (glyphs, w) = shape(window, &self, &self.text);
        let ell = if self.ellipsis { Some(shape(window, &self, &SharedString::new_static("\u{2026}"))) } else { None };
        let glyphs = Rc::new(glyphs);
        let (size, lh) = (self.size, self.lh);
        div()
            .relative()
            .flex()
            .items_start()
            .min_w_0()
            .child(strut(lh))
            .child(hstrut(w))
            .child(
                canvas(
                    |_, _, _| (),
                    move |b, _, window, _| {
                        let k = window.scale_factor();
                        let ink = window.text_style().color;
                        let base = baseline(size, lh, k);
                        // an ellipsis line cuts where its clipping parent (overflow hidden) ends
                        let avail = f32::from(window.content_mask().bounds.right() - b.origin.x);
                        // whole device pixels: chromium has no subpixel glyph positions at 100%
                        let snap = |v: f32| (v * k + 0.5).floor() / k;
                        let y = snap(f32::from(b.origin.y) + base);
                        let x0 = f32::from(b.origin.x);
                        let paint = |g: &[Glyph], dx: f32, window: &mut Window| {
                            for g in g {
                                let _ = window.paint_glyph(point(px(snap(x0 + dx + g.x)), px(y)), g.font, g.id, px(size), ink);
                            }
                        };
                        match &ell {
                            // layout rounds the box to whole pixels, so a line a fraction wider still fits
                            Some((e, ew)) if w > avail + 1. => {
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

impl RenderOnce for L {
    fn render(self, window: &mut Window, _: &mut gpui_kit::App) -> impl IntoElement {
        self.el(window)
    }
}

#[derive(Clone)]
struct Glyph {
    font: FontId,
    id: GlyphId,
    x: f32,
    /// where the next glyph starts, the spacing included
    end: f32,
}

fn shape(window: &Window, t: &L, s: &SharedString) -> (Vec<Glyph>, f32) {
    if s.is_empty() {
        return (Vec::new(), 0.);
    }
    let mut font = Font { weight: t.weight, ..gpui_kit::font(t.family) };
    if t.tnum {
        font.features = super::widgets::tnum();
    } else {
        font.features = FontFeatures::default();
    }
    let run = TextRun { len: s.len(), font, color: Default::default(), background_color: None, underline: None, strikethrough: None };
    let line = window.text_system().shape_line(s.clone(), px(t.size), &[run], None);
    let mut out: Vec<Glyph> = Vec::new();
    let mut n = 0.;
    for r in line.runs.iter() {
        for g in r.glyphs.iter() {
            out.push(Glyph { font: r.font_id, id: g.id, x: f32::from(g.position.x) + n * t.track, end: 0. });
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
        assert_eq!(baseline(17., 22., 1.), 17.);
        assert_eq!(baseline(34., 41., 1.), 32.);
    }
}
