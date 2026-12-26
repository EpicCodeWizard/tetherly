//! The iOS pop-up button and its menu:
//! the value in the secondary label colour with an up-down chevron; the menu opens below (above
//! when there is no room), at least 220 wide, rows 44 high with a checkmark column on the leading
//! side and a warning sign on choices that ask first.
//!
//! Keyboard: Enter, Space or the arrows open it; in the menu the arrows, Home and End move,
//! letters jump (a repeated letter cycles), Enter or Space pick, Escape and Tab close. A press
//! outside closes it. The menu draws in the window (no popup window: DirectComposition is off).
//!
//! ```ignore
//! let fps = cx.new(|cx| SelectState::new(choices, "60", cx));
//! cx.subscribe(&fps, |this, _, SelectEvent::Change(v), cx| ...);
//! row.child(fps.clone())
//! ```

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::spaced::st;
use super::icon::Icon;
use super::motion;
use crate::{i18n::t, theme};

const EDGE: f32 = 8.;
const GAP: f32 = 6.;
const TYPE_RESET: Duration = Duration::from_millis(600);

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub value: SharedString,
    pub label: SharedString,
    /// Picking it asks first; drawn with a warning sign.
    pub warn: bool,
}

impl Choice {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Choice { value: value.into(), label: label.into(), warn: false }
    }

    pub fn warn(mut self) -> Self {
        self.warn = true;
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelectEvent {
    Change(SharedString),
}

pub struct SelectState {
    choices: Vec<Choice>,
    value: SharedString,
    disabled: bool,
    custom_label: SharedString,
    open: bool,
    active: usize,
    typed: (String, Instant),
    button_focus: FocusHandle,
    menu_focus: FocusHandle,
    button_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl EventEmitter<SelectEvent> for SelectState {}

impl SelectState {
    pub fn new(choices: Vec<Choice>, value: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        SelectState {
            choices,
            value: value.into(),
            disabled: false,
            custom_label: t("common.custom"),
            open: false,
            active: 0,
            typed: (String::new(), Instant::now()),
            button_focus: cx.focus_handle(),
            menu_focus: cx.focus_handle(),
            button_bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    pub fn set_value(&mut self, v: impl Into<SharedString>, cx: &mut Context<Self>) {
        let v = v.into();
        if self.value != v {
            self.value = v;
            cx.notify();
        }
    }

    pub fn set_choices(&mut self, choices: Vec<Choice>, cx: &mut Context<Self>) {
        if self.choices != choices {
            self.choices = choices;
            cx.notify();
        }
    }

    pub fn set_disabled(&mut self, d: bool, cx: &mut Context<Self>) {
        if self.disabled != d {
            self.disabled = d;
            if d {
                self.open = false;
            }
            cx.notify();
        }
    }

    /// Shown when the value matches no choice (default "Custom").
    pub fn custom_label(mut self, label: impl Into<SharedString>) -> Self {
        self.custom_label = label.into();
        self
    }

    /// Opens the menu as a click would.
    pub fn open_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show(window, cx);
    }

    pub fn value(&self) -> &SharedString {
        &self.value
    }

    fn selected(&self) -> Option<usize> {
        self.choices.iter().position(|c| c.value == self.value)
    }

    fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || self.choices.is_empty() {
            return;
        }
        self.active = self.selected().unwrap_or(0);
        self.open = true;
        window.focus(&self.menu_focus, cx);
        cx.notify();
    }

    fn close(&mut self, refocus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open = false;
        if refocus {
            window.focus(&self.button_focus, cx);
        }
        cx.notify();
    }

    fn pick(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let c = self.choices.get(i).cloned();
        self.close(true, window, cx);
        if let Some(c) = c
            && c.value != self.value
        {
            self.value = c.value.clone();
            cx.emit(SelectEvent::Change(c.value));
        }
    }

    fn menu_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.choices.len().saturating_sub(1);
        let k = &e.keystroke;
        match k.key.as_str() {
            "down" => self.active = (self.active + 1).min(last),
            "up" => self.active = self.active.saturating_sub(1),
            "home" | "pageup" => self.active = 0,
            "end" | "pagedown" => self.active = last,
            "enter" | "space" => self.pick(self.active, window, cx),
            "escape" | "tab" => self.close(true, window, cx),
            key => {
                let m = &k.modifiers;
                if key.chars().count() != 1 || m.control || m.alt || m.platform {
                    return;
                }
                let now = Instant::now();
                let ch = key.to_lowercase();
                if now.duration_since(self.typed.1) > TYPE_RESET {
                    self.typed.0 = ch;
                } else {
                    self.typed.0.push_str(&ch);
                }
                self.typed.1 = now;
                let text = self.typed.0.clone();
                // a repeated single letter cycles through the items that start with it
                let first = text.chars().next().unwrap_or(' ');
                let repeat = text.chars().count() > 1 && text.chars().all(|c| c == first);
                let needle = if repeat { first.to_string() } else { text.clone() };
                let skip = usize::from(repeat || text.chars().count() == 1);
                let n = self.choices.len();
                if let Some(hit) = (0..n)
                    .map(|i| (self.active + skip + i) % n)
                    .find(|&i| self.choices[i].label.to_lowercase().starts_with(&needle))
                {
                    self.active = hit;
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for SelectState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let selected = self.selected();
        let current = selected.map(|i| self.choices[i].clone());
        let shown = current.as_ref().map(|c| c.label.clone()).unwrap_or_else(|| self.custom_label.clone());
        let open = self.open;
        let bounds = self.button_bounds.clone();
        let ring = vec![theme::shadow(0., 0., 0., 2., ios.blue)];
        let hover = ios.fill3;

        let mut button = div()
            .id("popup")
            .track_focus(&self.button_focus)
            // `position: relative; right: -8px`: an offset, not a margin, so the box keeps its width
            .relative()
            .flex_shrink_0()
            .right(px(-8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .max_w_full()
            .min_h(px(32.))
            .px(px(8.))
            .rounded(px(8.))
            .text_size(px(17.))
            .text_color(ios.label2)
            .when(open, |d| d.bg(hover))
            .when_some(current.as_ref().filter(|c| c.warn), |d, _| d.child(Icon::Warning.el(px(13.), ios.orange)))
            // .ui-popup: 17 px at -0.02em
            .child(div().min_w_0().overflow_hidden().child(st(shown, 17., 22., -0.34).nowrap()))
            .child(Icon::UpDown.el(px(12.), ios.label2.opacity(0.9 * ios.label2.a)))
            .child(canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {}).absolute().size_full());
        if self.disabled {
            button = button.opacity(0.4);
        } else {
            button = button
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .focus_visible(move |s| s.shadow(ring))
                .on_click(cx.listener(|s, _, window, cx| if s.open { s.close(true, window, cx) } else { s.show(window, cx) }))
                .on_key_down(cx.listener(|s, e: &KeyDownEvent, window, cx| {
                    if !s.open && matches!(e.keystroke.key.as_str(), "down" | "up") {
                        s.show(window, cx);
                        cx.stop_propagation();
                    }
                }));
        }

        let menu = open.then(|| self.render_menu(window, cx));
        div().flex_shrink_0().max_w_full().child(button).children(menu)
    }
}

impl SelectState {
    fn render_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let b = self.button_bounds.get();
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let natural = 24. + 44. * self.choices.len() as f32;
        let below = vh - f32::from(b.bottom()) - GAP - EDGE;
        let above_room = f32::from(b.top()) - GAP - EDGE;
        let above = natural > below && above_room > below;
        let max_h = natural.min(if above { above_room } else { below }).max(44.);
        let w = 220f32.max(f32::from(b.size.width)).min(vw - EDGE * 2.);
        let x = (f32::from(b.right()) - w).clamp(EDGE, (vw - w - EDGE).max(EDGE));
        let y = if above { f32::from(b.top()) - GAP - max_h } else { f32::from(b.bottom()) + GAP };
        let id = ElementId::from(cx.entity_id().as_u64());
        let fade = motion::appear(window, cx, motion::child(&id, "menu"), motion::dur::pop());
        let selected = self.selected();
        let mut shadows = ios.menu_shadow.clone();
        shadows.push(theme::inset(0., 0., 0., 0.5, ios.menu_rim));

        let items = self.choices.iter().enumerate().map(|(i, c)| {
            let active = i == self.active;
            div()
                .id(("choice", i))
                .flex()
                .items_center()
                .min_h(px(44.))
                .mx(px(8.))
                .pr(px(16.))
                .rounded(px(14.))
                .whitespace_nowrap()
                .when(active, |d| d.bg(ios.menu_hover))
                .on_mouse_move(cx.listener(move |s, _: &MouseMoveEvent, _, cx| {
                    if s.active != i {
                        s.active = i;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |s, _, window, cx| s.pick(i, window, cx)))
                .child(
                    div()
                        .w(px(40.))
                        .pl(px(6.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .when(selected == Some(i), |d| d.child(Icon::Checkmark.el(px(15.), ios.label))),
                )
                .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().child(c.label.clone()))
                .when(c.warn, |d| d.child(div().ml(px(12.)).child(Icon::Warning.el(px(15.), ios.orange))))
        });

        deferred(
            anchored().position(point(px(x), px(y))).child(
                div()
                    .id("menu")
                    .track_focus(&self.menu_focus)
                    .occlude()
                    .w(px(w))
                    .max_h(px(max_h))
                    .overflow_y_scroll()
                    .py(px(12.))
                    .rounded(px(30.))
                    .bg(ios.menu_bg)
                    .shadow(shadows)
                    .opacity(fade)
                    .text_color(ios.label)
                    .text_size(px(17.))
                    .line_height(px(22.))
                    .on_key_down(cx.listener(|s, e: &KeyDownEvent, window, cx| s.menu_key(e, window, cx)))
                    .on_mouse_down_out(cx.listener(|s, e: &MouseDownEvent, window, cx| {
                        // a press on the button itself toggles through its own click
                        if !s.button_bounds.get().contains(&e.position) {
                            s.close(false, window, cx);
                        }
                    }))
                    .children(items),
            ),
        )
        .with_priority(1)
    }
}
