//! The 2FA code: six boxes on one focus
//! target. Digits fill it, Backspace deletes, Ctrl+V pastes the digits of the clipboard, Enter
//! submits. The caret is still: a blinking one would draw a frame every refresh.

use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::i18n::t;
use crate::theme::{self, metrics};

pub const LEN: usize = 6;

#[derive(Clone, Debug, PartialEq)]
pub enum OtpEvent {
    /// The sixth digit went in.
    Complete(String),
    /// Enter with the code as typed.
    Submit(String),
    Change,
}

pub struct Otp {
    value: String,
    focus: FocusHandle,
}

impl EventEmitter<OtpEvent> for Otp {}

impl Otp {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Otp { value: String::new(), focus: cx.focus_handle().tab_index(0).tab_stop(true) }
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if !self.value.is_empty() {
            self.value.clear();
            cx.notify();
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    fn put(&mut self, text: &str, cx: &mut Context<Self>) {
        let before = self.value.len();
        for ch in text.chars().filter(|c| c.is_ascii_digit()) {
            if self.value.len() >= LEN {
                break;
            }
            self.value.push(ch);
        }
        if self.value.len() != before {
            cx.emit(OtpEvent::Change);
            if self.value.len() == LEN {
                cx.emit(OtpEvent::Complete(self.value.clone()));
            }
            cx.notify();
        }
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        if k.modifiers.control && k.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                self.put(&text, cx);
            }
            cx.stop_propagation();
            return;
        }
        if k.modifiers.control || k.modifiers.alt {
            return;
        }
        match k.key.as_str() {
            "backspace" => {
                if self.value.pop().is_some() {
                    cx.emit(OtpEvent::Change);
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "enter" => {
                cx.emit(OtpEvent::Submit(self.value.clone()));
                cx.stop_propagation();
            }
            key if key.len() == 1 && key.chars().all(|c| c.is_ascii_digit()) => {
                self.put(key, cx);
                cx.stop_propagation();
            }
            _ => {
                if let Some(ch) = k.key_char.as_deref().filter(|c| c.chars().all(|c| c.is_ascii_digit()) && !c.is_empty()) {
                    let ch = ch.to_string();
                    self.put(&ch, cx);
                    cx.stop_propagation();
                }
            }
        }
    }
}

impl Render for Otp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let a = theme::theme(cx).app.clone();
        let c = theme::colors(window, cx).clone();
        let focused = self.focus.is_focused(window);
        let active = self.value.len().min(LEN - 1);
        let chars: Vec<char> = self.value.chars().collect();
        div()
            .id("otp")
            .track_focus(&self.focus)
            .key_context("Otp")
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| this.key(e, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.focus(window, cx)))
            .flex()
            .gap(px(6.))
            .cursor_text()
            .tooltip(crate::ui::tooltip::builder(t("install.signin.code")))
            .tooltip_show_delay(crate::ui::tooltip::DELAY)
            .children((0..LEN).map(|i| {
                let ch = chars.get(i).copied();
                let is_active = focused && i == active;
                div()
                    .relative()
                    .w(px(36.))
                    .h(px(40.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(metrics::R_SM)
                    .border_1()
                    .border_color(c.line_strong)
                    .bg(c.surface)
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .font_features(super::tnum())
                    // outline 2 px at offset -1: a ring from 1 to 3 px inside the edge, over the border
                    .when(is_active, |d| d.child(div().absolute().top(px(1.)).left(px(1.)).right(px(1.)).bottom(px(1.)).rounded(px(5.)).border_2().border_color(a.tether)))
                    .when_some(ch, |d, ch| d.child(SharedString::from(ch.to_string())))
                    .when(ch.is_none() && is_active, |d| d.child(div().w(px(1.5)).h(px(20.)).bg(c.fg)))
            }))
    }
}
