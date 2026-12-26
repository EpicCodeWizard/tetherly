//! A label that reads bottom to top (vertical text turned 180 degrees). GPUI draws text level only, so the label is an svg image of
//! the text turned a quarter, measured with GPUI's own shaping so the box fits it.

use std::sync::Arc;

use gpui_kit::*;

use crate::fonts;

/// The label image and its size in px.
pub fn vertical_label(text: &SharedString, size: f32, color: Hsla, window: &Window) -> (Arc<Image>, Size<Pixels>) {
    let font = Font { weight: FontWeight::SEMIBOLD, ..gpui_kit::font(fonts::TEXT) };
    let run = TextRun { len: text.len(), font, color, background_color: None, underline: None, strikethrough: None };
    let line = window.text_system().shape_line(text.clone(), px(size), &[run], None);
    let len = (line.width.as_f32() + 2.).ceil();
    let thick = (size * 1.35).ceil();
    let rgba: Rgba = color.into();
    let hex = format!("#{:02x}{:02x}{:02x}", (rgba.r * 255.).round() as u8, (rgba.g * 255.).round() as u8, (rgba.b * 255.).round() as u8);
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    // the baseline sits a descent in from the right edge once turned
    let base = thick - size * 0.28;
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{thick}" height="{len}" viewBox="0 0 {thick} {len}"><text transform="translate({base} {y}) rotate(-90)" font-family="{family}, Segoe UI, sans-serif" font-weight="600" font-size="{size}" fill="{hex}" fill-opacity="{a}">{escaped}</text></svg>"#,
        y = len - 1.,
        family = fonts::TEXT,
        a = rgba.a,
    );
    (Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())), size2(px(thick), px(len)))
}

fn size2(w: Pixels, h: Pixels) -> Size<Pixels> {
    Size { width: w, height: h }
}
