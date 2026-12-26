//! Text entry, on gpui-base's
//! unstyled single-line input (selection, IME, clipboard, undo) drawn in our own style.
//!
//! - [`TextFieldState`]: the right-aligned iOS field, 92 x 32 on a quiet fill (220 wide and left
//!   aligned with `wide`). It commits on Enter or when focus leaves, only if the text changed.
//!   Numeric fields take digits only, step with the up and down arrows and fall back to the last
//!   value when the text is not a number. Escape undoes the edit.
//! - [`SearchFieldState`]: the 36 high capsule with a magnifier, a placeholder and a clear button
//!   once there is text; Escape clears. Emits every change.
//!
//! ```ignore
//! let f = cx.new(|cx| TextFieldState::numeric("30", 1.0, 120.0, 1.0, window, cx).unit("fps"));
//! cx.subscribe(&f, |this, _, TextFieldEvent::Commit(v), cx| ...);
//! ```

use gpui_kit::base::input::{Input, InputEditorStyle, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::icon::Icon;
use super::spaced::st;
use super::tooltip::Tip;
use crate::{i18n::t, theme};

#[derive(Clone, Debug, PartialEq)]
pub enum TextFieldEvent {
    /// The committed text (Enter, or focus left with a change).
    Commit(SharedString),
    /// Every edit (search fields).
    Change(SharedString),
}

fn is_number(s: &str) -> bool {
    // /^-?(\d+\.?\d*|\.\d+)$/
    let s = s.strip_prefix('-').unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    let mut parts = s.splitn(2, '.');
    let a = parts.next().unwrap_or("");
    match parts.next() {
        None => a.chars().all(|c| c.is_ascii_digit()),
        Some(b) => {
            a.chars().all(|c| c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_digit())
                && (!a.is_empty() || !b.is_empty())
        }
    }
}

fn editor_style(cx: &App) -> InputEditorStyle {
    let ios = &theme::theme(cx).ios;
    InputEditorStyle {
        foreground: ios.label,
        muted_foreground: ios.label2,
        caret: ios.blue,
        selection: ios.blue.opacity(0.3),
        ..Default::default()
    }
}

pub struct TextFieldState {
    input: Entity<InputState>,
    value: SharedString,
    numeric: Option<(f64, f64, f64)>,
    unit: Option<SharedString>,
    wide: bool,
    disabled: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<TextFieldEvent> for TextFieldState {}

impl TextFieldState {
    pub fn new(value: impl Into<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(value.into(), None, window, cx)
    }

    /// Digits only, stepping by `step` between `min` and `max` with the arrows.
    pub fn numeric(value: impl Into<SharedString>, min: f64, max: f64, step: f64, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(value.into(), Some((min, max, step)), window, cx)
    }

    fn build(value: SharedString, numeric: Option<(f64, f64, f64)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let v = value.clone();
        let input = cx.new(|cx| {
            let s = InputState::new(window, cx).default_value(v);
            if numeric.is_some() {
                s.validate(|t, _| t.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-'))
            } else {
                s
            }
        });
        let sub = cx.subscribe_in(&input, window, |this: &mut Self, _, e: &InputEvent, window, cx| match e {
            InputEvent::PressEnter { .. } => {
                this.commit(window, cx);
                window.blur(cx);
            }
            InputEvent::Blur => this.commit(window, cx),
            _ => {}
        });
        TextFieldState { input, value, numeric, unit: None, wide: false, disabled: false, _subs: vec![sub] }
    }

    pub fn unit(mut self, unit: impl Into<SharedString>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    /// 220 wide, left aligned (`.ui-field.wide`).
    pub fn wide(mut self) -> Self {
        self.wide = true;
        self
    }

    pub fn set_disabled(&mut self, d: bool, cx: &mut Context<Self>) {
        if self.disabled != d {
            self.disabled = d;
            cx.notify();
        }
    }

    /// The value from outside; the text follows it.
    pub fn set_value(&mut self, v: impl Into<SharedString>, window: &mut Window, cx: &mut Context<Self>) {
        let v = v.into();
        if self.value != v {
            self.value = v.clone();
            self.input.update(cx, |s, cx| s.set_value(v.to_string(), window, cx));
            cx.notify();
        }
    }

    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self.input.read(cx).value();
        let trimmed = draft.trim();
        if self.numeric.is_some() && !trimmed.is_empty() && !is_number(trimmed) {
            let v = self.value.to_string();
            self.input.update(cx, |s, cx| s.set_value(v, window, cx));
            return;
        }
        if draft != self.value {
            self.value = draft.clone();
            cx.emit(TextFieldEvent::Commit(draft));
        }
    }

    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match e.keystroke.key.as_str() {
            "escape" => {
                let v = self.value.to_string();
                self.input.update(cx, |s, cx| s.set_value(v, window, cx));
                cx.stop_propagation();
            }
            k @ ("up" | "down") => {
                let Some((min, max, step)) = self.numeric else { return };
                let Ok(n) = self.input.read(cx).value().trim().parse::<f64>() else { return };
                let dir = if k == "up" { 1.0 } else { -1.0 };
                let v = (n + dir * step).clamp(min, max);
                let text = format!("{}", (v * 1e6).round() / 1e6);
                self.input.update(cx, |s, cx| s.set_value(text, window, cx));
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for TextFieldState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let style = editor_style(cx);
        self.input.update(cx, |s, _| s.set_editor_style(style));
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let numeric = self.numeric.is_some() && !self.wide;
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .when(self.disabled, |d| d.opacity(0.4))
            .child(
                div()
                    .id("field")
                    .w(px(if self.wide { 220. } else { 92. }))
                    .h(px(32.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .bg(ios.fill3)
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .text_size(px(17.))
                    .text_color(ios.label)
                    .when(numeric, |d| d.text_right().justify_end())
                    .when(focused, |d| d.shadow(vec![theme::shadow(0., 0., 0., 2., ios.blue)]))
                    .when(!self.disabled, |d| d.on_key_down(cx.listener(|s, e: &KeyDownEvent, window, cx| s.key(e, window, cx))))
                    // at rest the value is drawn as Chromium sets it (right aligned, -0.02em,
                    // tabular digits); the editor shows while it has focus and takes the click
                    .when(!focused, |d| {
                        let v = st(self.input.read(cx).value(), 17., 22., -0.34).nowrap();
                        d.relative().child(div().w_full().flex().when(numeric, |d| d.justify_end()).child(if numeric { v.tnum().right() } else { v }))
                    })
                    .child(div().w_full().when(!focused, |d| d.absolute().inset_0().opacity(0.)).child(Input::new(&self.input))),
            )
            .when_some(self.unit.clone(), |d, u| d.child(div().text_color(ios.label2).child(st(u, 17., 22., -0.34).nowrap())))
    }
}

pub struct SearchFieldState {
    input: Entity<InputState>,
    label: SharedString,
    _subs: Vec<Subscription>,
}

impl EventEmitter<TextFieldEvent> for SearchFieldState {}

impl SearchFieldState {
    pub fn new(placeholder: impl Into<SharedString>, label: impl Into<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = placeholder.into();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let sub = cx.subscribe(&input, |_: &mut Self, input, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                let v = input.read(cx).value();
                cx.emit(TextFieldEvent::Change(v));
                cx.notify();
            }
        });
        SearchFieldState { input, label: label.into(), _subs: vec![sub] }
    }

    pub fn value(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
        cx.emit(TextFieldEvent::Change(SharedString::default()));
        cx.notify();
    }
}

impl Render for SearchFieldState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let style = editor_style(cx);
        self.input.update(cx, |s, _| s.set_editor_style(style));
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let empty = self.input.read(cx).value().is_empty();
        let _ = &self.label;
        div()
            .id("search")
            .relative()
            .flex()
            .items_center()
            .flex_1()
            .min_w_0()
            .h(px(36.))
            .rounded(px(18.))
            .bg(ios.fill3)
            .text_color(ios.label)
            .text_size(px(17.))
            .when(focused, |d| d.shadow(vec![theme::shadow(0., 0., 0., 2., ios.blue)]))
            .on_key_down(cx.listener(|s, e: &KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" && !s.input.read(cx).value().is_empty() {
                    s.clear(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().absolute().left(px(11.)).child(Icon::Search.el(px(16.), ios.label2)))
            .child(div().flex_1().min_w_0().px(px(34.)).child(Input::new(&self.input)))
            .when(!empty, |d| {
                d.child(
                    div()
                        .id("clear")
                        .absolute()
                        .right(px(6.))
                        .size(px(24.))
                        .rounded(px(12.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .tab_index(0)
                        .tip(t("common.clearSearch"))
                        .on_click(cx.listener(|s, _, window, cx| s.clear(window, cx)))
                        .child(Icon::Clear.el(px(16.), ios.label3)),
                )
            })
    }
}

/// The search field as an element: `SearchField::new(&state)`.
pub type SearchField = Entity<SearchFieldState>;
/// The text field as an element: `TextField::new(&state)` is just the entity.
pub type TextField = Entity<TextFieldState>;

#[cfg(test)]
mod tests {
    use super::is_number;

    #[test]
    fn numbers_as_the_react_field_reads_them() {
        for ok in ["0", "12", "-3", "1.5", ".5", "-0.25", "7."] {
            assert!(is_number(ok), "{ok}");
        }
        for bad in ["", "-", ".", "1.2.3", "a1", "1-2"] {
            assert!(!is_number(bad), "{bad}");
        }
    }
}
