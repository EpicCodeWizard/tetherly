//! The iOS 26 slider: a 6 px track with a blue
//! fill to the thumb's centre, a 38 x 24 white capsule thumb that grows to 1.12 while dragged,
//! and the value on the right (17 px, secondary label, at least 48 wide).
//!
//! A drag anywhere on the track takes the pointer until release. Arrows step, Page Up and Page
//! Down move a tenth of the range, Home and End go to the ends. `Input` comes with every new value
//! while dragging or stepping; `Commit` once per gesture (release, key up, focus leaving).
//!
//! ```ignore
//! let s = cx.new(|cx| SliderState::new(0.0, 100.0, 1.0, 50.0, |v| format!("{v:.0}%").into(), cx));
//! cx.subscribe(&s, |this, _, e: &SliderEvent, cx| match e { SliderEvent::Commit(v) => ..., _ => {} });
//! div().child(s.clone())
//! ```

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::spaced::st;
use super::motion::{self, ease, ms};
use crate::theme;

const THUMB_W: f32 = 38.;
const THUMB_H: f32 = 24.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SliderEvent {
    Input(f64),
    Commit(f64),
}

pub struct SliderState {
    min: f64,
    max: f64,
    step: f64,
    value: f64,
    draft: Option<f64>,
    /// a live slider's value follows the draft, so the release can equal it and still need sending
    sent: bool,
    dragging: bool,
    disabled: bool,
    format: Box<dyn Fn(f64) -> SharedString>,
    focus: FocusHandle,
    /// the hit area's bounds as last laid out
    bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl EventEmitter<SliderEvent> for SliderState {}

impl SliderState {
    pub fn new(min: f64, max: f64, step: f64, value: f64, format: impl Fn(f64) -> SharedString + 'static, cx: &mut Context<Self>) -> Self {
        SliderState {
            min,
            max,
            step,
            value,
            draft: None,
            sent: false,
            dragging: false,
            disabled: false,
            format: Box::new(format),
            focus: cx.focus_handle(),
            bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    /// The value from outside (a setting changed elsewhere). Ignored while the user drags.
    pub fn set_value(&mut self, v: f64, cx: &mut Context<Self>) {
        if self.value != v {
            self.value = v;
            if self.draft.is_none() {
                cx.notify();
            }
        }
    }

    pub fn set_disabled(&mut self, d: bool, cx: &mut Context<Self>) {
        if self.disabled != d {
            self.disabled = d;
            cx.notify();
        }
    }

    pub fn value(&self) -> f64 {
        self.draft.unwrap_or_else(|| self.clamp(self.value))
    }

    fn clamp(&self, v: f64) -> f64 {
        v.clamp(self.min, self.max)
    }

    fn snap(&self, v: f64) -> f64 {
        let n = ((self.clamp(v) - self.min) / self.step).round() * self.step + self.min;
        // the step's own decimals, so 0.1 steps do not read 0.30000000000000004
        let dec = decimals(self.step).max(decimals(self.min));
        let p = 10f64.powi(dec as i32);
        (self.clamp(n) * p).round() / p
    }

    fn set_draft(&mut self, v: f64, cx: &mut Context<Self>) {
        let cur = self.draft.unwrap_or_else(|| self.clamp(self.value));
        if v != cur {
            self.sent = true;
            cx.emit(SliderEvent::Input(v));
        }
        self.draft = Some(v);
        cx.notify();
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = self.draft.take() {
            if d != self.value || self.sent {
                self.value = d;
                cx.emit(SliderEvent::Commit(d));
            }
        }
        self.sent = false;
        cx.notify();
    }

    fn from_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let b = self.bounds.get();
        let w = f32::from(b.size.width);
        // the thumb's centre travels between the ends of the track, inset by half its width
        let f = (f32::from(x - b.origin.x) - THUMB_W / 2.) / (w - THUMB_W).max(1.);
        let v = self.min + f.clamp(0., 1.) as f64 * (self.max - self.min);
        let v = self.snap(v);
        self.set_draft(v, cx);
    }

    fn key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        let base = self.value();
        let big = self.step.max((self.max - self.min) / 10.);
        let next = match e.keystroke.key.as_str() {
            "right" | "up" => base + self.step,
            "left" | "down" => base - self.step,
            "pageup" => base + big,
            "pagedown" => base - big,
            "home" => self.min,
            "end" => self.max,
            _ => return,
        };
        cx.stop_propagation();
        let v = self.snap(next);
        self.set_draft(v, cx);
    }
}

fn decimals(n: f64) -> usize {
    let s = format!("{n}");
    s.split('.').nth(1).map_or(0, |d| d.len())
}

impl Render for SliderState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ios = theme::theme(cx).ios.clone();
        let shown = self.value();
        let frac = if self.max > self.min { ((shown - self.min) / (self.max - self.min)) as f32 } else { 0. };
        let id = ElementId::from(cx.entity_id().as_u64());
        let grow = motion::tween(window, cx, motion::child(&id, "thumb"), if self.dragging { 1.12 } else { 1.0 }, ms(180), ease::spring);
        let (tw, th) = (THUMB_W * grow, THUMB_H * grow);
        let bounds = self.bounds.clone();
        let dragging = self.dragging;
        let entity = cx.entity();
        let focused = self.focus.is_focused(window);
        let ring = vec![theme::shadow(0., 0., 0., 2., ios.grouped_cell), theme::shadow(0., 0., 0., 4., ios.blue)];
        let mut thumb_shadow = ios.thumb_shadow.clone();
        if focused {
            thumb_shadow.extend(ring);
        }

        let hit = div()
            .id("slider-hit")
            .relative()
            .flex_1()
            .h(px(32.))
            .min_w(px(80.))
            // the track, with the fill to the thumb's centre
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(13.))
                    .h(px(6.))
                    .rounded(px(3.))
                    .overflow_hidden()
                    .bg(ios.fill)
                    .flex()
                    .child(div().w(px(THUMB_W / 2.)).h_full().bg(ios.blue))
                    .child(div().flex_1().mr(px(THUMB_W / 2.)).h_full().child(div().h_full().w(relative(frac)).bg(ios.blue))),
            )
            // the thumb rides a strip inset by its width, so `frac` places its left edge
            .child(
                div().absolute().top_0().bottom_0().left_0().right(px(THUMB_W)).child(
                    div()
                        .absolute()
                        .left(relative(frac))
                        .ml(px((THUMB_W - tw) / 2.))
                        .top(px((32. - th) / 2.))
                        .w(px(tw))
                        .h(px(th))
                        .rounded(px(12. * grow))
                        .bg(theme::hex(0xffffff))
                        .shadow(thumb_shadow),
                ),
            )
            // the hit area's bounds, and the pointer held while dragging
            .child(
                canvas(
                    move |b, _, _| bounds.set(b),
                    move |_, _, window, _| {
                        if !dragging {
                            return;
                        }
                        let e = entity.clone();
                        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                e.update(cx, |s, cx| s.from_x(ev.position.x, cx));
                            }
                        });
                        let e = entity.clone();
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                e.update(cx, |s, cx| {
                                    s.dragging = false;
                                    s.commit(cx);
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            );

        let hit = if self.disabled {
            hit
        } else {
            hit.cursor_pointer().on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, e: &MouseDownEvent, window, cx| {
                    window.focus(&s.focus, cx);
                    s.dragging = true;
                    s.from_x(e.position.x, cx);
                    cx.stop_propagation();
                }),
            )
        };

        div()
            .id("slider")
            .track_focus(&self.focus)
            .flex()
            .items_center()
            .gap(px(12.))
            .w_full()
            .when(self.disabled, |d| d.opacity(0.4))
            .when(!self.disabled, |d| {
                d.on_key_down(cx.listener(|s, e: &KeyDownEvent, _, cx| s.key(e, cx)))
                    .on_key_up(cx.listener(|s, _: &KeyUpEvent, _, cx| {
                        if !s.dragging {
                            s.commit(cx)
                        }
                    }))
            })
            .child(hit)
            .child(
                div()
                    .flex_shrink_0()
                    .min_w(px(48.))
                    .flex()
                    .justify_end()
                    .text_color(ios.label2)
                    .child(st((self.format)(shown), 17., 22., -0.34).nowrap().tnum()),
            )
    }
}
