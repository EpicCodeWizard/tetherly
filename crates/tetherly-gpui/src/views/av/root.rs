//! A settings window's content: the title bar with the mark
//! and title, then the preview and the settings side by side (1.15fr / at least 320 px), or one
//! scrolling column under 720 px wide.

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::AvKind;
use super::pc::PcState;
use super::preview::PreviewPane;
use super::settings::SettingsPane;
use crate::theme;
use crate::ui::spaced::st;
use crate::ui::TitleBar;
use crate::ui::css::{self, text_mode};

const NARROW: f32 = 720.;

pub struct AvWindow {
    kind: AvKind,
    preview: Entity<PreviewPane>,
    settings: Entity<SettingsPane>,
    narrow: bool,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

/// `@media (max-width: 720px)`: 720 itself is one column
fn is_narrow(window: &Window) -> bool {
    f32::from(window.viewport_size().width) <= NARROW
}

impl AvWindow {
    pub fn build(kind: AvKind, window: &mut Window, cx: &mut App) -> AnyView {
        cx.new(|cx| AvWindow::new(kind, window, cx)).into()
    }

    fn new(kind: AvKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let narrow = is_narrow(window);
        let pc = cx.new(|cx| PcState::new(kind, cx));
        let preview = cx.new(|cx| PreviewPane::new(kind, pc.clone(), narrow, window, cx));
        let settings = cx.new(|cx| SettingsPane::new(kind, pc, narrow, window, cx));
        let subs = vec![cx.observe_window_bounds(window, |this: &mut Self, window, cx| {
            let n = is_narrow(window);
            let changed = n != this.narrow;
            this.narrow = n;
            // the waveform's height follows the window's
            this.preview.update(cx, |p, cx| p.set_narrow(n, cx));
            if changed {
                this.settings.update(cx, |s, cx| s.set_narrow(n, cx));
                cx.notify();
            }
        })];
        AvWindow { kind, preview, settings, narrow, scroll: ScrollHandle::new(), _subs: subs }
    }
}

impl Render for AvWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let title = self.kind.title();
        let bar = TitleBar::new(window, cx)
            .bg(ios.grouped_bg)
            .child(img("images/logo.svg").size(px(18.)).flex_shrink_0().rounded(px(4.)))
            // .av-title: 15 px semibold, -0.01em, on the root's 22 px line
            .child(div().min_w_0().overflow_hidden().child(st(title, 15., 22., -0.15).semibold().nowrap()));
        let body = if self.narrow {
            // one grid column: auto rows share the free height equally, as flex grow does; the
            // classic scrollbar takes its gutter only while the column overflows
            let over = css::overflows(&self.scroll, window);
            let split = div()
                .id("av-split")
                .track_scroll(&self.scroll)
                .size_full()
                .when(over, |d| d.pr(px(css::GUTTER)))
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .bg(ios.grouped_bg)
                // a hair more for the first row: chromium rounds a half free pixel up, layout down
                .child(div().flex_grow(1.00002).flex_shrink_0().child(self.preview.clone()))
                .child(div().flex_grow(1.).flex_shrink_0().child(self.settings.clone()));
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(split)
                .child(css::overflow_watch(&self.scroll, over))
                .when(over, |d| d.child(css::scrollbar(&self.scroll, ios.label3)))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_row()
                .bg(ios.grouped_bg)
                .child(div().flex_basis(px(0.)).flex_grow(1.15).flex_shrink(1.).min_w_0().h_full().child(self.preview.clone()))
                .child(div().flex_basis(px(0.)).flex_grow(1.).flex_shrink(1.).min_w(px(320.)).h_full().child(self.settings.clone()))
                .into_any_element()
        };
        // all of these windows' text is drawn with cleartype: every pane is an opaque scroller
        let scale_id = ElementId::Name(SharedString::from(format!("av-root-{}", window.scale_factor())));
        text_mode(TextRenderingMode::Subpixel, div().id(scale_id).size_full().flex().flex_col().bg(ios.grouped_bg).overflow_hidden().child(bar).child(body))
    }
}
