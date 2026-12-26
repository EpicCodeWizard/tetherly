//! Design tokens, light and dark:
//!
//! - [`AppColors`]: the app-wide colours
//! - [`IosColors`]: the iOS-style controls
//! - [`PhoneColors`]: the phone window
//! - [`PhotosColors`]: the photos window
//! - [`ScopeColors`] by [`Scope`]: each window's remap of the shared names (bg, fg, muted, ...)
//!
//! Sizes are CSS pixels taken as GPUI logical pixels. GPUI has no letter-spacing, so the CSS
//! `letter-spacing` values are not carried over; everything else is.
//!
//! The theme follows Windows' app mode (light or dark) and is swapped as a whole when it changes;
//! read it with [`theme`] and the current window's shared names with [`colors`].

use std::collections::HashMap;

use gpui_kit::{App, BoxShadow, Global, Hsla, Pixels, Rgba, Window, WindowAppearance, WindowId, point, px, rgb};

// ---- colour helpers ----

/// `#rrggbb`.
pub fn hex(v: u32) -> Hsla {
    rgb(v).into()
}

/// `rgba(r, g, b, a)` written as `#rrggbb` plus alpha.
pub fn hexa(v: u32, a: f32) -> Hsla {
    let mut c: Rgba = rgb(v);
    c.a = a;
    c.into()
}

pub const fn white() -> u32 {
    0xffffff
}

/// CSS `color-mix(in srgb, a p%, b)`, premultiplied as the spec says, so mixing with
/// `transparent` gives `a` at `p` alpha.
pub fn mix(a: Hsla, p: f32, b: Hsla) -> Hsla {
    let (a, b): (Rgba, Rgba) = (a.into(), b.into());
    let q = 1.0 - p;
    let alpha = a.a * p + b.a * q;
    if alpha <= 0.0 {
        return Hsla::transparent_black();
    }
    let ch = |x: f32, y: f32| (x * a.a * p + y * b.a * q) / alpha;
    Rgba { r: ch(a.r, b.r), g: ch(a.g, b.g), b: ch(a.b, b.b), a: alpha }.into()
}

pub fn transparent() -> Hsla {
    Hsla::transparent_black()
}

/// One CSS `box-shadow` layer.
pub fn shadow(x: f32, y: f32, blur: f32, spread: f32, color: Hsla) -> BoxShadow {
    BoxShadow { color, offset: point(px(x), px(y)), blur_radius: px(blur), spread_radius: px(spread), inset: false }
}

/// An `inset` layer (rims and rings drawn inside the box).
pub fn inset(x: f32, y: f32, blur: f32, spread: f32, color: Hsla) -> BoxShadow {
    BoxShadow { inset: true, ..shadow(x, y, blur, spread, color) }
}

/// `--ring`: `0 0 0 2px <gap>, 0 0 0 4px <focus>`, the focus ring every control shows.
pub fn ring(gap: Hsla, focus: Hsla) -> Vec<BoxShadow> {
    vec![shadow(0., 0., 0., 2., gap), shadow(0., 0., 0., 4., focus)]
}

// ---- metrics ----

pub mod metrics {
    use gpui_kit::{Pixels, px};

    pub const R_SM: Pixels = px(6.);
    pub const R_MD: Pixels = px(10.);
    pub const R_LG: Pixels = px(14.);
    pub const R_XL: Pixels = px(18.);
    /// `--titlebar-h` for main and the AV settings windows.
    pub const TITLEBAR_H: Pixels = px(44.);
    /// `--titlebar-h` inside Phone and Photos, Phone's own bar is 34.
    pub const TITLEBAR_H_IPHONE: Pixels = px(40.);
    pub const TITLEBAR_H_PHONE: Pixels = px(34.);
    /// `.tb-btn` width; Phone's are 48.
    pub const TB_BTN_W: Pixels = px(54.);
    pub const TB_BTN_W_PHONE: Pixels = px(48.);
    /// 13 px text on a 1.45 line.
    pub const BODY_SIZE: Pixels = px(13.);
    pub const BODY_LINE: f32 = 1.45;
    /// Phone and Photos `font: 14px/1.4`.
    pub const IPHONE_SIZE: Pixels = px(14.);
    pub const IPHONE_LINE: f32 = 1.4;
    /// AV windows `font: 17px/22px`.
    pub const AV_SIZE: Pixels = px(17.);
    pub const AV_LINE: Pixels = px(22.);
    /// `--ease-out: cubic-bezier(0.2, 0.7, 0.2, 1)` and the common durations.
    pub const EASE_OUT: (f32, f32, f32, f32) = (0.2, 0.7, 0.2, 1.0);
    pub const FAST_MS: u64 = 120;
}

// ---- palettes ----

/// The main window's colours; the modals and tooltips everywhere use the scope's share of them.
#[derive(Clone, Debug)]
pub struct AppColors {
    pub bg: Hsla,
    pub surface: Hsla,
    pub fg: Hsla,
    pub muted: Hsla,
    pub line: Hsla,
    pub line_strong: Hsla,
    pub hover: Hsla,
    pub tether: Hsla,
    pub tether_fill: Hsla,
    pub tether_fill_hover: Hsla,
    pub tether_ink: Hsla,
    pub on_fill: Hsla,
    pub bar: Hsla,
    pub on_fill_line: Hsla,
    pub chip: Hsla,
    pub chip_line: Hsla,
    pub chip_soft: Hsla,
    pub chip_ring: Hsla,
    pub tile: Hsla,
    pub tile_line: Hsla,
    pub tile_hover: Hsla,
    pub danger: Hsla,
    pub danger_hover: Hsla,
    pub live: Hsla,
    pub caution: Hsla,
    pub caution_ink: Hsla,
    pub caution_on: Hsla,
    pub caution_hover: Hsla,
    pub on_fill_hover: Hsla,
    pub on_fill_faint: Hsla,
    pub on_fill_soft: Hsla,
    pub live_ink: Hsla,
    pub red: Hsla,
    pub green_soft: Hsla,
    /// `.modal-scrim` background.
    pub scrim: Hsla,
    /// `.warn`: caution 12% over surface, its border caution at 50%.
    pub warn_bg: Hsla,
    pub warn_line: Hsla,
    /// `.tb-close:hover`.
    pub close_hover: Hsla,
    pub float_shadow: Vec<BoxShadow>,
}

impl AppColors {
    fn new(dark: bool) -> Self {
        let caution = hex(0xff9f0a);
        let (surface, live) = if dark { (hex(0x212429), hex(0x30d158)) } else { (hex(0xffffff), hex(0x34c759)) };
        AppColors {
            bg: if dark { hex(0x16181b) } else { hex(0xf2f4f7) },
            surface,
            fg: if dark { hex(0xeceff3) } else { hex(0x15181d) },
            muted: if dark { hex(0x9aa2ac) } else { hex(0x59606a) },
            line: if dark { hex(0x30343a) } else { hex(0xdde1e7) },
            line_strong: if dark { hex(0x454b53) } else { hex(0xc3c9d1) },
            hover: if dark { hex(0x2a2e34) } else { hex(0xe7eaef) },
            tether: hex(0x3a7bd5),
            tether_fill: if dark { hex(0x2c62ad) } else { hex(0x2f6bc2) },
            tether_fill_hover: if dark { hex(0x3069b8) } else { hex(0x295fae) },
            tether_ink: if dark { hex(0x7eaeec) } else { hex(0x2b64b8) },
            on_fill: hex(0xffffff),
            bar: if dark { hex(0x2a5fa8) } else { hex(0x2f6bc2) },
            on_fill_line: hexa(0xffffff, 0.6),
            chip: hex(0x1d4b8c),
            chip_line: hex(0x12346a),
            chip_soft: hex(0xc8d6ec),
            chip_ring: hex(0x9cc3f5),
            tile: if dark { hex(0x2a2e34) } else { hex(0xe6e9ee) },
            tile_line: if dark { hex(0x33383f) } else { hex(0xdadee5) },
            tile_hover: if dark { hex(0x31363d) } else { hex(0xdce0e6) },
            danger: hex(0xc42b1c),
            danger_hover: hex(0xa8251a),
            live,
            caution,
            caution_ink: if dark { hex(0xffb340) } else { hex(0x8a5200) },
            caution_on: hex(0x1a1205),
            caution_hover: hex(0xf29400),
            on_fill_hover: hexa(0xffffff, 0.16),
            on_fill_faint: hexa(0xffffff, 0.06),
            on_fill_soft: hex(0xdbe6f7),
            live_ink: if dark { hex(0x30d158) } else { hex(0x157a39) },
            red: if dark { hex(0xff6961) } else { hex(0xd70015) },
            green_soft: if dark { hexa(0x30d158, 0.18) } else { hexa(0x34c759, 0.16) },
            scrim: hexa(0x0a101c, 0.42),
            warn_bg: mix(caution, 0.12, surface),
            warn_line: mix(caution, 0.5, transparent()),
            close_hover: hex(0xc42b1c),
            float_shadow: if dark {
                vec![shadow(0., 8., 24., 0., hexa(0, 0.45)), shadow(0., 0., 0., 1., hex(0x30343a))]
            } else {
                vec![shadow(0., 8., 24., 0., hexa(0x152033, 0.16)), shadow(0., 1., 2., 0., hexa(0x152033, 0.12))]
            },
        }
    }
}

/// iOS 26 system colours for the shared controls and the AV windows.
#[derive(Clone, Debug)]
pub struct IosColors {
    pub blue: Hsla,
    pub green: Hsla,
    pub red: Hsla,
    pub orange: Hsla,
    pub switch_off: Hsla,
    pub label: Hsla,
    pub label2: Hsla,
    pub label3: Hsla,
    pub separator: Hsla,
    pub fill: Hsla,
    pub fill2: Hsla,
    pub fill3: Hsla,
    pub grouped_bg: Hsla,
    pub grouped_cell: Hsla,
    pub cell_pressed: Hsla,
    pub menu_bg: Hsla,
    pub menu_rim: Hsla,
    pub menu_hover: Hsla,
    pub menu_shadow: Vec<BoxShadow>,
    pub thumb_shadow: Vec<BoxShadow>,
    /// `--ios-hairline-color` at 1x; see [`hairline`] for other scales.
    pub hairline: Hsla,
    /// The switch knob's shadow (`.ui-switch-knob`).
    pub knob_shadow: Vec<BoxShadow>,
}

impl IosColors {
    fn new(dark: bool) -> Self {
        if dark {
            IosColors {
                blue: hex(0x0091ff),
                green: hex(0x30d158),
                red: hex(0xff4245),
                orange: hex(0xff9230),
                switch_off: hexa(0x787880, 0.36),
                label: hex(0xffffff),
                label2: hexa(0xebebf5, 0.6),
                label3: hexa(0xebebf5, 0.3),
                separator: hexa(0x545458, 0.65),
                fill: hexa(0x787880, 0.36),
                fill2: hexa(0x787880, 0.32),
                fill3: hexa(0x767680, 0.24),
                grouped_bg: hex(0x000000),
                grouped_cell: hex(0x1c1c1e),
                cell_pressed: hex(0x3a3a3c),
                menu_bg: hexa(0x2c2c2e, 0.97),
                menu_rim: hexa(0xffffff, 0.12),
                menu_hover: hexa(0xffffff, 0.14),
                menu_shadow: vec![shadow(0., 8., 24., 0., hexa(0, 0.5)), shadow(0., 1., 3., 0., hexa(0, 0.3))],
                thumb_shadow: vec![shadow(0., 0.5, 4., 0., hexa(0, 0.12)), shadow(0., 6., 13., 0., hexa(0, 0.12))],
                hairline: hexa(0x545458, 0.65),
                knob_shadow: vec![shadow(0., 3., 8., 0., hexa(0, 0.15)), shadow(0., 3., 1., 0., hexa(0, 0.06))],
            }
        } else {
            IosColors {
                blue: hex(0x0088ff),
                green: hex(0x34c759),
                red: hex(0xff383c),
                orange: hex(0xff8d28),
                switch_off: hexa(0x787880, 0.4),
                label: hex(0x000000),
                label2: hexa(0x3c3c43, 0.6),
                label3: hexa(0x3c3c43, 0.3),
                separator: hexa(0x3c3c43, 0.29),
                fill: hexa(0x787880, 0.2),
                fill2: hexa(0x787880, 0.16),
                fill3: hexa(0x767680, 0.12),
                grouped_bg: hex(0xf2f2f7),
                grouped_cell: hex(0xffffff),
                cell_pressed: hex(0xd1d1d6),
                menu_bg: hexa(0xfafafa, 0.97),
                menu_rim: hexa(0xffffff, 0.7),
                menu_hover: hexa(0x000000, 0.1),
                menu_shadow: vec![shadow(0., 8., 24., 0., hexa(0, 0.16)), shadow(0., 1., 3., 0., hexa(0, 0.08))],
                thumb_shadow: vec![shadow(0., 0.5, 4., 0., hexa(0, 0.12)), shadow(0., 6., 13., 0., hexa(0, 0.12))],
                hairline: hexa(0x3c3c43, 0.13),
                knob_shadow: vec![shadow(0., 3., 8., 0., hexa(0, 0.15)), shadow(0., 3., 1., 0., hexa(0, 0.06))],
            }
        }
    }
}

/// The iOS hairline at a display scale: 1 px at a third of the ink at 1x, 0.5 px from 2x, 0.34 px
/// in the separator colour from 3x.
pub fn hairline(scale: f32, ios: &IosColors, dark: bool) -> (Pixels, Hsla) {
    if scale >= 3.0 {
        (px(0.34), ios.separator)
    } else if scale >= 2.0 {
        (px(0.5), if dark { hexa(0x545458, 0.65) } else { hexa(0x3c3c43, 0.2) })
    } else {
        (px(1.0), ios.hairline)
    }
}

/// The Phone window: the iOS 26 Phone app.
#[derive(Clone, Debug)]
pub struct PhoneColors {
    pub bg: Hsla,
    pub grouped: Hsla,
    pub cell: Hsla,
    pub label: Hsla,
    pub label2: Hsla,
    pub label3: Hsla,
    pub sep: Hsla,
    pub fill: Hsla,
    pub hover: Hsla,
    pub blue: Hsla,
    pub red: Hsla,
    pub green: Hsla,
    pub key: Hsla,
    pub key_down: Hsla,
    pub key_shadow: Vec<BoxShadow>,
    pub del: Hsla,
    pub del_x: Hsla,
    pub info_bg: Hsla,
    pub search: Hsla,
    pub end: Hsla,
    pub glass: Hsla,
    pub glass_edge: Hsla,
    pub glass_shadow: Vec<BoxShadow>,
    pub tab_sel: Hsla,
    /// `--ph-avatar`: a vertical gradient, top then bottom.
    pub avatar: (Hsla, Hsla),
    pub bar: Hsla,
    /// The call screen, dark in both modes.
    pub call_bg: (Hsla, Hsla, Hsla),
    pub call_titlebar: Hsla,
}

impl PhoneColors {
    fn new(dark: bool) -> Self {
        let common_call = (hex(0x2f3238), hex(0x23252a), hex(0x121315));
        if dark {
            PhoneColors {
                bg: hex(0x000000),
                grouped: hex(0x000000),
                cell: hex(0x1c1c1e),
                label: hex(0xffffff),
                label2: hexa(0xebebf5, 0.6),
                label3: hexa(0xebebf5, 0.3),
                sep: hexa(0x545458, 0.6),
                fill: hexa(0x767680, 0.24),
                hover: hexa(0x767680, 0.16),
                blue: hex(0x0091ff),
                red: hex(0xff4245),
                green: hex(0x30d158),
                key: hex(0x2c2c2e),
                key_down: hex(0x636366),
                key_shadow: vec![inset(0., 0., 0., 0.5, hexa(0xffffff, 0.08))],
                del: hex(0x48484a),
                del_x: hex(0xffffff),
                info_bg: hex(0x1c1c1e),
                search: hexa(0x767680, 0.24),
                end: hex(0xd60a0b),
                glass: hexa(0x2c2c2e, 0.92),
                glass_edge: hexa(0xffffff, 0.1),
                glass_shadow: vec![shadow(0., 2., 8., 0., hexa(0, 0.5))],
                tab_sel: hexa(0xffffff, 0.11),
                avatar: (hex(0x8ea4cc), hex(0x626ca4)),
                bar: hexa(0x121214, 0.76),
                call_bg: common_call,
                call_titlebar: hex(0x2f3238),
            }
        } else {
            PhoneColors {
                bg: hex(0xffffff),
                grouped: hex(0xf2f2f7),
                cell: hex(0xffffff),
                label: hex(0x000000),
                label2: hexa(0x3c3c43, 0.6),
                label3: hexa(0x3c3c43, 0.3),
                sep: hexa(0x3c3c43, 0.24),
                fill: hexa(0x767680, 0.12),
                hover: hexa(0x767680, 0.08),
                blue: hex(0x0088ff),
                red: hex(0xff383c),
                green: hex(0x34c759),
                key: hex(0xf9f9f9),
                key_down: hex(0xdcdcdc),
                key_shadow: vec![shadow(0., 2., 10., 0., hexa(0, 0.07)), inset(0., 0., 0., 0.5, hexa(0, 0.03))],
                del: hex(0xe5e5e5),
                del_x: hex(0x000000),
                info_bg: hex(0xf3f3f3),
                search: hexa(0x767680, 0.14),
                end: hex(0xd60a0b),
                glass: hexa(0xffffff, 0.92),
                glass_edge: hexa(0x000000, 0.07),
                glass_shadow: vec![shadow(0., 2., 8., 0., hexa(0, 0.09))],
                tab_sel: hexa(0x000000, 0.065),
                avatar: (hex(0xa5bcdf), hex(0x7884bc)),
                bar: hexa(0xffffff, 0.95),
                call_bg: common_call,
                call_titlebar: hex(0x2f3238),
            }
        }
    }
}

/// The Photos window: the iOS 26 Photos app.
#[derive(Clone, Debug)]
pub struct PhotosColors {
    pub label: Hsla,
    pub label2: Hsla,
    pub label3: Hsla,
    pub sep: Hsla,
    pub blue: Hsla,
    pub yellow: Hsla,
    pub fill: Hsla,
    pub fill2: Hsla,
    pub fill3: Hsla,
    pub bg: Hsla,
    pub bg2: Hsla,
    pub sheet: Hsla,
    pub raised: Hsla,
    pub card: Hsla,
    pub cell: Hsla,
    pub glass: Hsla,
    pub glass_solid: Hsla,
    pub glass_rim: BoxShadow,
    pub glass_shadow: Vec<BoxShadow>,
    pub on: Hsla,
    /// `.ph-alert` panel.
    pub alert_bg: Hsla,
    /// Glass over the photo grid (`.over-photos .ph-head .ph-glass`), the same in both modes.
    pub smoked_glass: Hsla,
    pub smoked_rim: BoxShadow,
    pub smoked_on: Hsla,
    /// Menus over photos and the video player's menu.
    pub menu_glass: Hsla,
}

impl PhotosColors {
    fn new(dark: bool) -> Self {
        let smoked_glass = hexa(0x3c3c40, 0.72);
        let smoked_rim = inset(0., 0., 0., 0.5, hexa(0xffffff, 0.14));
        let smoked_on = hexa(0xffffff, 0.2);
        if dark {
            PhotosColors {
                label: hex(0xffffff),
                label2: hexa(0xebebf5, 0.6),
                label3: hexa(0xebebf5, 0.3),
                sep: hexa(0x545458, 0.6),
                blue: hex(0x0a84ff),
                yellow: hex(0xffd60a),
                fill: hexa(0x787880, 0.36),
                fill2: hexa(0x787880, 0.32),
                fill3: hexa(0x767680, 0.24),
                bg: hex(0x000000),
                bg2: hex(0x1c1c1e),
                sheet: hex(0x1c1c1e),
                raised: hex(0x2c2c2e),
                card: hex(0x2c2c2e),
                cell: hex(0x1c1c1e),
                glass: hexa(0x262628, 0.9),
                glass_solid: hexa(0x28282a, 0.9),
                glass_rim: inset(0., 0., 0., 0.5, hexa(0xffffff, 0.1)),
                glass_shadow: vec![shadow(0., 2., 8., 0., hexa(0, 0.45)), shadow(0., 0., 0., 0.5, hexa(0, 0.4))],
                on: hexa(0xffffff, 0.12),
                alert_bg: hexa(0x2c2c2e, 0.97),
                smoked_glass,
                smoked_rim,
                smoked_on,
                menu_glass: hexa(0x2c2c2e, 0.96),
            }
        } else {
            PhotosColors {
                label: hex(0x000000),
                label2: hexa(0x3c3c43, 0.6),
                label3: hexa(0x3c3c43, 0.3),
                sep: hexa(0x3c3c43, 0.29),
                blue: hex(0x007aff),
                yellow: hex(0xffcc00),
                fill: hexa(0x787880, 0.2),
                fill2: hexa(0x787880, 0.16),
                fill3: hexa(0x767680, 0.12),
                bg: hex(0xffffff),
                bg2: hex(0xf2f2f7),
                sheet: hex(0xffffff),
                raised: hex(0xffffff),
                card: hex(0xf2f2f7),
                cell: hex(0xe5e5ea),
                glass: hexa(0xffffff, 0.9),
                glass_solid: hexa(0xfafafc, 0.88),
                glass_rim: inset(0., 0., 0., 0.5, hexa(0, 0.06)),
                glass_shadow: vec![shadow(0., 2., 8., 0., hexa(0, 0.1)), shadow(0., 0., 0., 0.5, hexa(0, 0.07))],
                on: hexa(0x000000, 0.065),
                alert_bg: hexa(0xffffff, 0.97),
                smoked_glass,
                smoked_rim,
                smoked_on,
                menu_glass: hexa(0xfafafc, 0.96),
            }
        }
    }
}

// ---- scopes: each window's values for the shared names ----

/// Which remap of the shared names a window uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// main: the main window's colours.
    Main,
    /// camera-settings, mic-settings: the shared names mapped onto the iOS colours.
    Av,
    /// phone, photos: Apple's system values.
    IPhone,
}

/// The shared names every common control reads (`--bg`, `--surface`, `--fg`, ...).
#[derive(Clone, Debug)]
pub struct ScopeColors {
    pub bg: Hsla,
    pub surface: Hsla,
    pub fg: Hsla,
    pub muted: Hsla,
    pub line: Hsla,
    pub line_strong: Hsla,
    pub hover: Hsla,
    pub focus: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub red: Hsla,
    pub green: Hsla,
    pub caution: Hsla,
    pub danger: Hsla,
    pub danger_hover: Hsla,
    pub close_hover: Hsla,
    pub scrim: Hsla,
    pub float_shadow: Vec<BoxShadow>,
    /// base font size and line height for the window.
    pub font_size: Pixels,
    pub line_height: Pixels,
    pub titlebar_h: Pixels,
}

impl ScopeColors {
    fn main(a: &AppColors) -> Self {
        ScopeColors {
            bg: a.bg,
            surface: a.surface,
            fg: a.fg,
            muted: a.muted,
            line: a.line,
            line_strong: a.line_strong,
            hover: a.hover,
            focus: a.tether,
            accent: a.tether_fill,
            accent_hover: a.tether_fill_hover,
            red: a.red,
            green: a.live,
            caution: a.caution,
            danger: a.danger,
            danger_hover: a.danger_hover,
            close_hover: a.close_hover,
            scrim: a.scrim,
            float_shadow: a.float_shadow.clone(),
            font_size: metrics::BODY_SIZE,
            line_height: px(13. * metrics::BODY_LINE),
            titlebar_h: metrics::TITLEBAR_H,
        }
    }

    fn av(a: &AppColors, i: &IosColors) -> Self {
        ScopeColors {
            bg: i.grouped_bg,
            surface: i.grouped_cell,
            fg: i.label,
            muted: i.label2,
            line: i.separator,
            line_strong: i.label3,
            hover: i.fill3,
            focus: i.blue,
            accent: i.blue,
            accent_hover: mix(i.blue, 0.92, hex(0xffffff)),
            red: i.red,
            green: i.green,
            caution: i.orange,
            danger: a.danger,
            danger_hover: a.danger_hover,
            close_hover: a.close_hover,
            scrim: hexa(0, 0.2),
            float_shadow: i.menu_shadow.clone(),
            font_size: metrics::AV_SIZE,
            line_height: metrics::AV_LINE,
            titlebar_h: metrics::TITLEBAR_H,
        }
    }

    fn iphone(a: &AppColors, dark: bool) -> Self {
        ScopeColors {
            bg: if dark { hex(0x1c1c1e) } else { hex(0xf5f5f7) },
            surface: if dark { hex(0x2c2c2e) } else { hex(0xffffff) },
            fg: if dark { hex(0xf5f5f7) } else { hex(0x1d1d1f) },
            muted: if dark { hex(0x98989d) } else { hex(0x6e6e73) },
            line: if dark { hexa(0xffffff, 0.09) } else { hexa(0, 0.08) },
            line_strong: a.line_strong,
            hover: if dark { hexa(0xffffff, 0.09) } else { hexa(0, 0.08) },
            focus: hex(0x0a84ff),
            accent: hex(0x0a84ff),
            accent_hover: mix(hex(0x0a84ff), 0.92, hex(0xffffff)),
            red: if dark { hex(0xff453a) } else { hex(0xff3b30) },
            green: if dark { hex(0x30d158) } else { hex(0x34c759) },
            caution: a.caution,
            danger: a.danger,
            danger_hover: a.danger_hover,
            close_hover: hex(0xe81123),
            scrim: hexa(0, 0.2),
            float_shadow: a.float_shadow.clone(),
            font_size: metrics::IPHONE_SIZE,
            line_height: px(14. * metrics::IPHONE_LINE),
            titlebar_h: metrics::TITLEBAR_H_IPHONE,
        }
    }
}

// ---- the theme ----

pub struct Theme {
    pub dark: bool,
    pub app: AppColors,
    pub ios: IosColors,
    pub phone: PhoneColors,
    pub photos: PhotosColors,
    main: ScopeColors,
    av: ScopeColors,
    iphone: ScopeColors,
    windows: HashMap<WindowId, Scope>,
}

impl Global for Theme {}

impl Theme {
    pub fn new(dark: bool) -> Self {
        let app = AppColors::new(dark);
        let ios = IosColors::new(dark);
        Theme {
            dark,
            main: ScopeColors::main(&app),
            av: ScopeColors::av(&app, &ios),
            iphone: ScopeColors::iphone(&app, dark),
            phone: PhoneColors::new(dark),
            photos: PhotosColors::new(dark),
            app,
            ios,
            windows: HashMap::new(),
        }
    }

    pub fn scope(&self, s: Scope) -> &ScopeColors {
        match s {
            Scope::Main => &self.main,
            Scope::Av => &self.av,
            Scope::IPhone => &self.iphone,
        }
    }

    pub fn window_scope(&self, id: WindowId) -> Scope {
        self.windows.get(&id).copied().unwrap_or(Scope::Main)
    }
}

pub fn is_dark(a: WindowAppearance) -> bool {
    matches!(a, WindowAppearance::Dark | WindowAppearance::VibrantDark)
}

/// Screenshots in either look without touching Windows' app mode: `TETHERLY_GPUI_THEME=light|dark`.
fn pinned_dark() -> Option<bool> {
    match std::env::var("TETHERLY_GPUI_THEME").ok()?.as_str() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

/// Before the first window: the theme for Windows' current app mode.
pub fn init(cx: &mut App) {
    let dark = pinned_dark().unwrap_or_else(|| is_dark(cx.window_appearance()));
    cx.set_global(Theme::new(dark));
}

pub fn theme(cx: &App) -> &Theme {
    cx.global::<Theme>()
}

/// The window's shared names (its [`Scope`], set when the window manager built it).
pub fn colors<'a>(window: &Window, cx: &'a App) -> &'a ScopeColors {
    let t = theme(cx);
    t.scope(t.window_scope(window.window_handle().window_id()))
}

pub fn set_window_scope(id: WindowId, scope: Scope, cx: &mut App) {
    cx.global_mut::<Theme>().windows.insert(id, scope);
}

pub fn forget_window(id: WindowId, cx: &mut App) {
    cx.global_mut::<Theme>().windows.remove(&id);
}

/// Windows switched light and dark: a new theme, every window redrawn.
pub fn set_dark(dark: bool, cx: &mut App) {
    let dark = pinned_dark().unwrap_or(dark);
    if theme(cx).dark == dark {
        return;
    }
    let windows = std::mem::take(&mut cx.global_mut::<Theme>().windows);
    let mut t = Theme::new(dark);
    t.windows = windows;
    cx.set_global(t);
    cx.refresh_windows();
}

/// False when the user asked Windows for less motion: controls then jump instead of animating.
pub fn motion(cx: &App) -> bool {
    !cx.reduce_motion()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixing_with_transparent_keeps_the_colour_at_that_alpha() {
        let c = mix(hex(0xff9f0a), 0.5, transparent());
        let r: Rgba = c.into();
        assert!((r.a - 0.5).abs() < 1e-3);
        assert!((r.r - 1.0).abs() < 1e-2);
    }

    #[test]
    fn both_modes_build() {
        for dark in [false, true] {
            let t = Theme::new(dark);
            assert_ne!(t.scope(Scope::Main).bg, t.scope(Scope::Av).bg);
        }
    }
}
