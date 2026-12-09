//! The HID encoder: a pure state machine from `InputEvent`s to report payloads.
//! Payloads exclude the Report ID; `report_id` picks the characteristic to notify.

use super::events::{InputEvent, MouseButton};
use super::keymap::{map_key, KeyMapping};
use super::report_map::{CONSUMER_REPORT_LEN, KEYBOARD_REPORT_LEN, MOUSE_REPORT_LEN};
use super::usage::{KEY_ERROR_ROLLOVER, REPORT_ID_CONSUMER, REPORT_ID_KEYBOARD, REPORT_ID_MOUSE};

pub use bluetooth::hid::EncodedReport;

const KEY_SLOTS: usize = 6;

#[derive(Debug)]
pub struct Encoder {
    modifiers: u8,
    /// In press order, no duplicates.
    held_keys: Vec<u8>,
    buttons: u8,
    /// 0 = released.
    consumer: u16,
    consumer_enabled: bool,
}

impl Encoder {
    pub fn new(consumer_enabled: bool) -> Self {
        Self {
            modifiers: 0,
            held_keys: Vec::with_capacity(KEY_SLOTS + 2),
            buttons: 0,
            consumer: 0,
            consumer_enabled,
        }
    }

    pub fn keyboard_report(&self) -> EncodedReport {
        let mut payload = vec![0u8; KEYBOARD_REPORT_LEN];
        payload[0] = self.modifiers;
        if self.held_keys.len() > KEY_SLOTS {
            // rollover overflow
            for slot in payload.iter_mut().skip(2) {
                *slot = KEY_ERROR_ROLLOVER;
            }
        } else {
            for (i, &k) in self.held_keys.iter().enumerate() {
                payload[2 + i] = k;
            }
        }
        EncodedReport::new(REPORT_ID_KEYBOARD, payload)
    }

    /// Deltas are clamped to the field widths (X/Y i16, wheel/pan i8).
    pub fn mouse_report(&self, dx: i32, dy: i32, wheel: i32, pan: i32) -> EncodedReport {
        Self::mouse_report_with(self.buttons, dx, dy, wheel, pan)
    }

    /// Explicit button mask, so a report queued earlier keeps its buttons.
    pub fn mouse_report_with(buttons: u8, dx: i32, dy: i32, wheel: i32, pan: i32) -> EncodedReport {
        let x = clamp_i16(dx);
        let y = clamp_i16(dy);
        let w = clamp_i8(wheel);
        let p = clamp_i8(pan);

        let mut payload = Vec::with_capacity(MOUSE_REPORT_LEN);
        payload.push(buttons);
        payload.extend_from_slice(&x.to_le_bytes());
        payload.extend_from_slice(&y.to_le_bytes());
        payload.push(w as u8);
        payload.push(p as u8);
        debug_assert_eq!(payload.len(), MOUSE_REPORT_LEN);
        EncodedReport::new(REPORT_ID_MOUSE, payload)
    }

    pub fn consumer_report(&self) -> EncodedReport {
        let mut payload = Vec::with_capacity(CONSUMER_REPORT_LEN);
        payload.extend_from_slice(&self.consumer.to_le_bytes());
        EncodedReport::new(REPORT_ID_CONSUMER, payload)
    }

    pub fn modifiers(&self) -> u8 {
        self.modifiers
    }
    pub fn buttons(&self) -> u8 {
        self.buttons
    }
    pub fn held_key_count(&self) -> usize {
        self.held_keys.len()
    }
    pub fn consumer_usage(&self) -> u16 {
        self.consumer
    }

    fn set_modifier(&mut self, bit: u8, down: bool) -> bool {
        let before = self.modifiers;
        if down {
            self.modifiers |= bit;
        } else {
            self.modifiers &= !bit;
        }
        self.modifiers != before
    }

    /// False on auto-repeat of a held key: re-sending would double-type on the host.
    fn press_key(&mut self, usage: u8) -> bool {
        if self.held_keys.contains(&usage) {
            return false;
        }
        self.held_keys.push(usage);
        true
    }

    fn release_key(&mut self, usage: u8) -> bool {
        if let Some(pos) = self.held_keys.iter().position(|&k| k == usage) {
            self.held_keys.remove(pos);
            true
        } else {
            false
        }
    }

    fn set_button(&mut self, button: MouseButton, down: bool) -> bool {
        let before = self.buttons;
        if down {
            self.buttons |= button.bit();
        } else {
            self.buttons &= !button.bit();
        }
        self.buttons != before
    }

    /// `None` when nothing observable changed (auto-repeat, unmapped key).
    pub fn handle(&mut self, event: InputEvent) -> Option<EncodedReport> {
        match event {
            InputEvent::KeyDown(key) => match map_key(key) {
                KeyMapping::Modifier(bit) => {
                    self.set_modifier(bit, true).then(|| self.keyboard_report())
                }
                KeyMapping::Key(usage) => self.press_key(usage).then(|| self.keyboard_report()),
                KeyMapping::Consumer(usage) => self.set_consumer(usage),
                KeyMapping::None => None,
            },
            InputEvent::KeyUp(key) => match map_key(key) {
                KeyMapping::Modifier(bit) => {
                    self.set_modifier(bit, false).then(|| self.keyboard_report())
                }
                KeyMapping::Key(usage) => self.release_key(usage).then(|| self.keyboard_report()),
                KeyMapping::Consumer(_) => self.set_consumer(0),
                KeyMapping::None => None,
            },
            InputEvent::MouseButtonDown(b) => {
                self.set_button(b, true).then(|| self.mouse_report(0, 0, 0, 0))
            }
            InputEvent::MouseButtonUp(b) => {
                self.set_button(b, false).then(|| self.mouse_report(0, 0, 0, 0))
            }
            InputEvent::MouseMove { dx, dy } => {
                if dx == 0 && dy == 0 {
                    None
                } else {
                    Some(self.mouse_report(dx, dy, 0, 0))
                }
            }
            InputEvent::Wheel(w) => (w != 0).then(|| self.mouse_report(0, 0, w, 0)),
            InputEvent::Pan(p) => (p != 0).then(|| self.mouse_report(0, 0, 0, p)),
            // only the coalescer knows the step and multiplier
            InputEvent::WheelDelta(_) | InputEvent::PanDelta(_) => None,
            // normally played as glides by the coalescer
            InputEvent::SideScroll(p) => (p != 0).then(|| self.mouse_report(0, 0, 0, p)),
            InputEvent::VertScroll(w) => (w != 0).then(|| self.mouse_report(0, 0, w, 0)),
            InputEvent::Consumer(usage) => self.set_consumer(usage),
            InputEvent::ReleaseAll => {
                self.reset();
                None
            }
        }
    }

    fn set_consumer(&mut self, usage: u16) -> Option<EncodedReport> {
        if !self.consumer_enabled || self.consumer == usage {
            return None;
        }
        self.consumer = usage;
        Some(self.consumer_report())
    }

    pub fn reset(&mut self) {
        self.modifiers = 0;
        self.held_keys.clear();
        self.buttons = 0;
        self.consumer = 0;
    }

    /// Resets, then returns the all-clear report for every enabled report.
    pub fn release_all(&mut self) -> Vec<EncodedReport> {
        self.reset();
        let mut reports = vec![self.keyboard_report(), self.mouse_report(0, 0, 0, 0)];
        if self.consumer_enabled {
            reports.push(self.consumer_report());
        }
        reports
    }
}

fn clamp_i16(v: i32) -> i16 {
    // symmetric, as the report map's logical range
    v.clamp(-32767, 32767) as i16
}

fn clamp_i8(v: i32) -> i8 {
    v.clamp(-127, 127) as i8
}
