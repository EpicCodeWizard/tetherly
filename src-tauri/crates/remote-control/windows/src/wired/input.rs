//! PC input to wired actions: keys go out as keyboard-page usages, the mouse drives one finger.
//! Pure; the session turns each [`Action`] into an Indigo event.
//!
//! iOS shows no pointer for these events, so the mouse is a finger: motion moves an invisible
//! point (aim with the screen mirror), the left button puts the finger down there, and the wheel
//! drags a finger that lifts after a short pause so the list stops where it was dragged.

use std::time::{Duration, Instant};

use crate::hid::events::{InputEvent, MouseButton};
use crate::hid::keymap::{map_key, KeyMapping};

/// Consumer page; Menu (0x40) is Home on iOS.
pub const PAGE_CONSUMER: u16 = 0x0C;
pub const USAGE_HOME: u16 = 0x40;

/// Raw wheel delta of one notch.
const NOTCH: f64 = 120.0;
/// A still finger lifts after this, so iOS sees no fling.
pub const SCROLL_LIFT: Duration = Duration::from_millis(120);
/// The scroll finger stays this far inside the panel edges (edge drags are system gestures).
const EDGE: f64 = 0.04;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Start,
    Move,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Keyboard page (0x07) usage, modifiers as 0xE0..=0xE7.
    Key { usage: u8, down: bool },
    /// A hardware button by HID usage (Home, volume, media keys).
    Button { page: u16, usage: u16, down: bool },
    /// One finger, x and y as 0..1 of the panel in its native (portrait) orientation.
    Touch { phase: Phase, x: f64, y: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// Panel width per mouse count; 1/1200 crosses the panel in 1200 counts.
    pub width_per_count: f64,
    /// Panel height / width in the native orientation (iPhone 14 Plus: 2778 / 1284).
    pub aspect: f64,
    /// Panel height per wheel notch.
    pub height_per_notch: f64,
    /// Panel width per horizontal notch.
    pub width_per_notch: f64,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { width_per_count: 1.0 / 1200.0, aspect: 2778.0 / 1284.0, height_per_notch: 0.06, width_per_notch: 0.06 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Finger {
    /// Left button held.
    Button,
    /// A wheel drag at (x, y), lifted at `lift`.
    Scroll { x: f64, y: f64, lift: Instant },
}

#[derive(Debug)]
pub struct Translator {
    tuning: Tuning,
    keyboard: bool,
    mouse: bool,
    /// Pressed keyboard usages, press order.
    keys: Vec<u8>,
    /// Pressed buttons (page, usage).
    buttons: Vec<(u16, u16)>,
    point: (f64, f64),
    finger: Option<Finger>,
}

impl Translator {
    pub fn new(tuning: Tuning, keyboard: bool, mouse: bool) -> Self {
        Translator { tuning, keyboard, mouse, keys: Vec::new(), buttons: Vec::new(), point: (0.5, 0.5), finger: None }
    }

    pub fn set_aspect(&mut self, aspect: f64) {
        if aspect.is_finite() && aspect > 0.1 {
            self.tuning.aspect = aspect;
        }
    }

    pub fn point(&self) -> (f64, f64) {
        self.point
    }

    /// When the scroll finger must lift, if one is down.
    pub fn deadline(&self) -> Option<Instant> {
        match self.finger {
            Some(Finger::Scroll { lift, .. }) => Some(lift),
            _ => None,
        }
    }

    /// Lifts the scroll finger once its deadline passed.
    pub fn on_deadline(&mut self, now: Instant) -> Vec<Action> {
        match self.finger {
            Some(Finger::Scroll { x, y, lift }) if now >= lift => {
                self.finger = None;
                vec![Action::Touch { phase: Phase::End, x, y }]
            }
            _ => Vec::new(),
        }
    }

    pub fn handle(&mut self, ev: InputEvent, now: Instant) -> Vec<Action> {
        match ev {
            InputEvent::KeyDown(k) if self.keyboard => self.key(map_key(k), true),
            InputEvent::KeyUp(k) if self.keyboard => self.key(map_key(k), false),
            InputEvent::MouseButtonDown(b) if self.mouse => self.mouse_button(b, true),
            InputEvent::MouseButtonUp(b) if self.mouse => self.mouse_button(b, false),
            InputEvent::MouseMove { dx, dy } if self.mouse => self.motion(dx, dy),
            InputEvent::Wheel(n) | InputEvent::VertScroll(n) if self.mouse => self.scroll(0.0, n as f64, now),
            InputEvent::WheelDelta(d) if self.mouse => self.scroll(0.0, d as f64 / NOTCH, now),
            InputEvent::Pan(n) | InputEvent::SideScroll(n) if self.mouse => self.scroll(n as f64, 0.0, now),
            InputEvent::PanDelta(d) if self.mouse => self.scroll(d as f64 / NOTCH, 0.0, now),
            InputEvent::Consumer(u) => self.consumer(u),
            InputEvent::ReleaseAll => self.release_all(),
            _ => Vec::new(),
        }
    }

    fn key(&mut self, m: KeyMapping, down: bool) -> Vec<Action> {
        let usage = match m {
            KeyMapping::Modifier(bit) => 0xE0 + bit.trailing_zeros() as u8,
            KeyMapping::Key(u) => u,
            KeyMapping::Consumer(u) => return self.button(PAGE_CONSUMER, u, down),
            KeyMapping::None => return Vec::new(),
        };
        let held = self.keys.iter().position(|&k| k == usage);
        match (down, held) {
            // auto-repeat: iOS repeats a held key itself
            (true, Some(_)) | (false, None) => Vec::new(),
            (true, None) => {
                self.keys.push(usage);
                vec![Action::Key { usage, down: true }]
            }
            (false, Some(i)) => {
                self.keys.remove(i);
                vec![Action::Key { usage, down: false }]
            }
        }
    }

    fn button(&mut self, page: u16, usage: u16, down: bool) -> Vec<Action> {
        let held = self.buttons.iter().position(|&b| b == (page, usage));
        match (down, held) {
            (true, Some(_)) | (false, None) => Vec::new(),
            (true, None) => {
                self.buttons.push((page, usage));
                vec![Action::Button { page, usage, down: true }]
            }
            (false, Some(i)) => {
                self.buttons.remove(i);
                vec![Action::Button { page, usage, down: false }]
            }
        }
    }

    /// The BLE encoder's one-usage Consumer report: 0 releases what was down.
    fn consumer(&mut self, usage: u16) -> Vec<Action> {
        let mut out = Vec::new();
        let held: Vec<_> = self.buttons.iter().copied().filter(|&(p, u)| p == PAGE_CONSUMER && u != usage).collect();
        for (p, u) in held {
            out.extend(self.button(p, u, false));
        }
        if usage != 0 {
            out.extend(self.button(PAGE_CONSUMER, usage, true));
        }
        out
    }

    fn mouse_button(&mut self, b: MouseButton, down: bool) -> Vec<Action> {
        match b {
            MouseButton::Left if down => {
                let mut out = self.lift_scroll();
                if self.finger.is_none() {
                    self.finger = Some(Finger::Button);
                    out.push(self.touch(Phase::Start));
                }
                out
            }
            MouseButton::Left => {
                if self.finger == Some(Finger::Button) {
                    self.finger = None;
                    vec![self.touch(Phase::End)]
                } else {
                    Vec::new()
                }
            }
            // no back button on iOS; the side and middle buttons are Home
            MouseButton::Middle | MouseButton::X1 => self.button(PAGE_CONSUMER, USAGE_HOME, down),
            MouseButton::Right | MouseButton::X2 => Vec::new(),
        }
    }

    fn motion(&mut self, dx: i32, dy: i32) -> Vec<Action> {
        let t = self.tuning;
        let x = (self.point.0 + dx as f64 * t.width_per_count).clamp(0.0, 1.0);
        let y = (self.point.1 + dy as f64 * t.width_per_count / t.aspect).clamp(0.0, 1.0);
        if (x, y) == self.point {
            return Vec::new();
        }
        self.point = (x, y);
        match self.finger {
            Some(Finger::Button) => vec![self.touch(Phase::Move)],
            _ => Vec::new(),
        }
    }

    /// `right` and `up` in notches. Scrolling up drags the finger down, scrolling right drags it
    /// left, as on a trackpad with natural scrolling off.
    fn scroll(&mut self, right: f64, up: f64, now: Instant) -> Vec<Action> {
        if self.finger == Some(Finger::Button) || (right == 0.0 && up == 0.0) {
            return Vec::new();
        }
        let t = self.tuning;
        let mut out = Vec::new();
        let (x0, y0) = match self.finger {
            Some(Finger::Scroll { x, y, .. }) => (x, y),
            _ => {
                let start = (self.point.0.clamp(EDGE, 1.0 - EDGE), self.point.1.clamp(EDGE, 1.0 - EDGE));
                out.push(Action::Touch { phase: Phase::Start, x: start.0, y: start.1 });
                start
            }
        };
        let x = (x0 - right * t.width_per_notch).clamp(EDGE, 1.0 - EDGE);
        let y = (y0 + up * t.height_per_notch).clamp(EDGE, 1.0 - EDGE);
        out.push(Action::Touch { phase: Phase::Move, x, y });
        let edge = |v: f64| v <= EDGE || v >= 1.0 - EDGE;
        if (right != 0.0 && edge(x)) || (up != 0.0 && edge(y)) {
            // out of travel: lift now, the next notch starts again from the pointer
            out.push(Action::Touch { phase: Phase::End, x, y });
            self.finger = None;
        } else {
            self.finger = Some(Finger::Scroll { x, y, lift: now + SCROLL_LIFT });
        }
        out
    }

    fn lift_scroll(&mut self) -> Vec<Action> {
        match self.finger {
            Some(Finger::Scroll { x, y, .. }) => {
                self.finger = None;
                vec![Action::Touch { phase: Phase::End, x, y }]
            }
            _ => Vec::new(),
        }
    }

    fn touch(&self, phase: Phase) -> Action {
        Action::Touch { phase, x: self.point.0, y: self.point.1 }
    }

    /// Lifts every key, button and finger.
    pub fn release_all(&mut self) -> Vec<Action> {
        let mut out: Vec<Action> =
            self.keys.drain(..).rev().map(|usage| Action::Key { usage, down: false }).collect();
        out.extend(self.buttons.drain(..).rev().map(|(page, usage)| Action::Button { page, usage, down: false }));
        match self.finger.take() {
            Some(Finger::Scroll { x, y, .. }) => out.push(Action::Touch { phase: Phase::End, x, y }),
            Some(Finger::Button) => out.push(self.touch(Phase::End)),
            None => {}
        }
        out
    }
}

/// Folds a burst: consecutive finger moves collapse into the last one.
pub fn fold_moves(actions: Vec<Action>) -> Vec<Action> {
    let mut out: Vec<Action> = Vec::with_capacity(actions.len());
    for a in actions {
        if let (Some(Action::Touch { phase: Phase::Move, .. }), Action::Touch { phase: Phase::Move, .. }) = (out.last(), a) {
            out.pop();
        }
        out.push(a);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::events::KeyId;

    fn t() -> Translator {
        Translator::new(Tuning::default(), true, true)
    }

    const VK_A: u16 = 0x41;
    const VK_LSHIFT: u16 = 0xA0;
    const VK_RWIN: u16 = 0x5C;
    const VK_VOLUME_UP: u16 = 0xAF;

    #[test]
    fn keys_map_to_keyboard_usages_and_modifiers() {
        let mut tr = t();
        let now = Instant::now();
        assert_eq!(tr.handle(InputEvent::KeyDown(KeyId::new(VK_LSHIFT, false)), now), vec![Action::Key { usage: 0xE1, down: true }]);
        assert_eq!(tr.handle(InputEvent::KeyDown(KeyId::new(VK_A, false)), now), vec![Action::Key { usage: 0x04, down: true }]);
        // auto-repeat sends nothing
        assert!(tr.handle(InputEvent::KeyDown(KeyId::new(VK_A, false)), now).is_empty());
        assert_eq!(tr.handle(InputEvent::KeyUp(KeyId::new(VK_A, false)), now), vec![Action::Key { usage: 0x04, down: false }]);
        assert!(tr.handle(InputEvent::KeyUp(KeyId::new(VK_A, false)), now).is_empty());
        assert_eq!(tr.handle(InputEvent::KeyDown(KeyId::new(VK_RWIN, true)), now), vec![Action::Key { usage: 0xE7, down: true }]);
    }

    #[test]
    fn media_keys_are_consumer_buttons() {
        let mut tr = t();
        let now = Instant::now();
        let k = KeyId::new(VK_VOLUME_UP, false);
        assert_eq!(tr.handle(InputEvent::KeyDown(k), now), vec![Action::Button { page: 0x0C, usage: 0xE9, down: true }]);
        assert_eq!(tr.handle(InputEvent::KeyUp(k), now), vec![Action::Button { page: 0x0C, usage: 0xE9, down: false }]);
        // the one-usage consumer form releases the previous usage
        assert_eq!(tr.handle(InputEvent::Consumer(0xCD), now), vec![Action::Button { page: 0x0C, usage: 0xCD, down: true }]);
        assert_eq!(tr.handle(InputEvent::Consumer(0), now), vec![Action::Button { page: 0x0C, usage: 0xCD, down: false }]);
    }

    #[test]
    fn left_button_is_a_finger_at_the_pointer() {
        let mut tr = t();
        let now = Instant::now();
        assert!(tr.handle(InputEvent::MouseMove { dx: 120, dy: 0 }, now).is_empty(), "hover sends nothing");
        let (x, y) = tr.point();
        assert!((x - 0.6).abs() < 1e-9 && (y - 0.5).abs() < 1e-9);
        assert_eq!(tr.handle(InputEvent::MouseButtonDown(MouseButton::Left), now), vec![Action::Touch { phase: Phase::Start, x, y }]);
        let moved = tr.handle(InputEvent::MouseMove { dx: 0, dy: 1200 }, now);
        let Action::Touch { phase: Phase::Move, y: y2, .. } = moved[0] else { panic!("{moved:?}") };
        // vertical counts are scaled by the aspect so motion is square on the panel
        assert!((y2 - (0.5 + 1.0 / Tuning::default().aspect)).abs() < 1e-9);
        let up = tr.handle(InputEvent::MouseButtonUp(MouseButton::Left), now);
        assert!(matches!(up[..], [Action::Touch { phase: Phase::End, .. }]));
    }

    #[test]
    fn pointer_stays_on_the_panel() {
        let mut tr = t();
        tr.handle(InputEvent::MouseMove { dx: -100_000, dy: 100_000 }, Instant::now());
        assert_eq!(tr.point(), (0.0, 1.0));
    }

    #[test]
    fn wheel_drags_a_finger_that_lifts_after_a_pause() {
        let mut tr = t();
        let now = Instant::now();
        let a = tr.handle(InputEvent::WheelDelta(120), now);
        assert_eq!(a[0], Action::Touch { phase: Phase::Start, x: 0.5, y: 0.5 });
        let Action::Touch { phase: Phase::Move, y, .. } = a[1] else { panic!() };
        assert!((y - 0.56).abs() < 1e-9, "wheel up drags the finger down");
        // a second notch continues the same finger
        let b = tr.handle(InputEvent::Wheel(1), now);
        assert_eq!(b.len(), 1);
        assert_eq!(tr.deadline(), Some(now + SCROLL_LIFT));
        assert!(tr.on_deadline(now).is_empty());
        let end = tr.on_deadline(now + SCROLL_LIFT);
        assert!(matches!(end[..], [Action::Touch { phase: Phase::End, .. }]));
        assert_eq!(tr.deadline(), None);
    }

    #[test]
    fn horizontal_scroll_drags_left_for_right() {
        let mut tr = t();
        let a = tr.handle(InputEvent::Pan(1), Instant::now());
        let Action::Touch { phase: Phase::Move, x, .. } = a[1] else { panic!() };
        assert!(x < 0.5);
    }

    #[test]
    fn a_scroll_out_of_travel_lifts_at_once() {
        let mut tr = t();
        let a = tr.handle(InputEvent::Wheel(100), Instant::now());
        assert!(matches!(a[..], [Action::Touch { phase: Phase::Start, .. }, Action::Touch { phase: Phase::Move, .. }, Action::Touch { phase: Phase::End, .. }]));
        assert_eq!(tr.deadline(), None);
    }

    #[test]
    fn a_click_lifts_the_scroll_finger_first() {
        let mut tr = t();
        let now = Instant::now();
        tr.handle(InputEvent::Wheel(1), now);
        let a = tr.handle(InputEvent::MouseButtonDown(MouseButton::Left), now);
        assert!(matches!(a[..], [Action::Touch { phase: Phase::End, .. }, Action::Touch { phase: Phase::Start, .. }]));
        assert!(tr.handle(InputEvent::Wheel(1), now).is_empty(), "no scrolling while the finger is down");
    }

    #[test]
    fn side_buttons_are_home() {
        let mut tr = t();
        let now = Instant::now();
        assert_eq!(tr.handle(InputEvent::MouseButtonDown(MouseButton::X1), now), vec![Action::Button { page: 0x0C, usage: 0x40, down: true }]);
        assert_eq!(tr.handle(InputEvent::MouseButtonUp(MouseButton::X1), now), vec![Action::Button { page: 0x0C, usage: 0x40, down: false }]);
        assert!(tr.handle(InputEvent::MouseButtonDown(MouseButton::Right), now).is_empty());
    }

    #[test]
    fn release_all_lifts_everything() {
        let mut tr = t();
        let now = Instant::now();
        tr.handle(InputEvent::KeyDown(KeyId::new(VK_LSHIFT, false)), now);
        tr.handle(InputEvent::KeyDown(KeyId::new(VK_A, false)), now);
        tr.handle(InputEvent::MouseButtonDown(MouseButton::Middle), now);
        tr.handle(InputEvent::MouseButtonDown(MouseButton::Left), now);
        let a = tr.handle(InputEvent::ReleaseAll, now);
        assert_eq!(
            a,
            vec![
                Action::Key { usage: 0x04, down: false },
                Action::Key { usage: 0xE1, down: false },
                Action::Button { page: 0x0C, usage: 0x40, down: false },
                Action::Touch { phase: Phase::End, x: 0.5, y: 0.5 },
            ]
        );
        assert!(tr.release_all().is_empty());
    }

    #[test]
    fn disabled_keyboard_and_mouse_send_nothing() {
        let mut tr = Translator::new(Tuning::default(), false, false);
        let now = Instant::now();
        assert!(tr.handle(InputEvent::KeyDown(KeyId::new(VK_A, false)), now).is_empty());
        assert!(tr.handle(InputEvent::MouseButtonDown(MouseButton::Left), now).is_empty());
        assert!(tr.handle(InputEvent::Wheel(1), now).is_empty());
    }

    #[test]
    fn folding_keeps_only_the_last_move_of_a_run() {
        let mv = |x| Action::Touch { phase: Phase::Move, x, y: 0.5 };
        let key = Action::Key { usage: 4, down: true };
        assert_eq!(fold_moves(vec![mv(0.1), mv(0.2), key, mv(0.3), mv(0.4)]), vec![mv(0.2), key, mv(0.4)]);
    }
}
