//! The keypad: the typed number growing into the US
//! format, a contact suggestion as you type, the 3 by 4 dial pad and the call and delete keys.
//! Holding 0 types +. The PC keyboard types too while the keypad is shown (the window forwards
//! its keys through [`Keypad::key`]).

use std::time::{Duration, Instant};

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::api::{self, dialable, digits_of, format_number, format_typed};
use super::text::text;
use super::widgets::{self, ph};
use crate::fonts;
use crate::theme;
use crate::ui::Icon;
use crate::ui::motion::ease;

pub const KEYS: [(char, &str); 12] = [
    ('1', ""),
    ('2', "ABC"),
    ('3', "DEF"),
    ('4', "GHI"),
    ('5', "JKL"),
    ('6', "MNO"),
    ('7', "PQRS"),
    ('8', "TUV"),
    ('9', "WXYZ"),
    ('*', ""),
    ('0', "+"),
    ('#', ""),
];
/// the call key's slot in [`KeyShade`]
const CALL_KEY: usize = 12;
const FADE: Duration = Duration::from_millis(250);

/// The press shade of each key: on at once while held, fading out over 0.25 s once let go.
#[derive(Default)]
pub struct KeyShade {
    pressed: Option<usize>,
    released: [Option<Instant>; 13],
}

impl KeyShade {
    pub fn down(&mut self, i: usize) {
        self.pressed = Some(i);
        self.released[i] = None;
    }

    pub fn up(&mut self) -> Option<usize> {
        let i = self.pressed.take()?;
        self.released[i] = Some(Instant::now());
        Some(i)
    }

    pub fn pressed(&self) -> Option<usize> {
        self.pressed
    }

    fn opacity(&self, i: usize, window: &mut Window, cx: &App) -> f32 {
        if self.pressed == Some(i) {
            return 1.;
        }
        let Some(at) = self.released[i] else { return 0. };
        if !theme::motion(cx) {
            return 0.;
        }
        let p = at.elapsed().as_secs_f32() / FADE.as_secs_f32();
        if p >= 1. {
            return 0.;
        }
        window.request_animation_frame();
        1. - ease::css(p)
    }
}

/// A view that holds a dial pad.
pub trait Dial: Sized + 'static {
    fn shade(&self) -> &KeyShade;
    fn key_down(&mut self, k: char, cx: &mut Context<Self>);
    fn key_up(&mut self, k: char, cx: &mut Context<Self>);
    /// a key reached by Tab and pressed with Enter or Space
    fn key_click(&mut self, k: char, cx: &mut Context<Self>);
    /// let go outside its key: no digit
    fn key_cancel(&mut self, cx: &mut Context<Self>);
}

/// One round key (`.ph-key`).
fn key<V: Dial>(view: &V, i: usize, k: char, letters: &'static str, dark: bool, window: &mut Window, cx: &mut Context<V>) -> Stateful<Div> {
    let ph = ph(cx);
    let white = theme::hex(0xffffff);
    let (bg, shadow, fg, down) = if dark {
        (theme::hexa(0xffffff, 0.12), vec![theme::inset(0., 0., 0., 1., theme::hexa(0xffffff, 0.2))], white, theme::hexa(0xffffff, 0.26))
    } else {
        (ph.key, ph.key_shadow.clone(), ph.label, ph.key_down)
    };
    let shade = view.shade().opacity(i, window, cx);
    let f = widgets::focus(window, cx);
    let (digit, size, top) = match k {
        '*' => ("\u{2217}".to_string(), 46., 10.),
        '#' => ("#".to_string(), 34., 4.),
        d => (d.to_string(), 38., 0.),
    };
    div()
        .id(("ph-key", i))
        .relative()
        .size(px(78.))
        .rounded_full()
        .bg(bg)
        .shadow(shadow)
        .text_color(fg)
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .pb(px(4.))
        .tab_index(0)
        .focus_visible(move |s| s.shadow(theme::ring(ph.bg, f)))
        .on_mouse_down(MouseButton::Left, cx.listener(move |v, _, _, cx| v.key_down(k, cx)))
        .on_mouse_up(MouseButton::Left, cx.listener(move |v, _, _, cx| v.key_up(k, cx)))
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |v, _, _, cx| {
                if v.shade().pressed() == Some(i) {
                    v.key_cancel(cx)
                }
            }),
        )
        .on_click(cx.listener(move |v, e: &ClickEvent, _, cx| {
            if matches!(e, ClickEvent::Keyboard(_)) {
                v.key_click(k, cx)
            }
        }))
        .child(div().absolute().inset_0().rounded_full().bg(down).opacity(shade))
        .child(div().relative().mt(px(top)).child(text(size, FontWeight::NORMAL, digit).family(fonts::DISPLAY).lh(40.).track(0.).el(window)))
        .when(!letters.is_empty(), |d| d.child(div().relative().ml(px(2.4)).child(text(10., FontWeight::BOLD, letters).lh(12.).track(2.4).el(window))))
}

/// The 3 by 4 dial pad (`.ph-dial`); `dark` for the call screen's keys.
pub fn dial_grid<V: Dial>(view: &V, dark: bool, col_gap: f32, row_gap: f32, window: &mut Window, cx: &mut Context<V>) -> Div {
    let mut grid = div().flex().flex_col().gap(px(row_gap));
    for r in 0..4 {
        let mut line = div().flex().gap(px(col_gap));
        for c in 0..3 {
            let i = r * 3 + c;
            let (k, letters) = KEYS[i];
            line = line.child(key(view, i, k, letters, dark, window, cx));
        }
        grid = grid.child(line);
    }
    grid
}

#[derive(Clone, Debug, PartialEq)]
pub struct Match {
    pub id: String,
    pub has_photo: bool,
    pub name: String,
    pub number: String,
    pub label: String,
}

pub enum KeypadEvent {
    Call(String),
    OpenContact(Match),
}

pub struct Keypad {
    typed: String,
    matched: Option<Match>,
    last_dialed: Option<String>,
    /// the Add Call overlay's keypad: shorter, and the suggestion fills the number
    overlay: bool,
    shade: KeyShade,
    hold: Option<Task<()>>,
    held: bool,
    lookup: Option<Task<()>>,
}

impl EventEmitter<KeypadEvent> for Keypad {}

impl Keypad {
    pub fn new(overlay: bool) -> Self {
        Keypad { typed: String::new(), matched: None, last_dialed: None, overlay, shade: KeyShade::default(), hold: None, held: false, lookup: None }
    }

    pub fn set_last_dialed(&mut self, n: Option<String>) {
        self.last_dialed = n;
    }

    /// A tel: link: fills the number, never dials.
    pub fn set_typed(&mut self, s: String, cx: &mut Context<Self>) {
        if self.typed != s {
            self.typed = s;
            self.relook(cx);
            cx.notify();
        }
    }

    fn add(&mut self, k: char, cx: &mut Context<Self>) {
        if self.typed.chars().count() < 32 {
            let mut s = self.typed.clone();
            s.push(k);
            self.set_typed(s, cx);
        }
    }

    fn back(&mut self, cx: &mut Context<Self>) {
        let mut s = self.typed.clone();
        s.pop();
        self.set_typed(s, cx);
    }

    fn call(&mut self, cx: &mut Context<Self>) {
        if self.typed.is_empty() {
            // as on the iPhone: the first press brings back the last number dialed
            if let Some(n) = self.last_dialed.clone() {
                self.set_typed(dialable(&n, ""), cx);
            }
            return;
        }
        cx.emit(KeypadEvent::Call(self.typed.clone()));
    }

    /// A key from the PC keyboard; true when the keypad used it.
    pub fn key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let m = &e.keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return false;
        }
        let ch = e.keystroke.key_char.as_deref().unwrap_or(e.keystroke.key.as_str());
        match (e.keystroke.key.as_str(), ch.chars().next().filter(|_| ch.chars().count() == 1)) {
            (_, Some(c)) if c.is_ascii_digit() || "*#+".contains(c) => self.add(c, cx),
            ("backspace", _) => self.back(cx),
            ("enter", _) => self.call(cx),
            ("escape", _) => self.set_typed(String::new(), cx),
            _ => return false,
        }
        true
    }

    /// contact suggestion as you type
    fn relook(&mut self, cx: &mut Context<Self>) {
        let d = digits_of(&self.typed);
        if d.len() < 3 {
            self.lookup = None;
            self.matched = None;
            return;
        }
        self.lookup = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            let m = api::match_number(d).await.map(|(s, ph)| Match { id: s.id.to_string(), has_photo: s.has_photo, name: s.name.to_string(), number: ph.value, label: ph.label });
            let _ = this.update(cx, |k, cx| {
                if k.matched != m {
                    k.matched = m;
                    cx.notify();
                }
            });
        }));
    }
}

impl Dial for Keypad {
    fn shade(&self) -> &KeyShade {
        &self.shade
    }

    fn key_down(&mut self, k: char, cx: &mut Context<Self>) {
        let i = KEYS.iter().position(|(c, _)| *c == k).unwrap_or(0);
        self.shade.down(i);
        self.held = false;
        if k == '0' {
            self.hold = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(600)).await;
                let _ = this.update(cx, |k, cx| {
                    k.held = true;
                    k.add('+', cx);
                });
            }));
        }
        cx.notify();
    }

    fn key_up(&mut self, k: char, cx: &mut Context<Self>) {
        self.hold = None;
        if self.shade.up().is_some() && !self.held {
            self.add(k, cx);
        }
        cx.notify();
    }

    fn key_click(&mut self, k: char, cx: &mut Context<Self>) {
        self.add(k, cx);
    }

    fn key_cancel(&mut self, cx: &mut Context<Self>) {
        self.hold = None;
        self.shade.up();
        cx.notify();
    }
}

impl Render for Keypad {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ph = ph(cx);
        let f = widgets::focus(window, cx);
        let width = f32::from(window.viewport_size().width);
        let typed = self.typed.clone();
        let small = typed.chars().count() > 13;
        let call_shade = self.shade.opacity(CALL_KEY, window, cx);
        let glass_shadow = {
            let mut s = ph.glass_shadow.clone();
            s.push(theme::inset(0., 0., 0., 0.5, ph.glass_edge));
            s
        };
        let pill = self.matched.clone().filter(|_| !typed.is_empty()).map(|m| {
            let overlay = self.overlay;
            let mm = m.clone();
            div()
                .id("ph-kp-match")
                .mt(px(7.))
                .h(px(44.))
                .max_w_full()
                .pl(px(14.))
                .pr(px(18.))
                .rounded(px(22.))
                .bg(ph.glass)
                .shadow(glass_shadow.clone())
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(17.))
                .tab_index(0)
                .active(|s| s.opacity(0.85))
                .focus_visible(move |s| s.shadow(theme::ring(ph.bg, f)))
                .on_click(cx.listener(move |k, _, _, cx| {
                    if overlay {
                        k.set_typed(dialable(&mm.number, ""), cx);
                    } else {
                        cx.emit(KeypadEvent::OpenContact(mm.clone()));
                    }
                }))
                .child(Icon::F7("person_crop_circle").el(px(22.), ph.label))
                .child(div().min_w_0().max_w(px(120.)).flex().text_color(ph.label2).child(text(17., FontWeight::NORMAL, m.name.clone()).lh(22.).ellipsis().el(window)))
                .child(div().flex_shrink_0().child(text(17., FontWeight::NORMAL, format_number(&m.number)).lh(22.).el(window)))
        });
        let call_key = div()
            .id("ph-call-key")
            .relative()
            .size(px(78.))
            .rounded_full()
            .bg(ph.green)
            .flex()
            .items_center()
            .justify_center()
            // it is a .ph-key too: 4 px of bottom padding lifts the glyph
            .pb(px(4.))
            .tab_index(0)
            .focus_visible(move |s| s.shadow(theme::ring(ph.bg, f)))
            .on_mouse_down(MouseButton::Left, cx.listener(|k, _, _, cx| {
                k.shade.down(CALL_KEY);
                cx.notify();
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|k, _, _, cx| {
                if k.shade.pressed() == Some(CALL_KEY) {
                    k.shade.up();
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|k, _, _, cx| {
                if k.shade.pressed() == Some(CALL_KEY) {
                    k.shade.up();
                }
                k.call(cx);
                cx.notify();
            }))
            .child(div().absolute().inset_0().rounded_full().bg(theme::hex(0x2a9e48)).opacity(call_shade))
            .child(div().relative().child(Icon::F7("phone_fill").el(px(38.), theme::hex(0xffffff))));
        let del = (!typed.is_empty()).then(|| {
            div()
                .id("ph-kp-del")
                .relative()
                .size(px(44.))
                .flex()
                .items_center()
                .justify_center()
                .tab_index(0)
                .active(|s| s.opacity(0.6))
                .focus_visible(move |s| s.shadow(theme::ring(ph.bg, f)))
                .on_click(cx.listener(|k, e: &ClickEvent, _, cx| {
                    if e.click_count() >= 2 {
                        k.set_typed(String::new(), cx);
                    } else {
                        k.back(cx);
                    }
                }))
                // the glyph draws the x as a hole: a plate behind it shows a dark x on the gray key
                .child(div().absolute().left(px(18.5)).top(px(16.)).size(px(12.)).bg(ph.del_x))
                .child(div().relative().child(Icon::F7("delete_left_fill").el(px(34.), ph.del)))
        });
        let spacer = || div().size(px(78.));
        div()
            .id("ph-keypad")
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .pb(px(if self.overlay { 40. } else { 96. }))
            .child(
                div()
                    .h(px(208.))
                    .w_full()
                    .flex_shrink_0()
                    .pt(px(32.))
                    .px(px(20.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child({
                        let max = (width - 100.).max(60.);
                        let line = text(if small { 30. } else { 40. }, FontWeight::NORMAL, format_typed(&typed)).family(fonts::DISPLAY).lh(48.).track(0.4);
                        // a long number is cut at its start (rtl): only that case keeps gpui's own text
                        if line.width(window) <= max {
                            div().min_h(px(48.)).child(line.el(window))
                        } else {
                            div()
                                .min_h(px(48.))
                                .max_w(px(max))
                                .font_family(fonts::DISPLAY)
                                .text_size(px(if small { 30. } else { 40. }))
                                .line_height(px(48.))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis_start()
                                .child(format_typed(&typed))
                        }
                    })
                    .children(pill),
            )
            .child(dial_grid(self, false, 24., 19., window, cx))
            .child(
                div()
                    .mt(px(19.))
                    .flex()
                    .items_center()
                    .gap(px(24.))
                    .child(spacer())
                    .child(call_key)
                    .child(div().size(px(78.)).flex().items_center().justify_center().children(del)),
            )
    }
}

