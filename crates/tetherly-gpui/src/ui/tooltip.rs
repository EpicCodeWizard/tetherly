//! The styled tooltip: after 350 ms of hover, or at once for an
//! explicit info glyph; 260 max wide, 12/1.35 text on the surface with the float shadow. GPUI
//! places it by the pointer and keeps it inside the window.
//!
//! ```ignore
//! div().id("chip").tip(t("statusbar.links.tip"))       // any stateful element
//! div().id("info").tip_now(text)                        // `instant`
//! ```

use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::{fonts, theme};

/// Hover time before the tooltip shows.
pub const DELAY: Duration = Duration::from_millis(350);

pub struct TooltipView {
    text: SharedString,
    shown: std::time::Instant,
}

impl Render for TooltipView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fade = super::motion::since(window, cx, self.shown, super::motion::dur::pop());
        let c = theme::colors(window, cx);
        div()
            .opacity(fade)
            .max_w(px(260.))
            .px(px(10.))
            .py(px(6.))
            .rounded(px(8.))
            .font_family(fonts::TEXT)
            .text_size(px(12.))
            .line_height(px(12. * 1.35))
            .font_weight(FontWeight::NORMAL)
            .text_color(c.fg)
            .bg(c.surface)
            .border_1()
            .border_color(c.line)
            .shadow(c.float_shadow.clone())
            .child(self.text.clone())
    }
}

/// A tooltip builder for `.tooltip(...)`.
pub fn builder(text: SharedString) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_, cx| cx.new(|_| TooltipView { text: text.clone(), shown: std::time::Instant::now() }).into()
}

/// `.tip(text)` and `.tip_now(text)` on any stateful element. An empty text shows nothing.
pub trait Tip: StatefulInteractiveElement + Sized {
    fn tip(self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        if text.is_empty() {
            return self;
        }
        self.tooltip(builder(text)).tooltip_show_delay(DELAY)
    }

    fn tip_now(self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        if text.is_empty() {
            return self;
        }
        self.tooltip(builder(text)).tooltip_show_delay(Duration::ZERO)
    }
}

impl<T: StatefulInteractiveElement + Sized> Tip for T {}

/// The function form, for code that reads better with it: `tip(div().id("x"), text)`.
pub fn tip<E: Tip>(el: E, text: impl Into<SharedString>) -> E {
    el.tip(text)
}
