//! The call screen: incoming, outgoing and in-call, a second
//! call waiting, a held line, the in-call keypad sending tones, and the More sheet.
//!
//! It only mirrors the phone's call state and sends HFP commands: call audio never comes to the
//! PC, so Speaker, FaceTime and Mute are shown and point to the iPhone.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::api::{
    self, CallEvent, Line, LineState, PLACEHOLDER_AFTER_MS, TitleInput, Who, call_title, elapsed_secs, format_number, label_or, lines_of, mmss, now_ms,
};
use super::avatar::{self, Avatars, avatar, photo_id};
use super::keypad::{Dial, KeyShade, dial_grid};
use super::text::text;
use super::widgets;
use crate::fonts;
use crate::i18n::t;
use crate::theme::{self, hex, hexa};
use crate::ui::motion::{self, cubic_bezier};
use crate::ui::{Icon, Tip};

pub enum CallScreenEvent {
    AddCall,
    Info(String, Option<Who>),
}

thread_local! {
    // lookups per number until the contacts change: a name that syncs in mid-call replaces the
    // number in place
    static LOOKUPS: RefCell<HashMap<String, Option<Who>>> = RefCell::new(HashMap::new());
}

/// The call's running time, mm:ss: its own entity ticking each whole second, so the screen does
/// not render again for it.
pub struct Clock {
    since: Option<f64>,
    paused: bool,
    _tick: Option<Task<()>>,
}

impl Clock {
    fn set(&mut self, since: Option<f64>, paused: bool, cx: &mut Context<Self>) {
        if self.since == since && self.paused == paused {
            return;
        }
        self.since = since;
        self.paused = paused;
        self._tick = match (since, paused) {
            (Some(s), false) => Some(cx.spawn(async move |this, cx| {
                loop {
                    // on each whole second of the call, as counted from its start
                    let wait = 1000. - ((now_ms() - s).max(0.) % 1000.) + 5.;
                    cx.background_executor().timer(Duration::from_millis(wait as u64)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            })),
            _ => None,
        };
        cx.notify();
    }
}

impl Render for Clock {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        text(17., FontWeight::NORMAL, mmss(self.since.map(|s| elapsed_secs(s, now_ms())).unwrap_or(0))).tnum().el(window)
    }
}

pub struct CallScreen {
    call: CallEvent,
    lines: Vec<Line>,
    /// when each line went active, by the phone's call index; the backend's start wins
    seen: HashMap<i64, f64>,
    keypad: bool,
    tones: String,
    last_tone: Option<Instant>,
    more: bool,
    busy: Option<&'static str>,
    covered: bool,
    hidden: bool,
    who: Option<Who>,
    who_number: String,
    wait_who: Option<Who>,
    wait_number: String,
    /// the title shown for a line, kept while a later event has no name or number
    shown_title: Option<(i64, SharedString)>,
    clock: Entity<Clock>,
    shade: KeyShade,
    tones_tx: UnboundedSender<String>,
    avatars: Entity<Avatars>,
    _wake: Option<Task<()>>,
    _tones: Task<()>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<CallScreenEvent> for CallScreen {}

fn sheet_ease(x: f32) -> f32 {
    cubic_bezier(0.2, 0.9, 0.3, 1.0, x)
}

impl CallScreen {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let avatars = avatar::get(cx);
        let clock = cx.new(|_| Clock { since: None, paused: false, _tick: None });
        // each tone goes out as its key goes down, in the order pressed; no wait for the phone's
        // OK (the backend sends each AT+VTS at once)
        let (tx, mut rx) = unbounded::<String>();
        let tones = cx.spawn(async move |_, _| {
            while let Some(k) = rx.next().await {
                if let Err(e) = api::command("dtmf", Some(k)).await {
                    eprintln!("dtmf: {e}");
                }
            }
        });
        let subs = vec![cx.observe(&avatars, |_, _, cx| cx.notify())];
        CallScreen {
            call: CallEvent::default(),
            lines: Vec::new(),
            seen: HashMap::new(),
            keypad: false,
            tones: String::new(),
            last_tone: None,
            more: false,
            busy: None,
            covered: false,
            hidden: false,
            who: None,
            who_number: String::new(),
            wait_who: None,
            wait_number: String::new(),
            shown_title: None,
            clock,
            shade: KeyShade::default(),
            tones_tx: tx,
            avatars,
            _wake: None,
            _tones: tones,
            _subs: subs,
        }
    }

    pub fn set_call(&mut self, call: CallEvent, cx: &mut Context<Self>) {
        if self.call == call {
            return;
        }
        self.lines = lines_of(&call);
        self.call = call;
        self.more = false;
        let now = now_ms();
        let live: Vec<i64> = self.lines.iter().map(|l| l.idx).collect();
        for l in &self.lines {
            if matches!(l.state, LineState::Active | LineState::Held) && !self.seen.contains_key(&l.idx) {
                self.seen.insert(l.idx, l.since.unwrap_or(now));
            }
        }
        self.seen.retain(|k, _| live.contains(k));
        if !self.lines.iter().any(|l| l.state == LineState::Active) {
            self.set_keypad(false);
        }
        let main = self.main().cloned();
        let waiting = self.lines.iter().find(|l| l.state == LineState::Waiting).map(|l| l.number.clone()).unwrap_or_default();
        self.look_up(main.as_ref().map(|l| l.number.clone()).unwrap_or_default(), false, false, cx);
        self.look_up(waiting, true, false, cx);
        let since = main.as_ref().and_then(|l| self.since(l));
        let paused = self.hidden;
        self.clock.update(cx, |c, cx| c.set(since, paused, cx));
        self.wake_at_placeholder(cx);
        cx.notify();
    }

    pub fn set_covered(&mut self, covered: bool, cx: &mut Context<Self>) {
        if self.covered != covered {
            self.covered = covered;
            cx.notify();
        }
    }

    /// The window hid: the clock stops ticking until it shows again.
    pub fn set_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        self.hidden = hidden;
        let since = self.main().cloned().and_then(|l| self.since(&l));
        self.clock.update(cx, |c, cx| c.set(since, hidden, cx));
    }

    /// The contacts changed: names are looked up again; one not found keeps what was shown.
    pub fn contacts_changed(&mut self, cx: &mut Context<Self>) {
        LOOKUPS.with(|l| l.borrow_mut().clear());
        let (a, b) = (self.who_number.clone(), self.wait_number.clone());
        self.look_up(a, false, true, cx);
        self.look_up(b, true, true, cx);
    }

    fn look_up(&mut self, number: String, waiting: bool, again: bool, cx: &mut Context<Self>) {
        let same = if waiting { self.wait_number == number } else { self.who_number == number };
        if same && !again {
            return;
        }
        if waiting {
            self.wait_number = number.clone();
        } else {
            self.who_number = number.clone();
        }
        let set = move |s: &mut Self, w: Option<Who>| {
            let slot = if waiting { &mut s.wait_who } else { &mut s.who };
            // a contacts change that finds no one keeps the name shown for the same number
            *slot = w.or(if same { slot.take() } else { None });
        };
        if number.is_empty() {
            set(self, None);
            return;
        }
        if let Some(w) = LOOKUPS.with(|l| l.borrow().get(&number).cloned()) {
            set(self, w);
            return;
        }
        if !same {
            set(self, None);
        }
        cx.spawn(async move |this, cx| {
            let w = api::lookup(number.clone()).await;
            LOOKUPS.with(|l| l.borrow_mut().insert(number.clone(), w.clone()));
            let _ = this.update(cx, |s, cx| {
                let current = if waiting { &s.wait_number } else { &s.who_number };
                if *current == number {
                    set(s, w);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn active(&self) -> impl Iterator<Item = &Line> {
        self.lines.iter().filter(|l| l.state == LineState::Active)
    }

    fn held(&self) -> impl Iterator<Item = &Line> {
        self.lines.iter().filter(|l| l.state == LineState::Held)
    }

    fn main(&self) -> Option<&Line> {
        let outgoing = self.lines.iter().find(|l| matches!(l.state, LineState::Dialing | LineState::Alerting));
        self.active()
            .next()
            .or(outgoing)
            .or_else(|| self.held().next())
            .or_else(|| self.lines.iter().find(|l| l.state == LineState::Incoming))
            .or_else(|| self.lines.iter().find(|l| l.state == LineState::Waiting))
            .or(self.lines.first())
    }

    fn ringing(&self) -> bool {
        self.lines.iter().any(|l| l.state == LineState::Incoming)
            && self.active().next().is_none()
            && self.held().next().is_none()
            && !self.lines.iter().any(|l| matches!(l.state, LineState::Dialing | LineState::Alerting))
    }

    fn conference(&self) -> bool {
        self.active().count() > 1 || self.active().any(|l| l.mpty)
    }

    fn since(&self, l: &Line) -> Option<f64> {
        if !matches!(l.state, LineState::Active | LineState::Held) {
            return None;
        }
        l.since.or_else(|| self.seen.get(&l.idx).copied())
    }

    fn active_ms(&self, l: &Line) -> Option<f64> {
        self.since(l).map(|s| (now_ms() - s).max(0.))
    }

    /// the placeholder shows at 2 s exactly, not at the next event
    fn wake_at_placeholder(&mut self, cx: &mut Context<Self>) {
        self._wake = None;
        let Some(ms) = self.main().cloned().and_then(|l| self.active_ms(&l)) else { return };
        if ms >= PLACEHOLDER_AFTER_MS {
            return;
        }
        let wait = (PLACEHOLDER_AFTER_MS - ms) as u64 + 5;
        self._wake = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(wait)).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
    }

    fn set_keypad(&mut self, on: bool) {
        self.keypad = on;
        // hiding the keypad clears the tones: showing it again starts empty
        if !on {
            self.tones.clear();
            self.last_tone = None;
        }
    }

    fn dtmf(&mut self, k: char, cx: &mut Context<Self>) {
        if !(k.is_ascii_digit() || k == '*' || k == '#') {
            return;
        }
        // a pause of over 10 s between tones shows as a space
        let gap = self.last_tone.is_some_and(|t| t.elapsed() > Duration::from_secs(10));
        self.last_tone = Some(Instant::now());
        if gap && !self.tones.is_empty() {
            self.tones.push(' ');
        }
        self.tones.push(k);
        let n = self.tones.chars().count();
        if n > 200 {
            self.tones = self.tones.chars().skip(n - 200).collect();
        }
        let _ = self.tones_tx.unbounded_send(k.to_string());
        cx.notify();
    }

    fn run(&mut self, action: &'static str, cx: &mut Context<Self>) {
        self.busy = Some(action);
        cx.notify();
        cx.spawn(async move |this, cx| {
            if let Err(e) = api::command(action, None).await {
                eprintln!("{action}: {e}");
            }
            let _ = this.update(cx, |s, cx| {
                s.busy = None;
                cx.notify();
            });
        })
        .detach();
    }

    /// Screenshots: the keypad with tones, or the More sheet, without a pointer.
    pub fn demo(&mut self, kind: &str, cx: &mut Context<Self>) {
        match kind {
            "keypad" => {
                self.keypad = true;
                self.tones = "1234".into();
            }
            "more" => self.more = true,
            _ => {}
        }
        cx.notify();
    }

    /// A key from the PC keyboard while the call shows; true when used.
    pub fn key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if self.covered {
            return false;
        }
        if e.keystroke.key == "escape" && self.more {
            self.more = false;
            cx.notify();
            return true;
        }
        let m = &e.keystroke.modifiers;
        if !self.keypad || m.control || m.alt || m.platform || e.is_held {
            return false;
        }
        let ch = e.keystroke.key_char.as_deref().unwrap_or(e.keystroke.key.as_str());
        match ch.chars().next().filter(|_| ch.chars().count() == 1) {
            Some(c) if c.is_ascii_digit() || c == '*' || c == '#' => {
                self.dtmf(c, cx);
                true
            }
            _ => false,
        }
    }
}

impl Dial for CallScreen {
    fn shade(&self) -> &KeyShade {
        &self.shade
    }

    // in-call tones: a key fires as it goes down, as on the iPhone, and 0 never becomes +
    fn key_down(&mut self, k: char, cx: &mut Context<Self>) {
        let i = super::keypad::KEYS.iter().position(|(c, _)| *c == k).unwrap_or(0);
        self.shade.down(i);
        self.dtmf(k, cx);
    }

    fn key_up(&mut self, _: char, cx: &mut Context<Self>) {
        self.shade.up();
        cx.notify();
    }

    fn key_click(&mut self, k: char, cx: &mut Context<Self>) {
        self.dtmf(k, cx);
    }

    fn key_cancel(&mut self, cx: &mut Context<Self>) {
        self.shade.up();
        cx.notify();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tone {
    Plain,
    Red,
    Green,
}

/// `.ph-cbtn`: a round glass button with its label under it.
struct RoundButton {
    id: &'static str,
    label: SharedString,
    icon: &'static str,
    icon_size: f32,
    size: f32,
    label_size: f32,
    tone: Tone,
    on: bool,
    disabled: bool,
    tip: Option<SharedString>,
    width: Option<f32>,
}

impl RoundButton {
    fn new(id: &'static str, label: SharedString, icon: &'static str, icon_size: f32) -> Self {
        RoundButton { id, label, icon, icon_size, size: 78., label_size: 15., tone: Tone::Plain, on: false, disabled: false, tip: None, width: None }
    }

    fn tone(mut self, t: Tone) -> Self {
        self.tone = t;
        self
    }

    fn size(mut self, s: f32, label: f32) -> Self {
        self.size = s;
        self.label_size = label;
        self
    }

    fn disabled(mut self, d: bool) -> Self {
        self.disabled = d;
        self
    }

    fn on(mut self, o: bool) -> Self {
        self.on = o;
        self
    }

    fn tip(mut self, t: SharedString) -> Self {
        self.tip = Some(t);
        self
    }

    fn width(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }

    fn el(self, window: &Window, focus: Hsla, green: Hsla, on_click: impl Fn(&mut Window, &mut App) + 'static) -> Div {
        let white = hex(0xffffff);
        let (bg, fg, ring) = match (self.tone, self.on) {
            (Tone::Red, _) => (hex(0xd60a0b), white, false),
            (Tone::Green, _) => (green, white, false),
            (_, true) => (white, hex(0), true),
            _ => (hexa(0xffffff, 0.12), if self.disabled { hexa(0xffffff, 0.35) } else { white }, true),
        };
        // a label already under the button needs no tooltip saying the same
        let tip = self.tip.or_else(|| self.disabled.then(|| t("phone.onlyOnPhone"))).filter(|t| *t != self.label);
        let shadow = if ring { vec![theme::inset(0., 0., 0., 1., hexa(0xffffff, 0.2)), theme::inset(0., 1., 1., 0., hexa(0xffffff, 0.12))] } else { Vec::new() };
        let disabled = self.disabled;
        let mut button = div()
            .id(self.id)
            .size(px(self.size))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(bg)
            .shadow(shadow)
            .child(Icon::F7(self.icon).el(px(self.icon_size), fg));
        if !disabled {
            let press = if self.tone == Tone::Plain && !self.on { hexa(0xffffff, 0.32) } else { theme::mix(bg, 0.85, hex(0)) };
            button = button
                .tab_index(0)
                .active(move |s| s.bg(press))
                // an inset ring: an outer one would show through the translucent fill in GPUI
                .focus_visible(move |s| s.shadow(vec![theme::inset(0., 0., 0., 3., focus)]))
                .on_click(move |_, w, cx| on_click(w, cx));
        }
        if let Some(tip) = tip {
            button = button.tip(tip);
        }
        div()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .when_some(self.width, |d, w| d.w(px(w)))
            .child(button)
            .child(div().min_h(px(20.)).text_color(white).child(text(self.label_size, FontWeight::NORMAL, self.label).lh(20.).el(window)))
    }
}

/// One row of the More sheet (`.ph-more-item`).
fn menu_item(
    window: &Window,
    id: &'static str,
    tint: Option<u32>,
    icon: Option<(&'static str, f32)>,
    label: &'static str,
    sub: Option<&'static str>,
    disabled: bool,
    tip: Option<SharedString>,
    focus: Hsla,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let white = hex(0xffffff);
    let record = tint.is_none();
    // opacity 0.4 on the icon flattens it first in Chromium; gpui fades each layer, so a
    // disabled icon is drawn pre-blended over the sheet
    let sheet = hex(0x1e1e20);
    let ink = |c: Hsla| if disabled { theme::mix(c, 0.4, sheet) } else { c };
    let icon_el = div()
        .size(px(42.))
        .flex_shrink_0()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(ink(match tint {
            Some(c) => hex(c),
            None => white,
        }))
        .when(record, |d| {
            d.child(div().size(px(36.)).rounded_full().bg(ink(hex(0x1c1c1e))).flex().items_center().justify_center().child(div().size(px(32.)).rounded_full().bg(ink(hex(0xff3b30)))))
        })
        .when_some(icon, |d, (i, s)| d.child(Icon::F7(i).el(px(s), ink(white))));
    let text = div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(text(15., FontWeight::SEMIBOLD, t(label)).lh(20.).ellipsis().el(window))
        .when_some(sub, |d, s| d.child(div().flex().text_color(hexa(0xebebf5, 0.6)).child(text(13., FontWeight::NORMAL, t(s)).lh(18.).ellipsis().el(window))));
    let mut el = div()
        .id(id)
        .w_full()
        .min_h(px(64.))
        .rounded(px(26.))
        .flex()
        .items_center()
        .gap(px(14.))
        .px(px(16.))
        .py(px(8.))
        .text_color(white)
        .child(icon_el)
        .child(text.when(disabled, |d| d.opacity(0.4)));
    if !disabled {
        el = el
            .tab_index(0)
            .cursor_pointer()
            .hover(|s| s.bg(hexa(0xffffff, 0.14)))
            .active(|s| s.bg(hexa(0xffffff, 0.22)))
            .focus_visible(move |s| s.bg(hexa(0xffffff, 0.14)).shadow(vec![theme::inset(0., 0., 0., 2., focus)]))
            .on_click(move |_, w, cx| on_click(w, cx));
    }
    if let Some(tip) = tip {
        el = el.tip(tip);
    }
    el
}

impl Render for CallScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let white = hex(0xffffff);
        let focus = widgets::focus(window, cx);
        let ph = widgets::ph(cx);
        let green = ph.green;
        let label2_dark = hexa(0xebebf5, 0.6);
        let ringing = self.ringing();
        let conference = self.conference();
        let active_n = self.active().count();
        let held: Vec<Line> = self.held().cloned().collect();
        let waiting = self.lines.iter().find(|l| l.state == LineState::Waiting).cloned();
        let main = self.main().cloned();
        let number = main.as_ref().map(|l| l.number.clone()).unwrap_or_default();
        let who = self.who.clone();
        let main_ms = main.as_ref().and_then(|l| self.active_ms(l));
        let who_name = who.as_ref().map(|w| w.name.clone()).filter(|n| !n.is_empty());
        let line_name = main.as_ref().and_then(|l| l.name.clone()).filter(|n| !n.is_empty());
        let shown_number = if number.is_empty() { String::new() } else { format_number(&number) };
        let title = call_title(&TitleInput {
            conference,
            name: who_name.as_deref().or(line_name.as_deref()).unwrap_or(""),
            number: &shown_number,
            ringing,
            active_ms: main_ms,
        });
        if let (false, Some(m)) = (title.is_empty(), main.as_ref()) {
            self.shown_title = Some((m.idx, title.clone()));
        }
        let name: SharedString = if !title.is_empty() {
            title
        } else {
            match (&main, &self.shown_title) {
                (Some(m), Some((idx, text))) if *idx == m.idx => text.clone(),
                _ => SharedString::default(),
            }
        };

        // the status line: label, calling, on hold or the running clock
        let status: AnyElement = match &main {
            None => div().into_any_element(),
            // an empty status has no line box: only its 22 px min-height
            Some(_) if ringing && who_name.is_none() => div().into_any_element(),
            Some(_) if ringing => text(17., FontWeight::NORMAL, label_or(who.as_ref().and_then(|w| w.label.as_deref()).unwrap_or(""), "phone.labels.mobile")).el(window).into_any_element(),
            Some(m) if matches!(m.state, LineState::Dialing | LineState::Alerting) => text(17., FontWeight::NORMAL, t("phone.call.calling")).el(window).into_any_element(),
            Some(m) if m.state == LineState::Held => text(17., FontWeight::NORMAL, t("phone.call.onHold")).el(window).into_any_element(),
            Some(_) => self.clock.clone().into_any_element(),
        };
        // min-height 22 under a 1.4 line: the line box wins
        let status_el = div().min_h(px(22.)).flex().justify_center().text_color(label2_dark).child(status);

        let other = (!ringing && !held.is_empty() && active_n > 0).then(|| {
            div().flex().flex_col().items_center().children(held.iter().map(|l| {
                let text: SharedString = l.name.clone().filter(|n| !n.is_empty()).map(Into::into).unwrap_or_else(|| {
                    let n = format_number(&l.number);
                    if n.is_empty() { t("phone.unknown") } else { n.into() }
                });
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .mt(px(24.))
                    .max_w(window.viewport_size().width - px(32.))
                    .text_color(hexa(0xffffff, 0.75))
                    .child(div().min_w_0().flex().child(super::text::text(15., FontWeight::NORMAL, text).ellipsis().el(window)))
                    .child(div().px(px(6.)).py(px(1.)).rounded(px(5.)).bg(hexa(0xffffff, 0.22)).child(super::text::text(11., FontWeight::BOLD, t("phone.call.hold")).el(window)))
            }))
        });

        let head_top = if ringing {
            64.
        } else if other.is_some() {
            22.
        } else {
            46.
        };
        let head = if self.keypad && !self.tones.is_empty() {
            // centred until the tones reach the sides, then pinned right with the oldest fading out
            let mut style = window.text_style();
            style.font_family = fonts::family(fonts::DISPLAY);
            style.font_weight = FontWeight::SEMIBOLD;
            let tones: SharedString = self.tones.clone().into();
            let run = style.to_run(tones.len());
            let w = window.text_system().shape_line(tones.clone(), px(30.), &[run], None).width;
            let room = window.viewport_size().width - px(48. + 32.);
            let full = w > room;
            div()
                .w_full()
                .pt(px(head_top))
                .px(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .child(status_el)
                .child(
                    div()
                        .relative()
                        .w_full()
                        .min_h(px(36.))
                        .px(px(16.))
                        .flex()
                        .overflow_hidden()
                        .map(|d| if full { d.justify_end() } else { d.justify_center() })
                        .child(div().flex_none().child(text(30., FontWeight::SEMIBOLD, tones).family(fonts::DISPLAY).lh(36.).track(1.).el(window)))
                        .when(full, |d| {
                            d.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(px(64.))
                                    .bg(linear_gradient(90., linear_color_stop(hex(0x2b2e33), 0.25), linear_color_stop(hexa(0x2b2e33, 0.), 1.))),
                            )
                        }),
                )
        } else {
            let photo_av = ringing.then(|| {
                let pid = who.as_ref().and_then(|w| photo_id(w.contact_id.as_deref(), w.has_photo));
                let photo = pid.as_ref().and_then(|p| self.avatars.read(cx).image(p));
                if photo.is_none()
                    && let Some(p) = pid
                {
                    self.avatars.update(cx, |a, cx| a.want([p], cx));
                }
                let av_name = who_name.clone().or(line_name.clone()).unwrap_or_default();
                div().mb(px(18.)).child(avatar(&av_name, photo, 96., window, cx))
            });
            div()
                .pt(px(head_top))
                .px(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .children(photo_av)
                .child(status_el)
                .child({
                    let line = text(30., FontWeight::SEMIBOLD, name.clone()).family(fonts::DISPLAY).lh(36.).track(0.38);
                    // overflow-wrap: anywhere: only a name past 340 px wraps, on gpui's own text
                    if line.width(window) <= 340. {
                        div().flex().justify_center().child(line.el(window))
                    } else {
                        div().max_w(px(340.)).font_family(fonts::DISPLAY).text_size(px(30.)).line_height(px(36.)).font_weight(FontWeight::SEMIBOLD).child(name.clone())
                    }
                })
        };

        let me = cx.entity().downgrade();
        let act = move |action: &'static str| {
            let me = me.clone();
            move |_: &mut Window, cx: &mut App| {
                let _ = me.update(cx, |s, cx| s.run(action, cx));
            }
        };

        let waiting_el = waiting.filter(|_| active_n > 0).map(|w| {
            let ww = self.wait_who.clone();
            let name: SharedString = ww
                .as_ref()
                .map(|w| w.name.clone())
                .filter(|n| !n.is_empty())
                .or_else(|| w.name.clone().filter(|n| !n.is_empty()))
                .map(Into::into)
                .unwrap_or_else(|| {
                    let n = format_number(&w.number);
                    if n.is_empty() { t("phone.unknown") } else { n.into() }
                });
            let sub = ww.as_ref().and_then(|w| w.label.clone()).filter(|l| !l.is_empty()).map(|l| label_or(&l, "phone.call.incomingCall")).unwrap_or_else(|| t("phone.call.incomingCall"));
            div()
                .w(window.viewport_size().width - px(32.))
                .mt(px(20.))
                .pt(px(14.))
                .px(px(10.))
                .pb(px(10.))
                .rounded(px(26.))
                .bg(hexa(0xffffff, 0.12))
                .text_center()
                .flex()
                .flex_col()
                .items_center()
                .child(text(20., FontWeight::SEMIBOLD, name).ellipsis().el(window))
                .child(div().mb(px(12.)).text_color(hexa(0xffffff, 0.62)).child(text(14., FontWeight::NORMAL, sub).ellipsis().el(window)))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_around()
                        .child(RoundButton::new("ph-w-endaccept", t("phone.call.endAccept"), "phone_down_fill", 30.).tone(Tone::Red).size(60., 12.).el(window, focus, green, act("end-accept")))
                        .child(RoundButton::new("ph-w-decline", t("phone.call.decline"), "phone_down_fill", 28.).size(60., 12.).el(window, focus, green, act("reject-waiting")))
                        .child(RoundButton::new("ph-w-holdaccept", t("phone.call.holdAccept"), "phone_fill", 28.).tone(Tone::Green).size(60., 12.).el(window, focus, green, act("accept-waiting"))),
                )
        });

        let controls: AnyElement = if ringing {
            div()
                .w_full()
                .px(px(44.))
                .pb(px(54.))
                .flex()
                .flex_col()
                .gap(px(36.))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(RoundButton::new("ph-remind", t("phone.call.remindMe"), "alarm_fill", 22.).size(50., 15.).width(80.).disabled(true).el(window, focus, green, |_, _| {}))
                        .child(RoundButton::new("ph-message", t("phone.call.message"), "bubble_left_fill", 22.).size(50., 15.).width(80.).disabled(true).el(window, focus, green, |_, _| {})),
                )
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(
                            RoundButton::new("ph-decline", t("phone.call.decline"), "phone_down_fill", 36.)
                                .tone(Tone::Red)
                                .disabled(self.busy == Some("reject"))
                                .tip(t("phone.call.decline"))
                                .el(window, focus, green, act("reject")),
                        )
                        .child(
                            RoundButton::new("ph-accept", t("phone.call.accept"), "phone_fill", 34.)
                                .tone(Tone::Green)
                                .disabled(self.busy == Some("answer"))
                                .tip(t("phone.call.accept"))
                                .el(window, focus, green, act("answer")),
                        ),
                )
                .into_any_element()
        } else if self.keypad {
            div()
                .flex()
                .flex_col()
                .items_center()
                .pb(px(42.))
                .child(dial_grid(self, true, 39., 17., window, cx))
                .child(
                    div()
                        .mt(px(40.))
                        .flex()
                        .items_start()
                        .gap(px(39.))
                        .child(div().w(px(78.)))
                        .child(RoundButton::new("ph-k-end", SharedString::default(), "phone_down_fill", 36.).tone(Tone::Red).tip(t("phone.call.end")).el(window, focus, green, act("hangup")))
                        .child(
                            div()
                                .id("ph-hide-keypad")
                                .w(px(78.))
                                .h(px(78.))
                                .flex()
                                .items_center()
                                .text_color(white)
                                .tab_index(0)
                                .focus_visible(move |s| s.shadow(vec![theme::shadow(0., 0., 0., 3., focus)]))
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.set_keypad(false);
                                    cx.notify();
                                }))
                                // a button centres a label wider than itself on both sides
                                .child({
                                    let label = text(17., FontWeight::NORMAL, t("phone.call.hideKeypad"));
                                    div().flex_shrink_0().ml(px((78. - label.width(window)) / 2.)).child(label.el(window))
                                }),
                        ),
                )
                .into_any_element()
        } else {
            let me = cx.entity().downgrade();
            let row1 = div()
                .flex()
                .gap(px(40.))
                // shown only: call audio stays on the iPhone, and this PC is never a route
                .child(RoundButton::new("ph-speaker", t("phone.call.speaker"), "speaker_2_fill", 28.).disabled(true).tip(t("phone.call.speakerTip")).el(window, focus, green, |_, _| {}))
                .child(RoundButton::new("ph-facetime", t("phone.call.facetime"), "videocam_fill", 28.).disabled(true).el(window, focus, green, |_, _| {}))
                .child(RoundButton::new("ph-mute", t("phone.call.mute"), "mic_slash_fill", 28.).disabled(true).el(window, focus, green, |_, _| {}));
            let me2 = me.clone();
            let row2 = div()
                .flex()
                .gap(px(40.))
                .child(RoundButton::new("ph-more", t("phone.call.more"), "ellipsis", 28.).on(self.more).tip(t("phone.call.more")).el(window, focus, green, move |_, cx| {
                    let _ = me.update(cx, |s, cx| {
                        s.more = !s.more;
                        cx.notify();
                    });
                }))
                .child(RoundButton::new("ph-end", t("phone.call.end"), "phone_down_fill", 36.).tone(Tone::Red).tip(t("phone.call.end")).el(window, focus, green, act("hangup")))
                .child(
                    RoundButton::new("ph-keypad-btn", t("phone.call.keypad"), "circle_grid_3x3_fill", 26.)
                        .disabled(active_n == 0)
                        .tip(t("phone.call.keypad"))
                        .el(window, focus, green, move |_, cx| {
                            let _ = me2.update(cx, |s, cx| {
                                s.set_keypad(true);
                                cx.notify();
                            });
                        }),
                );
            div().flex().flex_col().gap(px(20.)).pb(px(44.)).child(row1).child(row2).into_any_element()
        };

        // the More sheet over the bottom of the call
        let sheet_t = motion::toggle(window, cx, "ph-more-sheet", self.more, Duration::from_millis(240), sheet_ease);
        let sheet = self.more.then(|| {
            let held_n = held.len();
            let on_hold = active_n == 0 && held_n > 0;
            let can_swap = active_n > 0 && held_n > 0;
            let can_merge = can_swap && self.call.can_merge != Some(false);
            let only = t("phone.onlyOnPhone");
            let me = cx.entity().downgrade();
            let close_then = move |f: fn(&mut CallScreen, &mut Context<CallScreen>)| {
                let me = me.clone();
                move |_: &mut Window, cx: &mut App| {
                    let _ = me.update(cx, |s, cx| {
                        s.more = false;
                        f(s, cx);
                        cx.notify();
                    });
                }
            };
            let act = act.clone();
            let mut items = div()
                .flex()
                .flex_col()
                .child(menu_item(
                    window,
                    "ph-m-add",
                    Some(0x0a9ff5),
                    Some(("person_badge_plus_fill", 22.)),
                    "phone.call.addPeople",
                    None,
                    active_n == 0 || held_n > 0,
                    None,
                    focus,
                    close_then(|_, cx| cx.emit(CallScreenEvent::AddCall)),
                ))
                .child(menu_item(
                    window,
                    "ph-m-card",
                    Some(0x8e8e93),
                    Some(("person_fill", 22.)),
                    "phone.call.contactCard",
                    None,
                    conference || number.is_empty(),
                    None,
                    focus,
                    close_then(|s, cx| {
                        let n = s.main().map(|l| l.number.clone()).unwrap_or_default();
                        cx.emit(CallScreenEvent::Info(n, s.who.clone()))
                    }),
                ))
                // a 0.5 px border: chromium draws and lays it out as one device pixel
                .child(div().h(widgets::hairline(window)).mx(px(16.)).my(px(6.)).bg(hexa(0xffffff, 0.16)));
            items = if on_hold {
                items.child(menu_item(window, "ph-m-resume", Some(0xff9500), Some(("pause_fill", 20.)), "phone.call.resumeCall", None, false, None, focus, act("resume")))
            } else {
                items.child(menu_item(window, "ph-m-hold", Some(0xff9500), Some(("pause_fill", 20.)), "phone.call.holdCall", None, active_n == 0, None, focus, act("hold")))
            };
            if can_swap {
                items = items
                    .child(menu_item(window, "ph-m-swap", Some(0x636366), Some(("arrow_right_arrow_left", 20.)), "phone.call.swapCalls", None, false, None, focus, act("swap")))
                    .child(menu_item(window, "ph-m-merge", Some(0x30d158), Some(("arrow_merge", 20.)), "phone.call.mergeCalls", None, !can_merge, None, focus, act("merge")));
            }
            items = items
                .child(menu_item(window, "ph-m-record", None, None, "phone.call.recording", Some("phone.call.recordingSub"), true, Some(only.clone()), focus, |_, _| {}))
                .child(menu_item(
                    window,
                    "ph-m-translate",
                    Some(0x32ade6),
                    Some(("globe", 22.)),
                    "phone.call.liveTranslation",
                    Some("phone.call.liveTranslationSub"),
                    true,
                    Some(only.clone()),
                    focus,
                    |_, _| {},
                ))
                .child(menu_item(
                    window,
                    "ph-m-share",
                    Some(0x5e5ce6),
                    Some(("rectangle_fill_on_rectangle_fill", 20.)),
                    "phone.call.screenSharing",
                    Some("phone.call.screenSharingSub"),
                    true,
                    Some(only),
                    focus,
                    |_, _| {},
                ));
            let rise = (1. - sheet_t) * 24.;
            div()
                .absolute()
                .inset_0()
                // a press outside the sheet closes it
                .child(
                    div()
                        .id("ph-more-outside")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(MouseButton::Left, cx.listener(|s, _, _, cx| {
                            s.more = false;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("ph-more-sheet")
                        .absolute()
                        .left(px(8.))
                        .right(px(8.))
                        .bottom(px(8. - rise))
                        .pt(px(18.))
                        .px(px(12.))
                        .pb(px(12.))
                        .rounded(px(38.))
                        .bg(hexa(0x1e1e20, 0.95))
                        .shadow(vec![theme::shadow(0., -4., 16., 0., hexa(0, 0.35)), theme::inset(0., 0., 0., 0.5, hexa(0xffffff, 0.1))])
                        .opacity(sheet_t)
                        .occlude()
                        .child(items),
                )
        });

        let (bg0, bg1, bg2) = ph.call_bg;
        div()
            .id("ph-call")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .flex_col()
            .items_center()
            .text_color(white)
            .bg(bg2)
            .overflow_hidden()
            // the photo would be blurred behind the call; GPUI has no blur, so the gradient alone
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .child(div().w_full().h(relative(0.42)).bg(linear_gradient(180., linear_color_stop(bg0, 0.), linear_color_stop(bg1, 1.))))
                    .child(div().w_full().flex_1().bg(linear_gradient(180., linear_color_stop(bg1, 0.), linear_color_stop(bg2, 1.)))),
            )
            .children(other)
            .child(head)
            .children(waiting_el)
            .child(div().flex_1())
            .child(controls)
            .children(sheet)
    }
}
