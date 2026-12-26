//! SF Pro, the app's bundled faces, converted from woff2 to OpenType
//! because DirectWrite does not read woff2. Registered once before the first window.

use std::borrow::Cow;

use gpui_kit::{App, SharedString};

use crate::assets::Assets;

/// Body text, 13 to 17 px.
pub const TEXT: &str = "SF Pro Text";
/// Titles and large numbers (`.display`, `--ph-font-display`).
pub const DISPLAY: &str = "SF Pro Display";
/// Avatar initials.
pub const ROUNDED: &str = "SF Pro Rounded";
/// Code in details; a system font.
pub const MONO: &str = "Cascadia Mono";

pub fn family(name: &'static str) -> SharedString {
    SharedString::new_static(name)
}

pub fn register(cx: &mut App) {
    let faces: Vec<Cow<'static, [u8]>> = Assets::under("fonts/").map(|(_, b)| Cow::Borrowed(b)).collect();
    if let Err(e) = cx.text_system().add_fonts(faces) {
        eprintln!("fonts: {e}");
    }
}
