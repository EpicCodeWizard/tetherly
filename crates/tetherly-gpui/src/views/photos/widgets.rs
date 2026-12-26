//! Photos' own pieces: plain glass (a semi-opaque tint, a hairline
//! rim and a small drop, no blur), the glass circle and capsule, the glass menu, the spinner and
//! the progress ring, and the glyphs Framework7 lacks.

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::fonts;
use crate::i18n::t;
use crate::theme::{self, PhotosColors};
use crate::ui::Icon;

/// The glass the header's controls use: smoked over the photo grid.
#[derive(Clone)]
pub struct Glass {
    pub bg: Hsla,
    pub shadow: Vec<BoxShadow>,
    pub on: Hsla,
    pub fg: Hsla,
    /// a see-through tint: chromium keeps its drop shadow outside the box, gpui would darken the
    /// inside, so the drop (this alpha) is drawn as rings around it instead ([`halo`])
    pub halo: Option<f32>,
}

impl Glass {
    /// `.ph-glass` (`solid`: the solid tint, else `--ph-glass` for bars, menus, toasts, jobs).
    pub fn plain(p: &PhotosColors, solid: bool) -> Glass {
        let mut shadow = vec![p.glass_rim.clone()];
        shadow.extend(p.glass_shadow.iter().cloned());
        Glass { bg: if solid { p.glass_solid } else { p.glass }, shadow, on: p.on, fg: p.label, halo: None }
    }

    /// `.over-photos .ph-head .ph-glass`.
    pub fn smoked(p: &PhotosColors) -> Glass {
        Glass {
            bg: p.smoked_glass,
            shadow: vec![p.smoked_rim.clone(), theme::shadow(0., 2., 8., 0., theme::hexa(0, 0.18))],
            on: p.smoked_on,
            fg: theme::hex(0xffffff),
            halo: Some(0.18),
        }
    }

    /// Menus over photos and the player's menu: nearly opaque, a softer drop.
    pub fn menu(p: &PhotosColors, dark: bool) -> Glass {
        let rim = if dark { theme::inset(0., 0., 0., 0.5, theme::hexa(0xffffff, 0.1)) } else { theme::inset(0., 0., 0., 0.5, theme::hexa(0, 0.06)) };
        Glass { bg: p.menu_glass, shadow: vec![rim, theme::shadow(0., 6., 18., 0., theme::hexa(0, 0.2))], on: p.on, fg: p.label, halo: None }
    }

    pub fn apply<E: Styled>(&self, e: E) -> E {
        let shadow = if self.halo.is_some() { self.shadow[..1].to_vec() } else { self.shadow.clone() };
        e.bg(self.bg).shadow(shadow).text_color(self.fg)
    }
}

/// `0 2px 8px` at `a` outside a box of corner `r`, as three faint rings, a pixel deeper below (the parent
/// is the box; nothing paints inside it).
pub fn halo(a: f32, r: f32) -> impl IntoElement {
    let ring = |out: f32, w: f32, k: f32| {
        div()
            .absolute()
            .left(px(-out))
            .right(px(-out))
            .top(px(-out))
            .bottom(px(-out - 1.))
            .rounded(px(r + out))
            .border(px(w))
            .border_color(theme::hexa(0, a * k))
    };
    div().absolute().inset_0().child(ring(1., 1., 0.45)).child(ring(3., 2., 0.25)).child(ring(6., 3., 0.1))
}

/// `.ph-circle`: a 44 round glass button with a glyph (36 small, 48 in the viewer's tools).
pub fn circle(id: impl Into<ElementId>, size: f32, g: &Glass, icon: Icon, icon_size: f32) -> Stateful<Div> {
    let fg = g.fg;
    g.apply(
        div()
            .id(id)
            .size(px(size))
            .flex_shrink_0()
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .active(|s| s.opacity(0.82))
            // over the grid: a press here must not reach the cell below
            .block_mouse_except_scroll()
            .when_some(g.halo, |d, a| d.child(halo(a, size / 2.)))
            .child(icon.el(px(icon_size), fg)),
    )
}

/// `.ph-capsule`: 44 high glass with a label (Select, Cancel); `on` is the blue fill.
pub fn capsule(id: impl Into<ElementId>, g: &Glass, label: SharedString, on: Option<Hsla>) -> Stateful<Div> {
    let mut d = div()
        .id(id)
        .h(px(44.))
        .px(px(18.))
        .flex_shrink_0()
        .rounded(px(22.))
        .flex()
        .items_center()
        .active(|s| s.opacity(0.82))
        .block_mouse_except_scroll()
        .child(super::text::line(17., 22., FontWeight::MEDIUM, -0.2, label));
    d = match on {
        Some(blue) => d.bg(blue).text_color(theme::hex(0xffffff)).shadow(g.shadow[1..].to_vec()),
        None => g.apply(d).when_some(g.halo, |d, a| d.child(halo(a, 22.))),
    };
    d
}

/// A menu row (`.ph-menu button`): 44 high, 8 in from the sides, the glyph on the trailing edge.
/// `check`: a checkbox row (`Some(on)`), with its check column instead of the 40 indent.
pub fn menu_row(
    id: impl Into<ElementId>,
    label: SharedString,
    trailing: Option<Icon>,
    check: Option<bool>,
    disabled: bool,
    g: &Glass,
) -> Stateful<Div> {
    let fg = g.fg;
    let on = g.on;
    div()
        .id(id)
        .min_h(px(44.))
        .mx(px(8.))
        .pr(px(18.))
        .pl(px(if check.is_some() { 12. } else { 40. }))
        .rounded(px(14.))
        .flex()
        .items_center()
        .gap(px(10.))
        .text_color(fg)
        .when(disabled, |d| d.opacity(0.35))
        .when(!disabled, |d| d.hover(move |s| s.bg(on)))
        .when_some(check, |d, c| {
            d.child(div().w(px(18.)).flex().justify_center().when(c, |d| d.child(Icon::Checkmark.el(px(15.), fg))))
        })
        .child(div().flex_1().child(super::text::line(17., 22., FontWeight::NORMAL, -0.2, label)))
        .when_some(trailing, |d, i| d.child(i.el(px(17.), fg)))
}

/// `.ph-menu hr`.
pub fn menu_sep(p: &PhotosColors) -> Div {
    // chromium lays out and draws a 0.33 px border a whole device pixel tall
    div().h(px(1.)).mx(px(26.)).my(px(6.)).bg(p.sep)
}

/// The glass panel of a menu (`.ph-menu`): 250 wide, 26 radius, 8 above and below.
pub fn menu_panel(g: &Glass, fade: f32) -> Div {
    g.apply(div().w(px(250.)).py(px(8.)).rounded(px(26.)).flex().flex_col().opacity(fade).block_mouse_except_scroll())
}

// ---- spinner and ring ----

fn arc_points(c: Point<Pixels>, r: f32, from_deg: f32, sweep_deg: f32) -> Vec<Point<Pixels>> {
    let n = ((sweep_deg.abs() / 360.0) * 48.0).ceil().max(2.0) as usize;
    (0..=n)
        .map(|i| {
            let a = (from_deg + sweep_deg * i as f32 / n as f32).to_radians();
            point(c.x + px(r * a.cos()), c.y + px(r * a.sin()))
        })
        .collect()
}

fn stroke(window: &mut Window, pts: &[Point<Pixels>], width: f32, color: Hsla) {
    let mut b = PathBuilder::stroke(px(width));
    b.add_polygon(pts, false);
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

/// The spinner: a faint ring and a quarter arc, turning continuously (setup's shared spinner,
/// in this window's look).
pub fn spinner(_id: impl Into<ElementId>, size: f32, color: Hsla) -> impl IntoElement {
    crate::views::setup::spinner(px(size), crate::views::setup::SpinStyle::photos(size, color))
}

/// The progress ring: a faint circle and an arc from the top, clockwise, for `value` 0 to 1.
pub fn ring(value: f32, size: f32, color: Hsla) -> impl IntoElement {
    let v = value.clamp(0.0, 1.0);
    canvas(
        |_, _, _| {},
        move |b, _, window, _| {
            let s = size / 20.0;
            let c = b.center();
            let r = 7.5 * s;
            stroke(window, &arc_points(c, r, 0.0, 360.0), 2.2 * s, color.opacity(0.22));
            if v > 0.0 {
                stroke(window, &arc_points(c, r, -90.0, 360.0 * v), 2.2 * s, color);
            }
        },
    )
    .size(px(size))
    .flex_shrink_0()
}

// ---- glyphs Framework7 has no match for ----

/// The Live Photo glyph (a dot, a ring and a dotted outer ring).
pub fn live_icon(size: f32, color: Hsla) -> Svg {
    svg().path("icons/photos/live.svg").size(px(size)).flex_shrink_0().text_color(color)
}

/// The RAW tag: a rounded outline with the letters.
pub fn raw_icon(size: f32, color: Hsla) -> Div {
    let s = size / 20.0;
    div().size(px(size)).flex_shrink_0().flex().items_center().justify_center().child(
        div()
            .w(px(15. * s))
            .h(px(10. * s))
            .rounded(px(2.5 * s))
            .border(px(1.5 * s))
            .border_color(color)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(5.4 * s))
            .line_height(px(6. * s))
            .font_weight(FontWeight::BOLD)
            .text_color(color)
            .child(t("photos.rawBadge")),
    )
}

/// A dark text shadow under white badges (`text-shadow: 0 0 6px`): a soft strip behind the row.
pub fn badge_shade() -> Background {
    linear_gradient(0., linear_color_stop(theme::hexa(0, 0.32), 0.0), linear_color_stop(theme::hexa(0, 0.0), 1.0))
}

/// Tabular figures (`font-variant-numeric: tabular-nums`).
pub fn tnum() -> FontFeatures {
    FontFeatures::new(FontFeatureTag::new(*b"tnum").map(|t| (t, 1)))
}

/// Runs `f` on the view once the current update is done (work an item builder must not start).
pub fn later<T: 'static>(cx: &mut Context<T>, f: impl FnOnce(&mut T, &mut Context<T>) + 'static) {
    let e = cx.weak_entity();
    cx.defer(move |cx| {
        let _ = e.update(cx, f);
    });
}

/// A wheel notch scrolls chromium 100 px (three lines); gpui scrolls three of the scroller's
/// line heights, so scrollers take this one.
pub const WHEEL_LINE: f32 = 100. / 3.;

/// A thin scrollbar: a 10 px gutter once the box overflows.
pub const THIN: f32 = 10.;

/// Chromium's thin scrollbar over the gutter (`scrollbar-color: rgba(128,128,128,.45)`): a 6 px
/// pill on a track 12 px in from each end, at least 11 long, and two small arrows. Lay it over
/// the box's parent; it fills the right 10 px.
pub fn thin_scrollbar(h: &ScrollHandle) -> Div {
    let ink = theme::hexa(0x808080, 0.45);
    let h = h.clone();
    div().absolute().top_0().right_0().w(px(THIN)).h_full().child(
        canvas(
            |_, _, _| (),
            move |b, _, window, _| {
                let (x, y) = (f32::from(b.origin.x), f32::from(b.origin.y));
                let view = f32::from(b.size.height);
                let tri = |pts: [(f32, f32); 3], window: &mut Window| {
                    let mut pb = PathBuilder::fill();
                    pb.add_polygon(&pts.map(|(a, c)| point(px(a), px(c))), true);
                    if let Ok(path) = pb.build() {
                        window.paint_path(path, ink);
                    }
                };
                tri([(x + 2., y + 7.), (x + 8., y + 7.), (x + 5., y + 2.5)], window);
                tri([(x + 2., y + view - 7.), (x + 8., y + view - 7.), (x + 5., y + view - 2.5)], window);
                let max = f32::from(h.max_offset().y);
                let content = view + max;
                if content <= 0. || max <= 0. {
                    return;
                }
                let track = (view - 24.).max(0.);
                let len = (track * (view / content)).round().max(11.).min(track);
                let off = (-f32::from(h.offset().y)).clamp(0., max);
                let top = 12. + ((track - len) * (off / max)).round();
                let r = Bounds { origin: point(px(x + 2.), px(y + top)), size: size(px(6.), px(len)) };
                window.paint_quad(fill(r, ink).corner_radii(px(3.)));
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full(),
    )
}

pub fn display() -> SharedString {
    fonts::family(fonts::DISPLAY)
}
