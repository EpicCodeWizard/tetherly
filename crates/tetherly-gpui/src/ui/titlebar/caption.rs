//! The caption glyphs (14 px svgs) drawn the way Chromium draws them.
//!
//! GPUI draws an svg as a mask rendered at twice the size and sampled down, then boosts it with
//! the text contrast curve, so the 1 unit strokes came out about a third heavier than Chromium's.
//! Here each glyph is Chromium's own coverage, captured at 100%, 125%, 150%, 175% and
//! 200%, painted as device pixel quads in the glyph colour; other scales use the exact stroke
//! coverage. The box origin is placed on the device pixel grid as Chromium places it (half pixels
//! round down and right), at the exact scale.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Glyph {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// css size of the svg
pub const BOX: f32 = 14.;

include!("caption_masks.rs");

fn captured(g: Glyph, scale: f32) -> Option<&'static [u8]> {
    let at = |s: f32| (scale - s).abs() < 1e-3;
    let set: [&'static [u8]; 4] = if at(1.) {
        [&MIN_100, &MAX_100, &RESTORE_100, &CLOSE_100]
    } else if at(1.25) {
        [&MIN_125, &MAX_125, &RESTORE_125, &CLOSE_125]
    } else if at(1.5) {
        [&MIN_150, &MAX_150, &RESTORE_150, &CLOSE_150]
    } else if at(1.75) {
        [&MIN_175, &MAX_175, &RESTORE_175, &CLOSE_175]
    } else if at(2.) {
        [&MIN_200, &MAX_200, &RESTORE_200, &CLOSE_200]
    } else {
        return None;
    };
    Some(match g {
        Glyph::Minimize => set[0],
        Glyph::Maximize => set[1],
        Glyph::Restore => set[2],
        Glyph::Close => set[3],
    })
}

/// device pixels per side of the glyph box: chromium snaps the box origin but keeps the exact
/// scale, so a 17.5 px box at 125% inks up to 18 pixels
fn side(scale: f32) -> usize {
    (BOX * scale - 1e-3).ceil().max(1.) as usize
}

// --- exact coverage for other scales (viewBox units, 0..10) ---

struct Seg {
    a: (f32, f32),
    b: (f32, f32),
    /// butt caps on the open ends; joins inside a path are round
    butt_a: bool,
    butt_b: bool,
}

fn seg(a: (f32, f32), b: (f32, f32)) -> Seg {
    Seg { a, b, butt_a: true, butt_b: true }
}

/// a rounded rect outline, as distance from its edge
struct RRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
}

fn rrect_dist(r: &RRect, px: f32, py: f32) -> f32 {
    let (hx, hy) = (r.w / 2., r.h / 2.);
    let qx = (px - (r.x + hx)).abs() - hx + r.r;
    let qy = (py - (r.y + hy)).abs() - hy + r.r;
    let outside = (qx.max(0.).powi(2) + qy.max(0.).powi(2)).sqrt();
    (outside + qx.max(qy).min(0.) - r.r).abs()
}

fn seg_dist(s: &Seg, px: f32, py: f32) -> f32 {
    let (dx, dy) = (s.b.0 - s.a.0, s.b.1 - s.a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0. { ((px - s.a.0) * dx + (py - s.a.1) * dy) / len2 } else { 0. };
    if (t < 0. && s.butt_a) || (t > 1. && s.butt_b) {
        return f32::INFINITY;
    }
    let t = t.clamp(0., 1.);
    let (cx, cy) = (s.a.0 + t * dx, s.a.1 + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// a quarter arc as short segments with round joins
fn arc(out: &mut Vec<Seg>, c: (f32, f32), r: f32, from_deg: f32) {
    let steps = 8;
    for i in 0..steps {
        let a0 = (from_deg + 90. * i as f32 / steps as f32).to_radians();
        let a1 = (from_deg + 90. * (i + 1) as f32 / steps as f32).to_radians();
        out.push(Seg {
            a: (c.0 + r * a0.cos(), c.1 + r * a0.sin()),
            b: (c.0 + r * a1.cos(), c.1 + r * a1.sin()),
            butt_a: false,
            butt_b: false,
        });
    }
}

fn shape(g: Glyph) -> (Vec<Seg>, Vec<RRect>) {
    match g {
        Glyph::Minimize => (vec![seg((1., 5.), (9., 5.))], vec![]),
        Glyph::Maximize => (vec![], vec![RRect { x: 1.5, y: 1.5, w: 7., h: 7., r: 1.5 }]),
        Glyph::Close => (vec![seg((1.5, 1.5), (8.5, 8.5)), seg((8.5, 1.5), (1.5, 8.5))], vec![]),
        Glyph::Restore => {
            // M3.5 3V2.2c0-.4.3-.7.7-.7h3.6c.4 0 .7.3.7.7v3.6c0 .4-.3.7-.7.7H7
            let mut s = vec![Seg { a: (3.5, 3.), b: (3.5, 2.2), butt_a: true, butt_b: false }];
            arc(&mut s, (4.2, 2.2), 0.7, 180.);
            s.push(Seg { a: (4.2, 1.5), b: (7.8, 1.5), butt_a: false, butt_b: false });
            arc(&mut s, (7.8, 2.2), 0.7, 270.);
            s.push(Seg { a: (8.5, 2.2), b: (8.5, 5.8), butt_a: false, butt_b: false });
            arc(&mut s, (7.8, 5.8), 0.7, 0.);
            s.push(Seg { a: (7.8, 6.5), b: (7., 6.5), butt_a: false, butt_b: true });
            (s, vec![RRect { x: 1.5, y: 3., w: 5.5, h: 5.5, r: 1.2 }])
        }
    }
}

fn computed(g: Glyph, scale: f32) -> Vec<u8> {
    let n = side(scale);
    let unit = BOX * scale / 10.;
    let (segs, rects) = shape(g);
    let ss = 8;
    let mut out = vec![0u8; n * n];
    for y in 0..n {
        for x in 0..n {
            let mut hit = 0;
            for sy in 0..ss {
                for sx in 0..ss {
                    let px = (x as f32 + (sx as f32 + 0.5) / ss as f32) / unit;
                    let py = (y as f32 + (sy as f32 + 0.5) / ss as f32) / unit;
                    let inside = segs.iter().any(|s| seg_dist(s, px, py) <= 0.5)
                        || rects.iter().any(|r| rrect_dist(r, px, py) <= 0.5);
                    hit += inside as u32;
                }
            }
            out[y * n + x] = ((hit * 255 + (ss * ss) / 2) / (ss * ss)) as u8;
        }
    }
    out
}

thread_local! {
    static COMPUTED: RefCell<HashMap<(Glyph, u32), Rc<Vec<u8>>>> = RefCell::new(HashMap::new());
}

fn with_mask<R>(g: Glyph, scale: f32, f: impl FnOnce(&[u8]) -> R) -> R {
    if let Some(m) = captured(g, scale) {
        return f(m);
    }
    let m = COMPUTED.with(|c| c.borrow_mut().entry((g, scale.to_bits())).or_insert_with(|| Rc::new(computed(g, scale))).clone());
    f(&m)
}

/// Chromium snaps a replaced element's box to device pixels, half pixels down and right.
fn snap(v: f32) -> f32 {
    (v + 0.5 + 1e-3).floor()
}

/// Paints `g` with its 14 px box at `origin` (css pixels, unsnapped) in `color`.
pub fn paint(origin: Point<Pixels>, g: Glyph, color: Hsla, window: &mut Window) {
    let scale = window.scale_factor();
    let n = side(scale);
    let ox = snap(f32::from(origin.x) * scale);
    let oy = snap(f32::from(origin.y) * scale);
    let px1 = 1. / scale;
    with_mask(g, scale, |m| {
        for y in 0..n {
            let row = &m[y * n..(y + 1) * n];
            let mut x = 0;
            while x < n {
                let a = row[x];
                let mut end = x + 1;
                while end < n && row[end] == a {
                    end += 1;
                }
                if a > 0 {
                    let b = Bounds::new(
                        point(px((ox + x as f32) * px1), px((oy + y as f32) * px1)),
                        size(px((end - x) as f32 * px1), px(px1)),
                    );
                    window.paint_quad(fill(b, color.opacity(a as f32 / 255.)));
                }
                x = end;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    // not a glob: gpui's own `test` attribute would replace the std one
    use super::{Glyph, captured, computed, side, snap};

    #[test]
    fn computed_close_to_captured() {
        // the fallback's stroke model against Chromium's captured coverage
        for g in [Glyph::Minimize, Glyph::Maximize, Glyph::Close, Glyph::Restore] {
            for s in [1.0f32, 1.25, 1.5, 1.75, 2.] {
                let a = captured(g, s).unwrap();
                let b = computed(g, s);
                let ink_a: u32 = a.iter().map(|v| *v as u32).sum();
                let ink_b: u32 = b.iter().map(|v| *v as u32).sum();
                let ratio = ink_b as f32 / ink_a as f32;
                assert!((0.8..1.25).contains(&ratio), "{g:?} at {s}: ink ratio {ratio}");
            }
        }
    }

    #[test]
    fn box_snaps_like_chromium() {
        assert_eq!(snap(22.5), 23.);
        assert_eq!(snap(22.49), 22.);
        assert_eq!(snap(14.999), 15.);
        assert_eq!(side(1.), 14);
        assert_eq!(side(1.25), 18);
        assert_eq!(side(1.5), 21);
        assert_eq!(side(1.75), 25);
    }
}
