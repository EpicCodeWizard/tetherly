//! iPhone outlines from a parametric table: screen size in points, the panel's and the body's
//! size in millimetres, the screen's corner radius, the cutout (notch, Dynamic Island or home
//! button) and the side buttons. Everything is vector, so it renders sharp at any DPI; nothing
//! is bundled as an image.
//!
//! Geometry is in points of the phone's own screen, portrait, origin at the body's top left.
//! [`Layout`] places it in a window at a scale, upright or turned on its side.

/// What sits at the top (or bottom) of the face.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cutout {
    /// Full-screen face, nothing cut out (a fallback only).
    None,
    /// Width and height in points, hanging from the screen's top edge.
    Notch { w: f32, h: f32 },
    /// A pill: width, height and its gap below the screen's top edge, in points.
    Island { w: f32, h: f32, top: f32 },
    /// The home button in the chin: diameter in millimetres.
    HomeButton { d_mm: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// A side button: where it starts and how long it is, as fractions of the body's height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    pub side: Side,
    pub at: f32,
    pub len: f32,
}

const fn l(at: f32, len: f32) -> Key {
    Key { side: Side::Left, at, len }
}
const fn r(at: f32, len: f32) -> Key {
    Key { side: Side::Right, at, len }
}

/// Ring/action switch, volume up and down; side button.
const KEYS_MODERN: &[Key] = &[l(0.170, 0.040), l(0.250, 0.068), l(0.345, 0.068), r(0.255, 0.110)];
/// The above plus Camera Control low on the right.
const KEYS_CAMERA_CONTROL: &[Key] =
    &[l(0.170, 0.040), l(0.250, 0.068), l(0.345, 0.068), r(0.255, 0.110), r(0.600, 0.065)];
const KEYS_CLASSIC: &[Key] = &[l(0.135, 0.035), l(0.215, 0.065), l(0.305, 0.065), r(0.215, 0.075)];
/// iPhone SE (first): the power button is on top, so only the left side.
const KEYS_SE1: &[Key] = &[l(0.150, 0.035), l(0.235, 0.060), l(0.320, 0.060)];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Model {
    pub name: &'static str,
    /// ProductType identifiers (lockdown, the Bluetooth model number).
    pub ids: &'static [&'static str],
    /// Screen in points, portrait.
    pub screen_pt: (f32, f32),
    /// Native pixels per point.
    pub scale: f32,
    /// The lit panel and the whole body, in millimetres.
    pub screen_mm: (f32, f32),
    pub body_mm: (f32, f32),
    /// The screen's corner radius in points.
    pub screen_radius: f32,
    pub cutout: Cutout,
    pub keys: &'static [Key],
}

const NOTCH_X: Cutout = Cutout::Notch { w: 209.0, h: 30.0 };
const NOTCH_XR: Cutout = Cutout::Notch { w: 230.0, h: 32.0 };
const NOTCH_12: Cutout = Cutout::Notch { w: 210.0, h: 32.0 };
const NOTCH_13: Cutout = Cutout::Notch { w: 162.0, h: 33.0 };
const ISLAND: Cutout = Cutout::Island { w: 126.0, h: 37.33, top: 11.33 };
const HOME: Cutout = Cutout::HomeButton { d_mm: 11.0 };

// panel mm: native pixels / ppi * 25.4
const SE1_MM: (f32, f32) = (49.9, 88.5);
const S47_MM: (f32, f32) = (58.4, 103.9);
const PLUS_MM: (f32, f32) = (68.4, 121.6);
const X_MM: (f32, f32) = (62.4, 135.1);
const XMAX_MM: (f32, f32) = (68.9, 149.1);
const XR_MM: (f32, f32) = (64.5, 139.6);
const MINI_MM: (f32, f32) = (57.6, 124.9);
const S61_MM: (f32, f32) = (64.6, 139.8);
const S67_MM: (f32, f32) = (71.2, 154.1);
const PRO61_MM: (f32, f32) = (65.1, 141.1);
const PRO67_MM: (f32, f32) = (71.2, 154.4);
const PRO63_MM: (f32, f32) = (66.6, 144.8);
const PRO69_MM: (f32, f32) = (72.9, 158.4);
const AIR_MM: (f32, f32) = (69.6, 151.1);

macro_rules! m {
    ($name:expr, [$($id:expr),*], $pt:expr, $scale:expr, $smm:expr, $bmm:expr, $rad:expr, $cut:expr, $keys:expr) => {
        Model {
            name: $name,
            ids: &[$($id),*],
            screen_pt: $pt,
            scale: $scale,
            screen_mm: $smm,
            body_mm: $bmm,
            screen_radius: $rad,
            cutout: $cut,
            keys: $keys,
        }
    };
}

pub static MODELS: &[Model] = &[
    m!("iPhone SE", ["iPhone8,4"], (320.0, 568.0), 2.0, SE1_MM, (58.6, 123.8), 0.0, HOME, KEYS_SE1),
    m!("iPhone 6", ["iPhone7,2"], (375.0, 667.0), 2.0, S47_MM, (67.0, 138.1), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 6 Plus", ["iPhone7,1"], (414.0, 736.0), 3.0, PLUS_MM, (77.8, 158.1), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 6s", ["iPhone8,1"], (375.0, 667.0), 2.0, S47_MM, (67.1, 138.3), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 6s Plus", ["iPhone8,2"], (414.0, 736.0), 3.0, PLUS_MM, (77.9, 158.2), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 7", ["iPhone9,1", "iPhone9,3"], (375.0, 667.0), 2.0, S47_MM, (67.1, 138.3), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 7 Plus", ["iPhone9,2", "iPhone9,4"], (414.0, 736.0), 3.0, PLUS_MM, (77.9, 158.2), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 8", ["iPhone10,1", "iPhone10,4"], (375.0, 667.0), 2.0, S47_MM, (67.3, 138.4), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone 8 Plus", ["iPhone10,2", "iPhone10,5"], (414.0, 736.0), 3.0, PLUS_MM, (78.1, 158.4), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone SE (2nd generation)", ["iPhone12,8"], (375.0, 667.0), 2.0, S47_MM, (67.3, 138.4), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone SE (3rd generation)", ["iPhone14,6"], (375.0, 667.0), 2.0, S47_MM, (67.3, 138.4), 0.0, HOME, KEYS_CLASSIC),
    m!("iPhone X", ["iPhone10,3", "iPhone10,6"], (375.0, 812.0), 3.0, X_MM, (70.9, 143.6), 39.0, NOTCH_X, KEYS_MODERN),
    m!("iPhone XS", ["iPhone11,2"], (375.0, 812.0), 3.0, X_MM, (70.9, 143.6), 39.0, NOTCH_X, KEYS_MODERN),
    m!("iPhone XS Max", ["iPhone11,4", "iPhone11,6"], (414.0, 896.0), 3.0, XMAX_MM, (77.4, 157.5), 39.0, NOTCH_X, KEYS_MODERN),
    m!("iPhone XR", ["iPhone11,8"], (414.0, 896.0), 2.0, XR_MM, (75.7, 150.9), 41.5, NOTCH_XR, KEYS_MODERN),
    m!("iPhone 11", ["iPhone12,1"], (414.0, 896.0), 2.0, XR_MM, (75.7, 150.9), 41.5, NOTCH_XR, KEYS_MODERN),
    m!("iPhone 11 Pro", ["iPhone12,3"], (375.0, 812.0), 3.0, X_MM, (71.4, 144.0), 39.0, NOTCH_X, KEYS_MODERN),
    m!("iPhone 11 Pro Max", ["iPhone12,5"], (414.0, 896.0), 3.0, XMAX_MM, (77.8, 158.0), 39.0, NOTCH_X, KEYS_MODERN),
    m!("iPhone 12 mini", ["iPhone13,1"], (375.0, 812.0), 3.0, MINI_MM, (64.2, 131.5), 44.0, Cutout::Notch { w: 226.0, h: 34.0 }, KEYS_MODERN),
    m!("iPhone 12", ["iPhone13,2"], (390.0, 844.0), 3.0, S61_MM, (71.5, 146.7), 47.33, NOTCH_12, KEYS_MODERN),
    m!("iPhone 12 Pro", ["iPhone13,3"], (390.0, 844.0), 3.0, S61_MM, (71.5, 146.7), 47.33, NOTCH_12, KEYS_MODERN),
    m!("iPhone 12 Pro Max", ["iPhone13,4"], (428.0, 926.0), 3.0, S67_MM, (78.1, 160.8), 53.33, NOTCH_12, KEYS_MODERN),
    m!("iPhone 13 mini", ["iPhone14,4"], (375.0, 812.0), 3.0, MINI_MM, (64.2, 131.5), 44.0, Cutout::Notch { w: 180.0, h: 34.0 }, KEYS_MODERN),
    m!("iPhone 13", ["iPhone14,5"], (390.0, 844.0), 3.0, S61_MM, (71.5, 146.7), 47.33, NOTCH_13, KEYS_MODERN),
    m!("iPhone 13 Pro", ["iPhone14,2"], (390.0, 844.0), 3.0, S61_MM, (71.5, 146.7), 47.33, NOTCH_13, KEYS_MODERN),
    m!("iPhone 13 Pro Max", ["iPhone14,3"], (428.0, 926.0), 3.0, S67_MM, (78.1, 160.8), 53.33, NOTCH_13, KEYS_MODERN),
    m!("iPhone 14", ["iPhone14,7"], (390.0, 844.0), 3.0, S61_MM, (71.5, 146.7), 47.33, NOTCH_13, KEYS_MODERN),
    m!("iPhone 14 Plus", ["iPhone14,8"], (428.0, 926.0), 3.0, S67_MM, (78.1, 160.8), 53.33, NOTCH_13, KEYS_MODERN),
    m!("iPhone 14 Pro", ["iPhone15,2"], (393.0, 852.0), 3.0, PRO61_MM, (71.5, 147.5), 55.0, ISLAND, KEYS_MODERN),
    m!("iPhone 14 Pro Max", ["iPhone15,3"], (430.0, 932.0), 3.0, PRO67_MM, (77.6, 160.7), 55.0, ISLAND, KEYS_MODERN),
    m!("iPhone 15", ["iPhone15,4"], (393.0, 852.0), 3.0, PRO61_MM, (71.6, 147.6), 55.0, ISLAND, KEYS_MODERN),
    m!("iPhone 15 Plus", ["iPhone15,5"], (430.0, 932.0), 3.0, PRO67_MM, (77.8, 160.9), 55.0, ISLAND, KEYS_MODERN),
    m!("iPhone 15 Pro", ["iPhone16,1"], (393.0, 852.0), 3.0, PRO61_MM, (70.6, 146.6), 55.0, ISLAND, KEYS_MODERN),
    m!("iPhone 15 Pro Max", ["iPhone16,2"], (430.0, 932.0), 3.0, PRO67_MM, (76.7, 159.9), 55.0, ISLAND, KEYS_MODERN),
    m!("iPhone 16", ["iPhone17,3"], (393.0, 852.0), 3.0, PRO61_MM, (71.6, 147.6), 55.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone 16 Plus", ["iPhone17,4"], (430.0, 932.0), 3.0, PRO67_MM, (77.8, 160.9), 55.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone 16 Pro", ["iPhone17,1"], (402.0, 874.0), 3.0, PRO63_MM, (71.5, 149.6), 62.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone 16 Pro Max", ["iPhone17,2"], (440.0, 956.0), 3.0, PRO69_MM, (77.6, 163.0), 62.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone 16e", ["iPhone17,5"], (390.0, 844.0), 3.0, S61_MM, (71.5, 146.7), 47.33, NOTCH_13, KEYS_MODERN),
    m!("iPhone 17 Pro", ["iPhone18,1"], (402.0, 874.0), 3.0, PRO63_MM, (71.9, 150.0), 62.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone 17 Pro Max", ["iPhone18,2"], (440.0, 956.0), 3.0, PRO69_MM, (78.0, 163.4), 62.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone 17", ["iPhone18,3"], (402.0, 874.0), 3.0, PRO63_MM, (71.5, 149.6), 62.0, ISLAND, KEYS_CAMERA_CONTROL),
    m!("iPhone Air", ["iPhone18,4"], (420.0, 912.0), 3.0, AIR_MM, (74.7, 156.2), 60.0, ISLAND, KEYS_CAMERA_CONTROL),
];

/// A modern 6.1 inch phone with the Dynamic Island, for anything not in the table.
pub static GENERIC: Model =
    m!("iPhone", [], (393.0, 852.0), 3.0, PRO61_MM, (71.6, 147.6), 55.0, ISLAND, KEYS_MODERN);

fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect()
}

/// The model for a ProductType (`iPhone14,8`), a marketing name (`iPhone 14 Plus`) or a
/// general info `model` field holding either; the generic outline when nothing matches.
pub fn find(model: &str) -> &'static Model {
    lookup(model).unwrap_or(&GENERIC)
}

/// [`find`] without the fallback.
pub fn lookup(model: &str) -> Option<&'static Model> {
    let k = norm(model);
    if k.is_empty() {
        return None;
    }
    MODELS
        .iter()
        .find(|m| m.ids.iter().any(|id| norm(id) == k))
        .or_else(|| MODELS.iter().find(|m| norm(m.name) == k))
}

/// A rounded rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub r: f32,
}

impl RRect {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        if px < self.x || py < self.y || px > self.right() || py > self.bottom() {
            return false;
        }
        let r = self.r.min(self.w / 2.0).min(self.h / 2.0);
        let cx = px.clamp(self.x + r, self.right() - r);
        let cy = py.clamp(self.y + r, self.bottom() - r);
        let (dx, dy) = (px - cx, py - cy);
        dx * dx + dy * dy <= r * r + 1e-3
    }
    pub fn inset(&self, d: f32) -> RRect {
        RRect { x: self.x + d, y: self.y + d, w: self.w - 2.0 * d, h: self.h - 2.0 * d, r: (self.r - d).max(0.0) }
    }
}

/// The cutout placed on the face, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CutoutShape {
    None,
    /// Hangs from the top edge; `r` rounds its lower corners.
    Notch(RRect),
    Island(RRect),
    /// Centre and radius.
    Home { cx: f32, cy: f32, r: f32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outline {
    pub body: RRect,
    /// The metal band's width; the black bezel is between it and the screen.
    pub band: f32,
    pub screen: RRect,
    pub cutout: CutoutShape,
    /// Side buttons, outside the body.
    pub keys: Vec<RRect>,
    /// How far the buttons stand out from the body.
    pub key_depth: f32,
}

impl Model {
    pub fn pt_per_mm(&self) -> f32 {
        self.screen_pt.0 / self.screen_mm.0
    }

    pub fn screen_px(&self) -> (u32, u32) {
        ((self.screen_pt.0 * self.scale).round() as u32, (self.screen_pt.1 * self.scale).round() as u32)
    }

    pub fn outline(&self) -> Outline {
        self.outline_with(self.screen_pt.1)
    }

    /// The outline with the screen at the stream's exact aspect (`w` x `h` in either orientation),
    /// so the picture fills it edge to edge. The width and the bezels stay; the screen and body
    /// grow or shrink in height. A size far from any phone's keeps the model's own.
    pub fn outline_for(&self, video: Option<(u32, u32)>) -> Outline {
        let Some((w, h)) = video.filter(|v| v.0 > 0 && v.1 > 0) else { return self.outline() };
        let ratio = w.max(h) as f32 / w.min(h) as f32;
        if !(1.3..=2.6).contains(&ratio) {
            return self.outline();
        }
        self.outline_with(self.screen_pt.0 * ratio)
    }

    fn outline_with(&self, sh: f32) -> Outline {
        let k = self.pt_per_mm();
        let sw = self.screen_pt.0;
        let (bw, bh) = (self.body_mm.0 * k, self.body_mm.1 * k + (sh - self.screen_pt.1));
        let (sx, sy) = ((bw - sw) / 2.0, (bh - sh) / 2.0);
        let screen = RRect { x: sx, y: sy, w: sw, h: sh, r: self.screen_radius };
        // the body's corner follows the screen's, a bezel away; classic phones are ~10 mm round
        let body_r = if self.screen_radius > 0.0 { self.screen_radius + sx } else { 9.5 * k };
        let body = RRect { x: 0.0, y: 0.0, w: bw, h: bh, r: body_r };
        let cutout = match self.cutout {
            Cutout::None => CutoutShape::None,
            Cutout::Notch { w, h } => CutoutShape::Notch(RRect { x: sx + (sw - w) / 2.0, y: sy, w, h, r: h * 0.55 }),
            Cutout::Island { w, h, top } => {
                CutoutShape::Island(RRect { x: sx + (sw - w) / 2.0, y: sy + top, w, h, r: h / 2.0 })
            }
            Cutout::HomeButton { d_mm } => {
                CutoutShape::Home { cx: bw / 2.0, cy: (sy + sh + bh) / 2.0, r: d_mm * k / 2.0 }
            }
        };
        let key_depth = 0.6 * k;
        let keys = self
            .keys
            .iter()
            .map(|key| {
                let x = match key.side {
                    Side::Left => -key_depth,
                    Side::Right => bw - key_depth * 0.5,
                };
                RRect { x, y: key.at * bh, w: key_depth * 1.5, h: key.len * bh, r: key_depth * 0.6 }
            })
            .collect();
        Outline { body, band: 0.9 * k, screen, cutout, keys, key_depth }
    }
}

/// A 2D affine map: x' = a*x + c*y + e, y' = b*x + d*y + f (Direct2D's matrix layout).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub e: f32,
    pub f: f32,
}

impl Affine {
    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }
    /// The axis-aligned box of a rectangle (exact for the quarter turns used here).
    pub fn rect(&self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
        let (x0, y0) = self.apply(x, y);
        let (x1, y1) = self.apply(x + w, y + h);
        (x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
    }
}

/// Window pixels of the phone and the side bar for one scale and orientation.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub outline: Outline,
    pub landscape: bool,
    /// Window pixels per point.
    pub scale: f32,
    /// Outline points to window pixels.
    pub xf: Affine,
    pub phone: (f32, f32, f32, f32),
    pub sidebar: (f32, f32, f32, f32),
    pub width: u32,
    pub height: u32,
}

/// The side bar's size in pixels (it does not scale with the phone).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bar {
    pub w: f32,
    pub h: f32,
    pub gap: f32,
}

impl Layout {
    /// The outline's extent (buttons included), in points, as drawn (turned when landscape).
    pub fn extent(o: &Outline, landscape: bool) -> (f32, f32) {
        let (w, h) = (o.body.w + 2.0 * o.key_depth, o.body.h);
        if landscape { (h, w) } else { (w, h) }
    }

    pub fn new(o: &Outline, landscape: bool, scale: f32, bar: Bar) -> Layout {
        let (ew, eh) = Self::extent(o, landscape);
        let (pw, ph) = (ew * scale, eh * scale);
        let height = ph.max(bar.h).ceil();
        let py = ((height - ph) / 2.0).floor();
        // portrait: x' = s*(x + depth); landscape turns the top to the left: x' = s*y, y' = s*(bw + depth - x)
        let xf = if landscape {
            Affine { a: 0.0, b: -scale, c: scale, d: 0.0, e: 0.0, f: py + scale * (o.body.w + o.key_depth) }
        } else {
            Affine { a: scale, b: 0.0, c: 0.0, d: scale, e: scale * o.key_depth, f: py }
        };
        let sx = pw + bar.gap;
        let sidebar = (sx, ((height - bar.h) / 2.0).floor(), bar.w, bar.h);
        Layout {
            outline: o.clone(),
            landscape,
            scale,
            xf,
            phone: (0.0, py, pw, ph),
            sidebar,
            width: (sx + bar.w).ceil() as u32,
            height: height as u32,
        }
    }

    /// The scale at which the whole window is `height` pixels tall.
    pub fn scale_for_height(o: &Outline, landscape: bool, height: f32) -> f32 {
        height / Self::extent(o, landscape).1
    }

    /// The scale at which the whole window is `width` pixels wide.
    pub fn scale_for_width(o: &Outline, landscape: bool, width: f32, bar: Bar) -> f32 {
        ((width - bar.gap - bar.w) / Self::extent(o, landscape).0).max(0.01)
    }

    /// The screen in window pixels, whole pixels (the video's swap chain), and its corner radius.
    pub fn screen_px(&self) -> (i32, i32, u32, u32, f32) {
        let s = &self.outline.screen;
        let (x, y, w, h) = self.xf.rect(s.x, s.y, s.w, s.h);
        let (x0, y0) = (x.round() as i32, y.round() as i32);
        let (x1, y1) = ((x + w).round() as i32, (y + h).round() as i32);
        (x0, y0, (x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32, s.r * self.scale)
    }

    /// Window pixels back to outline points.
    pub fn to_points(&self, x: f32, y: f32) -> (f32, f32) {
        let a = &self.xf;
        let det = a.a * a.d - a.b * a.c;
        let (x, y) = (x - a.e, y - a.f);
        ((a.d * x - a.c * y) / det, (-a.b * x + a.a * y) / det)
    }

    pub fn in_screen(&self, x: f32, y: f32) -> bool {
        let (px, py) = self.to_points(x, y);
        self.outline.screen.contains(px, py)
    }

    pub fn in_body(&self, x: f32, y: f32) -> bool {
        let (px, py) = self.to_points(x, y);
        self.outline.body.contains(px, py)
    }

    pub fn in_sidebar(&self, x: f32, y: f32) -> bool {
        let (sx, sy, sw, sh) = self.sidebar;
        x >= sx && y >= sy && x < sx + sw && y < sy + sh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: Bar = Bar { w: 44.0, h: 140.0, gap: 10.0 };

    #[test]
    fn ids_are_unique_and_names_too() {
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        for m in MODELS {
            assert!(names.insert(m.name), "{}", m.name);
            assert!(!m.ids.is_empty(), "{}", m.name);
            for id in m.ids {
                assert!(ids.insert(*id), "{id}");
                assert!(std::ptr::eq(find(id), m), "{id}");
            }
        }
    }

    #[test]
    fn the_owners_phone_and_names_and_fallback() {
        assert_eq!(find("iPhone14,8").name, "iPhone 14 Plus");
        assert_eq!(find(" iphone14,8 ").name, "iPhone 14 Plus");
        assert_eq!(find("iPhone 14 Plus").name, "iPhone 14 Plus");
        assert_eq!(find("IPHONE 15 PRO MAX").name, "iPhone 15 Pro Max");
        assert_eq!(find("iPhone15,2").screen_px(), (1179, 2556));
        assert_eq!(find("iPhone14,8").screen_px(), (1284, 2778));
        assert!(std::ptr::eq(find(""), &GENERIC));
        assert!(std::ptr::eq(find("iPad13,1"), &GENERIC));
        assert!(lookup("iPhone99,1").is_none());
    }

    #[test]
    fn every_outline_is_sane() {
        for m in MODELS.iter().chain([&GENERIC]) {
            let o = m.outline();
            let s = &o.screen;
            // the screen sits inside the body with a bezel all round
            assert!(s.x > 1.0 && s.y > 1.0 && s.right() < o.body.w - 1.0 && s.bottom() < o.body.h - 1.0, "{}", m.name);
            assert!(o.band > 0.0 && o.band < s.x, "{}", m.name);
            // a full-screen face's corners stay inside the body's
            assert!(o.body.r >= s.r, "{}", m.name);
            assert!(o.body.contains(s.x + s.r * 0.3, s.y + s.r * 0.3), "{}", m.name);
            // a body about 19.5:9 (or 16:9 for the classic ones)
            let aspect = o.body.h / o.body.w;
            assert!((1.7..2.2).contains(&aspect), "{} {aspect}", m.name);
            match o.cutout {
                CutoutShape::Notch(n) | CutoutShape::Island(n) => {
                    assert!(n.x > s.x && n.right() < s.right() && n.y >= s.y && n.bottom() < s.y + 60.0, "{}", m.name);
                }
                CutoutShape::Home { cx, cy, r } => {
                    assert!(cy - r > s.bottom() && cy + r < o.body.h && (cx - o.body.w / 2.0).abs() < 0.01, "{}", m.name);
                }
                CutoutShape::None => {}
            }
            for k in &o.keys {
                assert!(k.y > 0.0 && k.bottom() < o.body.h, "{}", m.name);
                assert!(k.x < 0.0 || k.right() > o.body.w, "{} key not on a side", m.name);
            }
        }
    }

    #[test]
    fn the_14_plus_bezel_is_true_to_size() {
        let m = find("iPhone14,8");
        let o = m.outline();
        let mm = o.screen.x / m.pt_per_mm();
        assert!((mm - 3.45).abs() < 0.1, "{mm}");
        assert_eq!(o.screen.r, 53.33);
    }

    #[test]
    fn layout_keeps_the_screen_aspect_portrait_and_landscape() {
        let m = find("iPhone14,8");
        let o = m.outline();
        for landscape in [false, true] {
            let s = Layout::scale_for_height(&o, landscape, 900.0);
            let l = Layout::new(&o, landscape, s, BAR);
            assert_eq!(l.height, 900);
            let (x, y, w, h, r) = l.screen_px();
            let want = if landscape { 926.0 / 428.0 } else { 428.0 / 926.0 };
            assert!(((w as f32 / h as f32) - want).abs() < 0.01, "{landscape} {w}x{h}");
            assert!(x >= 0 && y >= 0 && (x as u32 + w) as f32 <= l.phone.2 + 0.5);
            assert!((r - 53.33 * s).abs() < 1e-3);
            // the side bar is right of the phone and inside the window
            assert!(l.sidebar.0 >= l.phone.2 && l.sidebar.0 + l.sidebar.2 <= l.width as f32);
            // pixels map back to points
            let (cx, cy) = (x as f32 + w as f32 / 2.0, y as f32 + h as f32 / 2.0);
            assert!(l.in_screen(cx, cy) && l.in_body(cx, cy));
            let (px, py) = l.to_points(cx, cy);
            assert!((px - (o.screen.x + o.screen.w / 2.0)).abs() < 1.0 && (py - (o.screen.y + o.screen.h / 2.0)).abs() < 1.0);
            assert!(!l.in_screen(1.0, 1.0));
            assert!(l.in_sidebar(l.sidebar.0 + 2.0, l.sidebar.1 + 2.0));
        }
    }

    #[test]
    fn landscape_turns_the_top_to_the_left() {
        let o = find("iPhone15,2").outline();
        let l = Layout::new(&o, true, 1.0, BAR);
        let CutoutShape::Island(i) = o.cutout else { panic!() };
        let (ix, _, _, _) = l.xf.rect(i.x, i.y, i.w, i.h);
        let (sx, _, sw, _, _) = l.screen_px();
        assert!(ix < sx as f32 + sw as f32 * 0.2, "island at {ix}, screen {sx}+{sw}");
    }

    /// The screen takes the stream's aspect exactly, in both orientations, with the same bezels.
    #[test]
    fn outline_follows_the_stream_aspect() {
        let m = find("iPhone14,8");
        let base = m.outline();
        for (w, h) in [(888u32, 1920u32), (1920, 888), (1284, 2778), (1080, 2340)] {
            let o = m.outline_for(Some((w, h)));
            let want = w.max(h) as f32 / w.min(h) as f32;
            assert!((o.screen.h / o.screen.w - want).abs() < 1e-4, "{w}x{h}");
            assert_eq!(o.screen.w, base.screen.w);
            assert!((o.screen.x - base.screen.x).abs() < 1e-4 && (o.screen.y - base.screen.y).abs() < 1e-4);
            assert!(((o.body.h - o.screen.bottom()) - (base.body.h - base.screen.bottom())).abs() < 1e-3);
            for landscape in [false, true] {
                let l = Layout::new(&o, landscape, Layout::scale_for_height(&o, landscape, 1000.0), BAR);
                let (_, _, sw, sh, _) = l.screen_px();
                let got = sw.max(sh) as f32 / sw.min(sh) as f32;
                assert!((got - want).abs() < 0.005, "{w}x{h} {landscape}: {sw}x{sh}");
            }
        }
        // nonsense sizes keep the model's own screen
        assert_eq!(m.outline_for(Some((1000, 1000))), base);
        assert_eq!(m.outline_for(Some((0, 1920))), base);
        assert_eq!(m.outline_for(None), base);
    }

    #[test]
    fn the_14_plus_has_a_notch() {
        assert!(matches!(find("iPhone14,8").outline().cutout, CutoutShape::Notch(_)));
        assert!(matches!(find("iPhone 14 Plus").outline().cutout, CutoutShape::Notch(_)));
    }

    #[test]
    fn width_and_height_scales_agree() {
        let o = find("iPhone14,8").outline();
        let s = Layout::scale_for_height(&o, false, 800.0);
        let l = Layout::new(&o, false, s, BAR);
        let s2 = Layout::scale_for_width(&o, false, l.phone.2 + BAR.gap + BAR.w, BAR);
        assert!((s - s2).abs() < 1e-4);
    }

    #[test]
    fn rounded_rect_contains_respects_corners() {
        let r = RRect { x: 0.0, y: 0.0, w: 100.0, h: 200.0, r: 30.0 };
        assert!(r.contains(50.0, 100.0));
        assert!(!r.contains(1.0, 1.0));
        assert!(r.contains(30.0, 1.0));
        assert!(!r.contains(101.0, 50.0));
    }
}
