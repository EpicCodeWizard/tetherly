//! The iOS 26 switch: a 63 x 28 track, a
//! 37 x 24 capsule knob that springs 22 px across in 0.24 s, green when on, 0.4 opacity when
//! disabled. Space and Enter toggle a focused switch.
//!
//! ```ignore
//! Switch::new("autostart", on).on_change(|on, window, cx| ...)
//! Switch::new("hn", live).scale(0.8)            // `.settings-modal .ui-switch { zoom: 0.8 }`
//! ```

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::motion::{self, ease, ms};
use crate::theme;

#[derive(IntoElement)]
pub struct Switch {
    id: ElementId,
    on: bool,
    disabled: bool,
    scale: f32,
    on_change: Option<Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>>,
}

impl Switch {
    pub fn new(id: impl Into<ElementId>, on: bool) -> Self {
        Switch { id: id.into(), on, disabled: false, scale: 1.0, on_change: None }
    }

    pub fn disabled(mut self, d: bool) -> Self {
        self.disabled = d;
        self
    }

    pub fn scale(mut self, s: f32) -> Self {
        self.scale = s;
        self
    }

    /// Gets the new state; takes `cx.listener(|this, on: &bool, window, cx| ..)`.
    pub fn on_change(mut self, f: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Box::new(f));
        self
    }
}

impl RenderOnce for Switch {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let k = self.scale;
        let knob_t = motion::toggle(window, cx, motion::child(&self.id, "knob"), self.on, ms(240), ease::spring);
        let fill_t = motion::toggle(window, cx, motion::child(&self.id, "fill"), self.on, ms(200), ease::css);
        let track = motion::lerp_color(ios.switch_off, ios.green, fill_t.clamp(0.0, 1.0));
        let ring = vec![theme::shadow(0., 0., 0., 2. * k, ios.grouped_cell), theme::shadow(0., 0., 0., 4. * k, ios.blue)];
        let on = self.on;
        let mut el = div()
            .id(self.id)
            .relative()
            .flex_shrink_0()
            .w(px(63. * k))
            .h(px(28. * k))
            .rounded(px(14. * k))
            .bg(track)
            .child(
                div()
                    .absolute()
                    .top(px(2. * k))
                    .left(px((2. + 22. * knob_t) * k))
                    .w(px(37. * k))
                    .h(px(24. * k))
                    .rounded(px(12. * k))
                    .bg(theme::hex(0xffffff))
                    .shadow(ios.knob_shadow.clone()),
            );
        if self.disabled {
            el = el.opacity(0.4);
        } else {
            el = el.tab_index(0).cursor_pointer().focus_visible(move |s| s.shadow(ring));
            if let Some(f) = self.on_change {
                el = el.on_click(move |_, w, cx| f(&!on, w, cx));
            }
        }
        el
    }
}
