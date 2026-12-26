//! Text set as Chromium sets it in these windows: letter spacing (the AV windows use -0.02em at the
//! root, which children inherit as pixels), Chromium's line breaks and its baseline in each line
//! box. GPUI's own text has no letter spacing, so every label ran a few pixels wider and wrapped
//! elsewhere. The text is shaped once, broken at the width layout gives it, and painted glyph by
//! glyph.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::{
    App, AvailableSpace, Bounds, Element, ElementId, Font, FontFeatureTag, FontFeatures, FontId, FontWeight, GlobalElementId, GlyphId, Hsla, InspectorElementId, LayoutId, Pixels, SharedString, Size, Style, TextRun, Window, point, px, size,
};

use crate::fonts;

// SF Pro Text: hhea and OS/2 agree, 2048 units per em
const ASC: f32 = 1950. / 2048.;
const DESC: f32 = 494. / 2048.;

/// Baseline from the line box top in Chromium: rounded ascent plus the floored half leading.
fn baseline(size: f32, lh: f32) -> f32 {
    let (a, d) = ((size * ASC).round(), (size * DESC).round());
    let lh = (lh * 64.).floor() / 64.;
    a + ((lh - a - d) / 2.).floor()
}

/// The AV windows' root letter spacing at 17 px, inherited as pixels by everything that sets none.
pub const ROOT: f32 = -0.34;

/// Text `size` px on `lh` px lines with `gap` px of letter spacing after every character.
pub fn st(text: impl Into<SharedString>, size: f32, lh: f32, gap: f32) -> SText {
    SText { text: text.into(), size, lh, gap, weight: FontWeight::NORMAL, family: fonts::TEXT, color: None, center: false, right: false, pretty: false, wrap: true, tnum: false }
}

/// The width chromium gives `text` on one line with `gap` px of letter spacing.
pub fn text_width(window: &Window, text: impl Into<SharedString>, size: f32, weight: FontWeight, gap: f32) -> f32 {
    let text: SharedString = text.into();
    let s = Shaped::new(&text, size, weight, fonts::TEXT, gap, false, window);
    s.width(0, text.len())
}

pub struct SText {
    text: SharedString,
    size: f32,
    lh: f32,
    gap: f32,
    weight: FontWeight,
    family: &'static str,
    color: Option<Hsla>,
    center: bool,
    right: bool,
    pretty: bool,
    wrap: bool,
    tnum: bool,
}

impl SText {
    pub fn weight(mut self, w: FontWeight) -> Self {
        self.weight = w;
        self
    }
    pub fn semibold(self) -> Self {
        self.weight(FontWeight::SEMIBOLD)
    }
    pub fn bold(self) -> Self {
        self.weight(FontWeight::BOLD)
    }
    pub fn color(mut self, c: Hsla) -> Self {
        self.color = Some(c);
        self
    }
    /// `text-align: center`
    pub fn center(mut self) -> Self {
        self.center = true;
        self
    }
    /// `text-align: right`
    pub fn right(mut self) -> Self {
        self.right = true;
        self
    }
    /// `font-variant-numeric: tabular-nums`
    pub fn tnum(mut self) -> Self {
        self.tnum = true;
        self
    }
    /// `text-wrap: pretty`: no lone word on the last line
    pub fn pretty(mut self) -> Self {
        self.pretty = true;
        self
    }
    pub fn nowrap(mut self) -> Self {
        self.wrap = false;
        self
    }
}

/// The shaped text: glyphs with their x, and the x of every char boundary.
struct Shaped {
    glyphs: Vec<(FontId, GlyphId, f32, usize)>,
    /// x at each byte that starts a char, and at the end
    xs: Vec<f32>,
    /// break chances: (start, end without the trailing space)
    pieces: Vec<(usize, usize)>,
    text: SharedString,
    gap: f32,
}

impl Shaped {
    fn new(text: &SharedString, size: f32, weight: FontWeight, family: &'static str, gap: f32, tnum: bool, window: &Window) -> Self {
        let mut font = Font { weight, ..gpui_kit::font(family) };
        if tnum {
            font.features = FontFeatures::new([(FontFeatureTag::expect_valid(*b"tnum"), 1)]);
        }
        let run = TextRun { len: text.len(), font, color: Hsla::default(), background_color: None, underline: None, strikethrough: None };
        let line = window.text_system().shape_line(text.clone(), px(size), &[run], None);
        let n = text.len();
        let mut xs = vec![f32::NAN; n + 1];
        let mut glyphs = Vec::new();
        for r in line.runs.iter() {
            for g in r.glyphs.iter() {
                let x = f32::from(g.position.x);
                if g.index < n && xs[g.index].is_nan() {
                    xs[g.index] = x;
                }
                glyphs.push((r.font_id, g.id, x, g.index));
            }
        }
        xs[n] = f32::from(line.width);
        // bytes inside a char or a ligature take the next known x
        for i in (0..n).rev() {
            if xs[i].is_nan() {
                xs[i] = xs[i + 1];
            }
        }
        // a break after a space, and after a hyphen inside a word ("Wi-" "Fi")
        let mut pieces = Vec::new();
        let b = text.as_bytes();
        let mut i = 0;
        while i < n {
            while i < n && b[i] == b' ' {
                i += 1;
            }
            if i >= n {
                break;
            }
            let s = i;
            while i < n && b[i] != b' ' {
                i += 1;
                if b[i - 1] == b'-' && i < n && b[i] != b' ' {
                    break;
                }
            }
            pieces.push((s, i));
        }
        Shaped { glyphs, xs, pieces, text: text.clone(), gap }
    }

    fn chars(&self, a: usize, b: usize) -> usize {
        self.text[a..b].chars().count()
    }

    /// Width of bytes a..b with its letter spacing, as Chromium measures a line.
    fn width(&self, a: usize, b: usize) -> f32 {
        self.xs[b] - self.xs[a] + self.gap * self.chars(a, b) as f32
    }

    /// Lines as byte ranges, broken where Chromium would at `max`.
    fn lines(&self, max: Option<f32>, pretty: bool) -> Vec<(usize, usize)> {
        let Some(max) = max else {
            return match (self.pieces.first(), self.pieces.last()) {
                (Some(f), Some(l)) => vec![(f.0, l.1)],
                _ => vec![],
            };
        };
        let mut lines: Vec<Vec<usize>> = Vec::new();
        for (i, p) in self.pieces.iter().enumerate() {
            let fits = lines.last().is_some_and(|l| self.width(self.pieces[l[0]].0, p.1) <= max + 0.001);
            match lines.last_mut() {
                Some(l) if fits => l.push(i),
                _ => lines.push(vec![i]),
            }
        }
        let n = lines.len();
        // chromium reflows only a last line that is one word and under a third of the width
        let last_short = |l: &Vec<usize>| self.width(self.pieces[l[0]].0, self.pieces[*l.last().unwrap()].1) < max / 3.;
        if pretty && n >= 2 && lines[n - 1].len() == 1 && last_short(&lines[n - 1]) && lines[n - 2].len() > 2 {
            let w = lines[n - 2].pop().unwrap();
            lines[n - 1].insert(0, w);
        }
        lines.iter().map(|l| (self.pieces[l[0]].0, self.pieces[*l.last().unwrap()].1)).collect()
    }

    fn widest_piece(&self) -> f32 {
        self.pieces.iter().map(|p| self.width(p.0, p.1)).fold(0., f32::max)
    }
}

pub struct Layout {
    shaped: Rc<Shaped>,
    /// the lines broken at layout's own (unrounded) width
    measured: Rc<RefCell<Option<(f32, Vec<(usize, usize)>)>>>,
}

impl Element for SText {
    type RequestLayoutState = Layout;
    type PrepaintState = Vec<(usize, usize)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, _: &mut App) -> (LayoutId, Layout) {
        let shaped = Rc::new(Shaped::new(&self.text, self.size, self.weight, self.family, self.gap, self.tnum, window));
        let s = shaped.clone();
        let measured: Rc<RefCell<Option<(f32, Vec<(usize, usize)>)>>> = Rc::default();
        let m = measured.clone();
        let (lh, wrap, pretty) = (self.lh, self.wrap, self.pretty);
        let mut style = Style::default();
        style.flex_shrink = 1.;
        // a length, so the node's style differs per scale: a window moved to another display
        // otherwise kept the sizes this leaf measured at the old scale
        style.min_size.width = gpui_kit::px(1.).into();
        // keyed by the scale too: a window moved to another display kept the sizes measured at
        // the old scale (as device pixels) until the text changed
        let key = (window.scale_factor().to_bits(), self.text.clone(), self.size.to_bits(), self.gap.to_bits(), self.wrap, self.pretty, self.weight.0.to_bits(), self.tnum);
        let id = window.request_keyed_measured_layout(style, key, move |known: Size<Option<Pixels>>, avail: Size<AvailableSpace>, _, _| {
            let full = s.lines(None, false).first().map(|l| s.width(l.0, l.1)).unwrap_or(0.);
            let max = match (known.width, avail.width) {
                (Some(w), _) => Some(f32::from(w)),
                (None, AvailableSpace::Definite(w)) => Some(f32::from(w)),
                (None, AvailableSpace::MinContent) => Some(s.widest_piece()),
                (None, AvailableSpace::MaxContent) => None,
            };
            let lines = if wrap { s.lines(max, pretty) } else { s.lines(None, false) };
            let w = lines.iter().map(|l| s.width(l.0, l.1)).fold(0., f32::max).min(full);
            let definite = known.width.or(match avail.width {
                AvailableSpace::Definite(w) => Some(w),
                _ => None,
            });
            if let Some(kw) = definite {
                *m.borrow_mut() = Some((f32::from(kw), lines.clone()));
            }
            let w = known.width.map(f32::from).unwrap_or(w);
            size(px(w), px(lh * lines.len().max(1) as f32))
        });
        (id, Layout { shaped, measured })
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, l: &mut Layout, _: &mut Window, _: &mut App) -> Vec<(usize, usize)> {
        if !self.wrap {
            return l.shaped.lines(None, false);
        }
        // the box is rounded to whole pixels: break at the width layout measured with, as chromium does
        let w = f32::from(bounds.size.width);
        if let Some((mw, lines)) = l.measured.borrow().as_ref()
            && (mw - w).abs() < 1.
        {
            return lines.clone();
        }
        l.shaped.lines(Some(w), self.pretty)
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, l: &mut Layout, lines: &mut Vec<(usize, usize)>, window: &mut Window, _: &mut App) {
        let s = &l.shaped;
        let color = self.color.unwrap_or_else(|| window.text_style().color);
        // chromium lays out in device pixels: its baseline is whole device pixels
        let k = window.scale_factor();
        let base = baseline(self.size * k, self.lh * k) / k;
        let bw = f32::from(bounds.size.width);
        for (i, (a, b)) in lines.iter().enumerate() {
            let dx = if self.center { ((bw - s.width(*a, *b)) / 2.).max(0.) } else if self.right { bw - s.width(*a, *b) } else { 0. };
            let y = bounds.origin.y + px(i as f32 * self.lh + base);
            let x0 = s.xs[*a];
            for (f, g, x, idx) in s.glyphs.iter().filter(|g| g.3 >= *a && g.3 < *b) {
                let x = x - x0 + s.gap * s.chars(*a, *idx) as f32 + dx;
                let _ = window.paint_glyph(point(bounds.origin.x + px(x), y), *f, *g, px(self.size), color);
            }
        }
    }
}
