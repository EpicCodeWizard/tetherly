//! Dialogs over a window: the main window's and the AV windows' looks.
//!
//! - [`ModalLook::App`]: the main window's dialogs. 440 wide (or `width`), 20/20/16 padding,
//!   14 radius on the surface with the float shadow, a 17 px 600 title, muted body, actions on
//!   the right with 8 between them, over a dark blue scrim.
//! - [`ModalLook::Alert`]: the iOS 26 alert of the settings windows: 300 wide, 34 radius, centred
//!   text and capsule buttons side by side, over a light scrim.
//!
//! The modal draws above everything in its window and takes the pointer; Escape and a press on
//! the scrim call `on_close` (unless `persistent`), Enter calls `on_enter` when it has one. It
//! fades in (0.14 s, none with reduce motion). The owner shows it by rendering it, usually as the
//! last child of its root:
//!
//! ```ignore
//! .when(self.confirm, |d| d.child(
//!     Modal::new("repair", &self.modal_focus)
//!         .title(t("main.repairDialog.title"))
//!         .body(t("main.repairDialog.body"))
//!         .action(Button::new("cancel", t("common.cancel")).on_click(...))
//!         .action(Button::new("go", t("main.repairDialog.confirm")).look(Look::ModalDanger))
//!         .on_close(cx.listener(|this, _, _, cx| { this.confirm = false; cx.notify() })),
//! ))
//! ```
//! Give the modal a focus handle the owner keeps and focus it when opening
//! (`window.focus(&handle)`), so Escape reaches it and Tab moves inside it first. Tab and
//! Shift+Tab then cycle through the dialog's own controls.

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::motion::{self, ms};
use crate::{fonts, theme};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalLook {
    App,
    Alert,
}

type CloseFn = Box<dyn Fn(&(), &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct Modal {
    id: ElementId,
    focus: FocusHandle,
    look: ModalLook,
    width: Option<Pixels>,
    max_height_inset: Option<Pixels>,
    title: Option<SharedString>,
    body: Option<SharedString>,
    centered: bool,
    persistent: bool,
    children: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    actions_fill: bool,
    scroll: Option<ScrollHandle>,
    on_close: Option<CloseFn>,
    on_enter: Option<CloseFn>,
}

impl Modal {
    pub fn new(id: impl Into<ElementId>, focus: &FocusHandle) -> Self {
        Modal {
            id: id.into(),
            focus: focus.clone(),
            look: ModalLook::App,
            width: None,
            max_height_inset: None,
            title: None,
            body: None,
            centered: false,
            persistent: false,
            children: Vec::new(),
            actions: Vec::new(),
            actions_fill: false,
            scroll: None,
            on_close: None,
            on_enter: None,
        }
    }

    pub fn look(mut self, look: ModalLook) -> Self {
        self.look = look;
        self
    }

    /// Wider or narrower than 440 (`.modal-bt` 520, `.hn-modal` 380, `.settings-modal` 760).
    pub fn width(mut self, w: Pixels) -> Self {
        self.width = Some(w);
        self
    }

    /// Scrolls inside when taller than the window less this (`.settings-modal`: 48).
    pub fn max_height_inset(mut self, inset: Pixels) -> Self {
        self.max_height_inset = Some(inset);
        self
    }

    /// With [`Modal::max_height_inset`]: the handle that drives the drawn scrollbar (chromium's
    /// classic one, 15 px gutter, a 9 px pill and two arrows, in the strong line colour).
    pub fn scroll_handle(mut self, h: &ScrollHandle) -> Self {
        self.scroll = Some(h.clone());
        self
    }

    pub fn title(mut self, t: impl Into<SharedString>) -> Self {
        self.title = Some(t.into());
        self
    }

    pub fn body(mut self, b: impl Into<SharedString>) -> Self {
        self.body = Some(b.into());
        self
    }

    /// Centre the title and body (`.hn-center`).
    pub fn centered(mut self) -> Self {
        self.centered = true;
        self
    }

    /// No close on Escape or the scrim (`AppleServiceModal`, a running removal).
    pub fn persistent(mut self, p: bool) -> Self {
        self.persistent = p;
        self
    }

    pub fn action(mut self, a: impl IntoElement) -> Self {
        self.actions.push(a.into_any_element());
        self
    }

    /// The actions share the row equally (the alert's buttons, `.hn-done`).
    pub fn actions_fill(mut self) -> Self {
        self.actions_fill = true;
        self
    }

    pub fn on_close(mut self, f: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Box::new(f));
        self
    }

    /// Enter anywhere in the dialog: its default action (a dialog with one OK).
    pub fn on_enter(mut self, f: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_enter = Some(Box::new(f));
        self
    }
}

impl ParentElement for Modal {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Modal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = theme::theme(cx);
        let c = theme::colors(window, cx).clone();
        let ios = t.ios.clone();
        let alert = self.look == ModalLook::Alert;
        let vp = window.viewport_size();
        // fades in from its first frame (a toggle would start at its target)
        let fade = motion::appear(window, cx, motion::child(&self.id, "in"), if alert { ms(140) } else { motion::dur::modal() });
        let on_close = std::rc::Rc::new(self.on_close);
        let persistent = self.persistent;

        let (width, pad, radius, bg, shadows) = if alert {
            let mut s = ios.menu_shadow.clone();
            s.push(theme::inset(0., 0., 0., 0.5, ios.menu_rim));
            (self.width.unwrap_or(px(300.)), (px(22.), px(16.), px(16.)), px(34.), ios.menu_bg, s)
        } else {
            (self.width.unwrap_or(px(440.)), (px(20.), px(20.), px(16.)), theme::metrics::R_LG, c.surface, c.float_shadow.clone())
        };
        let side = if alert { px(20.) } else { px(24.) };
        let width = width.min(vp.width - side * 2.);
        let max_h = self.max_height_inset.map(|i| vp.height - i);
        let centered = self.centered || alert;

        let scroll = self.scroll.filter(|_| max_h.is_some() && !alert);
        let gutter = scroll.as_ref().is_some_and(|h| super::css::overflows(h, window));
        let sb = px(if gutter { super::css::GUTTER } else { 0. });

        let mut body = div()
            .id(motion::child(&self.id, "body"))
            .w_full()
            .when_some(max_h, |d, h| d.max_h(h).overflow_y_scroll())
            .when_some(scroll.as_ref(), |d, h| d.track_scroll(h))
            .pt(pad.0)
            .pl(pad.1)
            .pr(pad.1 + sb)
            .pb(pad.2)
            .when(centered, |d| d.text_center());
        if let Some(title) = self.title {
            body = body.child(if alert {
                div().mx(px(8.)).mb(px(6.)).text_size(px(17.)).line_height(px(22.)).font_weight(FontWeight::SEMIBOLD).child(title)
            } else {
                super::css::line(17., 17. * 1.45, title).mb(px(8.)).font_family(fonts::DISPLAY).font_weight(FontWeight::SEMIBOLD)
            });
        }
        if let Some(text) = self.body {
            body = body.child(if alert {
                div().mx(px(8.)).text_size(px(15.)).line_height(px(20.)).text_color(ios.label).child(text)
            } else {
                // the panel's width is known here: break the lines as chromium does
                super::css::para(window, 13., 13. * 1.45, FontWeight::NORMAL, text, f32::from(width) - 40. - f32::from(sb)).text_color(c.muted).when(centered, |d| d.items_center())
            });
        }
        body = body.children(self.children);
        if !self.actions.is_empty() {
            let fill = self.actions_fill || alert;
            body = body.child(
                div()
                    .flex()
                    .when(!fill, |d| d.justify_end())
                    .gap(px(if alert { 10. } else { 8. }))
                    .mt(px(20.))
                    .children(self.actions.into_iter().map(move |a| if fill { div().flex_1().flex().child(a).into_any_element() } else { a })),
            );
        }

        let mut panel = div()
            .id(motion::child(&self.id, "panel"))
            .track_focus(&self.focus)
            .tab_group()
            .relative()
            .w(width)
            .when_some(max_h, |d, h| d.max_h(h))
            .rounded(radius)
            .bg(bg)
            .shadow(shadows)
            .text_color(if alert { ios.label } else { c.fg })
            .mt(px(4. * (1. - fade)))
            // presses inside the panel stay inside
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // a scrolling dialog is its own opaque layer in chromium, so its text is cleartype
            .child(if scroll.is_some() { super::css::text_mode(TextRenderingMode::Subpixel, body).into_any_element() } else { body.into_any_element() });
        if let Some(h) = scroll {
            if gutter {
                panel = panel.child(super::css::scrollbar(&h, theme::theme(cx).app.line_strong));
            }
            panel = panel.child(super::css::overflow_watch(&h, gutter));
        }

        let close_key = on_close.clone();
        let on_enter = self.on_enter;
        let panel_focus = self.focus.clone();
        let close_scrim = on_close.clone();
        let scrim = if alert { theme::hexa(0, 0.2) } else { c.scrim };
        deferred(
            anchored().position(point(px(0.), px(0.))).child(
                div()
                    .id(self.id)
                    .occlude()
                    .w(vp.width)
                    .h(vp.height)
                    .p(side)
                    .flex()
                    .items_center()
                    .justify_center()
                    // the scrim keeps its own alpha; the whole layer fades
                    .bg(scrim)
                    .opacity(fade.max(0.01))
                    .on_key_down(move |e: &KeyDownEvent, window, cx| {
                        if e.keystroke.key == "escape" && !persistent {
                            if let Some(f) = close_key.as_ref() {
                                f(&(), window, cx);
                            }
                            cx.stop_propagation();
                        } else if e.keystroke.key == "enter"
                            && !e.keystroke.modifiers.modified()
                            && let Some(f) = on_enter.as_ref()
                        {
                            f(&(), window, cx);
                            cx.stop_propagation();
                        } else if e.keystroke.key == "tab" {
                            // Tab and Shift+Tab cycle through the dialog's controls only, never the
                            // window behind the scrim
                            let back = e.keystroke.modifiers.shift;
                            for _ in 0..256 {
                                if back {
                                    window.focus_prev(cx);
                                } else {
                                    window.focus_next(cx);
                                }
                                if panel_focus.contains_focused(window, cx) && !panel_focus.is_focused(window) {
                                    break;
                                }
                            }
                            cx.stop_propagation();
                        }
                    })
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        if !persistent && let Some(f) = close_scrim.as_ref() {
                            f(&(), window, cx);
                        }
                    })
                    .child(panel),
            ),
        )
        .with_priority(2)
    }
}
