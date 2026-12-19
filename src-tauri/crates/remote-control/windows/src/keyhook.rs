//! The hooks' decisions without Windows: which signals a message produces and whether it is
//! swallowed. Never allocates; the tests drive it directly.

use std::time::Instant;

use crate::config::{Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use crate::hid::events::{InputEvent, KeyId, MouseButton};
use crate::signal::CaptureSignal;

// winuser.h message numbers, so this module builds everywhere.
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;

const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;

/// How long Escape is held, while input is taken exclusively, to let go of it.
pub const HOLD_TO_ESCAPE: std::time::Duration = std::time::Duration::from_millis(1000);

pub const VK_ESCAPE: u16 = 0x1B;

/// Input the system saw this long after the hooks' last call means Windows dropped them (a hook
/// that once misses `LowLevelHooksTimeout` is removed without notice): reinstall.
pub const HOOK_STALE_MS: u32 = 250;

/// `last_input` (GetLastInputInfo) and `last_hook` (the newest hook call's time) are both
/// GetTickCount based, so they wrap together.
pub fn hooks_stale(last_input: u32, last_hook: u32) -> bool {
    last_input.wrapping_sub(last_hook) as i32 > HOOK_STALE_MS as i32
}

/// The watch timer's verdict on the hooks. Input the hooks never see (touch, pen, a precision
/// touchpad's gestures, some HID devices) moves `GetLastInputInfo` too, so one stale reading is
/// not enough: the hooks are gone only if newer input arrived at the next watch and they still
/// saw none of it. Keys reaching raw input catch a dead keyboard hook sooner (`key_leaked`).
#[derive(Debug, Clone, Copy, Default)]
pub struct HookWatch {
    stale_at: Option<u32>,
}

impl HookWatch {
    pub const fn new() -> Self {
        Self { stale_at: None }
    }

    /// One watch: true to reinstall the hooks.
    pub fn tick(&mut self, last_input: u32, last_hook: u32) -> bool {
        if !hooks_stale(last_input, last_hook) {
            self.stale_at = None;
            return false;
        }
        match self.stale_at {
            Some(at) if at != last_input => {
                self.stale_at = None;
                true
            }
            Some(_) => false,
            None => {
                self.stale_at = Some(last_input);
                false
            }
        }
    }

}

/// A raw input key at message time `raw_at` that the keyboard hook (last called at `last_key_hook`)
/// did not see: the hook is called first, for the same input, with the same tick count.
pub const KEY_LEAK_MS: u32 = 100;

pub fn key_leaked(raw_at: u32, last_key_hook: u32) -> bool {
    raw_at.wrapping_sub(last_key_hook) as i32 > KEY_LEAK_MS as i32
}

/// What the capture thread does with its escape timer after a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldTimer {
    Arm,
    Disarm,
    Keep,
}

/// The Escape key's hold-to-escape timer, the only way out of the lock. Armed by the first
/// Escape down seen while input is taken exclusively (an Escape already held when the lock
/// starts arms on its next auto-repeat); auto-repeat never re-arms it, so it fires one hold
/// time after the press however fast the keyboard repeats. Disarmed on Escape's release or
/// whenever input is not taken. Other keys leave it alone, so Escape can be held with others.
#[derive(Debug, Clone, Copy, Default)]
pub struct EscHold {
    armed: bool,
}

impl EscHold {
    pub fn on_key(&mut self, vk: u16, msg: u32, capturing: bool, exclusive: bool) -> HoldTimer {
        if !(capturing && exclusive) {
            return if std::mem::take(&mut self.armed) { HoldTimer::Disarm } else { HoldTimer::Keep };
        }
        if vk != VK_ESCAPE {
            return HoldTimer::Keep;
        }
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN if !self.armed => {
                self.armed = true;
                HoldTimer::Arm
            }
            WM_KEYUP | WM_SYSKEYUP => {
                self.armed = false;
                HoldTimer::Disarm
            }
            _ => HoldTimer::Keep,
        }
    }

    /// The timer fired or the lock ended some other way.
    pub fn reset(&mut self) {
        self.armed = false;
    }
}

/// Keys that are not keys: AltGr's synthetic Left Ctrl (scan 0x21D), the E0 2A shift PS/2
/// keyboards wrap around the navigation keys, and raw input's 0xFF filler.
pub fn is_fake_key(vk: u16, scan: u32, extended: bool) -> bool {
    let ctrl = matches!(vk, VK_CONTROL | VK_LCONTROL);
    vk == 0xFF || (ctrl && scan & 0x200 != 0) || (scan & 0xFF == 0x2A && extended)
}

const VK_DELETE: u16 = 0x2E;

/// A key the phone holds: the key as forwarded (so its release maps the same), and whether the
/// hook swallowed its press. Windows never saw a swallowed press, so `GetAsyncKeyState` says such a
/// key is up however long it is held: only the hook's own release (or raw input's, when the hook
/// is gone) may let go of it.
#[derive(Debug, Clone, Copy)]
struct Held {
    key: KeyId,
    swallowed: bool,
}

/// Which held keys a resync may release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resync {
    /// Only keys Windows saw go down, whose async state is exact. Lock start, a hook reinstall,
    /// the mirror window refocused: a key the hook swallowed stays held until the hook (or raw
    /// input) sees it go up.
    Seen,
    /// Every key the async state says is up, swallowed or not. Only after the input desktop
    /// switched (the secure desktop, the lock screen): no hook saw the releases made there.
    All,
}

/// Live modifiers for the hotkey, and the keys forwarded down and not yet up.
#[derive(Debug, Clone)]
pub struct KeyState {
    pub hotkey: Hotkey,
    ctrl: bool,
    alt: bool,
    win: bool,
    lshift: bool,
    rshift: bool,
    /// By normalized VK.
    held: [Option<Held>; 256],
}

impl KeyState {
    pub fn new(hotkey: Hotkey) -> Self {
        Self { hotkey, ctrl: false, alt: false, win: false, lshift: false, rshift: false, held: [None; 256] }
    }

    /// Forgets which modifiers are down, so one whose release the hooks missed cannot fire the
    /// hotkey later. The held keys stay: [`KeyState::resync`] checks them.
    pub fn reset_modifiers(&mut self) {
        self.ctrl = false;
        self.alt = false;
        self.win = false;
        self.lshift = false;
        self.rshift = false;
    }

    /// The phone released everything (the lock ended): nothing is held any more.
    pub fn clear_held(&mut self) {
        self.held = [None; 256];
    }

    pub fn is_held(&self, vk: u16, scan: u32, extended: bool) -> bool {
        self.held[normalize_vk(vk, scan, extended) as usize & 0xFF].is_some()
    }

    /// Whether a key raw input saw (and the hook did not just see, by time) really reached Windows,
    /// so the hook is gone: a press is one only if the async state has it down now (a press the
    /// hook swallowed never sets it), a release only if the key is still held here (the hook runs
    /// first, so a release it saw has already let go of it).
    pub fn raw_key_passed(&self, vk: u16, scan: u32, extended: bool, msg: u32, async_down: bool) -> bool {
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => async_down,
            WM_KEYUP | WM_SYSKEYUP => self.is_held(vk, scan, extended),
            _ => false,
        }
    }

    /// Windows saw this key go down (raw input forwarded it and the async state has it down): its
    /// async state is exact from now on.
    pub fn mark_passed(&mut self, vk: u16, scan: u32, extended: bool) {
        let vk = normalize_vk(vk, scan, extended);
        if let Some(h) = self.held.get_mut(vk as usize & 0xFF).and_then(Option::as_mut) {
            h.swallowed = false;
        }
    }

    /// Releases on the phone the held keys `scope` covers that `is_down` (the async key state)
    /// says are up: releases lost to a dead hook, the secure desktop or the lock screen.
    pub fn resync(&mut self, scope: Resync, now: Instant, is_down: impl Fn(u16) -> bool, emit: &mut impl FnMut(CaptureSignal)) -> usize {
        let mut n = 0;
        for vk in 0..self.held.len() {
            let Some(h) = self.held[vk] else { continue };
            if h.swallowed && scope == Resync::Seen {
                continue;
            }
            if !is_down(vk as u16) {
                self.held[vk] = None;
                self.update_modifiers(vk as u16, false);
                emit(CaptureSignal::Input(InputEvent::KeyUp(h.key), now));
                n += 1;
            }
        }
        n
    }

    fn modifier_mask(&self) -> u32 {
        let mut m = 0;
        if self.ctrl {
            m |= MOD_CONTROL;
        }
        if self.alt {
            m |= MOD_ALT;
        }
        if self.lshift || self.rshift {
            m |= MOD_SHIFT;
        }
        if self.win {
            m |= MOD_WIN;
        }
        m
    }

    fn update_modifiers(&mut self, vk: u16, down: bool) {
        match vk {
            VK_LSHIFT => self.lshift = down,
            VK_RSHIFT => self.rshift = down,
            VK_LCONTROL | VK_RCONTROL => self.ctrl = down,
            VK_LMENU | VK_RMENU => self.alt = down,
            VK_LWIN | VK_RWIN => self.win = down,
            _ => {}
        }
    }

    /// One key from the `WH_KEYBOARD_LL` hook or from raw input (`vk` raw, generic modifiers
    /// allowed; `scan` the make code). Returns true to swallow it. While input is taken
    /// exclusively every key goes to the phone and none to the PC, the Windows keys, Alt+Tab
    /// and the hotkey included; only Ctrl+Alt+Del and Win+L never reach a hook.
    #[allow(clippy::too_many_arguments)]
    pub fn on_key(
        &mut self,
        vk: u16,
        scan: u32,
        extended: bool,
        msg: u32,
        capturing: bool,
        exclusive: bool,
        now: Instant,
        emit: &mut impl FnMut(CaptureSignal),
    ) -> bool {
        let fake = is_fake_key(vk, scan, extended);
        let vk = normalize_vk(vk, scan, extended);
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if (is_down || is_up) && !fake {
            self.update_modifiers(vk, is_down);
        }
        let locked = capturing && exclusive;

        // swallowed: never leaks locally or to the target
        if !locked && is_down && vk == self.hotkey.vk && self.modifier_mask() == self.hotkey.modifiers {
            emit(CaptureSignal::ToggleCapture);
            return true;
        }

        if !capturing {
            return false;
        }
        if (is_down || is_up) && !fake {
            // Ctrl+Alt+Del: Windows switches to the secure desktop, where no hook sees the
            // releases. Not the phone's: let go of everything on it now.
            if is_down && vk == VK_DELETE && self.ctrl && self.alt {
                self.clear_held();
                self.reset_modifiers();
                emit(CaptureSignal::Input(InputEvent::ReleaseAll, now));
                return exclusive;
            }
            let slot = &mut self.held[vk as usize & 0xFF];
            let key = match (is_down, *slot) {
                // the release goes out as the press did, whatever the path reported this time
                (false, Some(h)) => h.key,
                _ => KeyId::with_scan(vk, (scan & 0xFF) as u8, extended),
            };
            // a repeat keeps what the press was: the hook swallowing it now does not undo that Windows saw it
            *slot = if is_down { Some(Held { key, swallowed: exclusive && slot.is_none_or(|h| h.swallowed) }) } else { None };
            let ev = if is_down { InputEvent::KeyDown(key) } else { InputEvent::KeyUp(key) };
            emit(CaptureSignal::Input(ev, now));
        }
        exclusive
    }
}

/// One `WH_MOUSE_LL` message (motion comes from Raw Input). Returns true to swallow it.
/// Wheel deltas go out raw; the coalescer owns the step and the multiplier.
pub fn on_mouse(
    msg: u32,
    mouse_data: u32,
    capturing: bool,
    exclusive: bool,
    now: Instant,
    emit: &mut impl FnMut(CaptureSignal),
) -> bool {
    if !capturing {
        return false;
    }
    let event = match msg {
        WM_LBUTTONDOWN => Some(InputEvent::MouseButtonDown(MouseButton::Left)),
        WM_LBUTTONUP => Some(InputEvent::MouseButtonUp(MouseButton::Left)),
        WM_RBUTTONDOWN => Some(InputEvent::MouseButtonDown(MouseButton::Right)),
        WM_RBUTTONUP => Some(InputEvent::MouseButtonUp(MouseButton::Right)),
        WM_MBUTTONDOWN => Some(InputEvent::MouseButtonDown(MouseButton::Middle)),
        WM_MBUTTONUP => Some(InputEvent::MouseButtonUp(MouseButton::Middle)),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let which = (mouse_data >> 16) as u16;
            let btn = if which == 1 { MouseButton::X1 } else { MouseButton::X2 };
            if msg == WM_XBUTTONDOWN {
                Some(InputEvent::MouseButtonDown(btn))
            } else {
                Some(InputEvent::MouseButtonUp(btn))
            }
        }
        WM_MOUSEWHEEL => {
            let delta = (mouse_data >> 16) as i16 as i32;
            (delta != 0).then_some(InputEvent::WheelDelta(delta))
        }
        WM_MOUSEHWHEEL => {
            let delta = (mouse_data >> 16) as i16 as i32;
            (delta != 0).then_some(InputEvent::PanDelta(delta))
        }
        // WM_MOUSEMOVE is only swallowed (exclusive), so the local cursor stays put
        _ => None,
    };
    if let Some(ev) = event {
        emit(CaptureSignal::Input(ev, now));
    }
    exclusive
}

/// Resolve generic modifier VKs to specific left/right forms.
pub fn normalize_vk(vk: u16, scan: u32, extended: bool) -> u16 {
    match vk {
        VK_SHIFT => {
            if scan & 0xFF == 0x36 {
                VK_RSHIFT
            } else {
                VK_LSHIFT
            }
        }
        VK_CONTROL => {
            if extended {
                VK_RCONTROL
            } else {
                VK_LCONTROL
            }
        }
        VK_MENU => {
            if extended {
                VK_RMENU
            } else {
                VK_LMENU
            }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{Coalescer, Encoder};

    fn state() -> KeyState {
        KeyState::new(Hotkey::parse("Ctrl+Alt+F12").unwrap())
    }

    fn key_full(st: &mut KeyState, vk: u16, scan: u32, ext: bool, msg: u32, capturing: bool, exclusive: bool) -> (Vec<CaptureSignal>, bool) {
        let mut out = Vec::new();
        let swallow = st.on_key(vk, scan, ext, msg, capturing, exclusive, Instant::now(), &mut |s| out.push(s));
        (out, swallow)
    }

    fn key(st: &mut KeyState, vk: u16, scan: u32, msg: u32, capturing: bool, exclusive: bool) -> (Vec<CaptureSignal>, bool) {
        key_full(st, vk, scan, false, msg, capturing, exclusive)
    }

    /// Feeds (vk, scan, extended, down) through a locked `KeyState` into an encoder; returns
    /// every keyboard report and checks each key was swallowed.
    fn locked_reports(keys: &[(u16, u32, bool, bool)]) -> Vec<Vec<u8>> {
        let mut st = state();
        let mut enc = Encoder::new(true);
        let mut co = Coalescer::new(128);
        for &(vk, scan, ext, down) in keys {
            let msg = if down { WM_KEYDOWN } else { WM_KEYUP };
            let (sigs, swallow) = key_full(&mut st, vk, scan, ext, msg, true, true);
            assert!(swallow, "vk {vk:#04x} reached the PC");
            for s in sigs {
                let CaptureSignal::Input(ev, at) = s else { panic!("vk {vk:#04x}: {s:?}") };
                co.push_event_at(&mut enc, ev, at);
            }
        }
        std::iter::from_fn(|| co.drain_tick(&enc)).map(|r| r.payload).collect()
    }

    /// The space bar as the hook sees it (vk 0x20, scan 0x39) reaches the target as usage 0x2C.
    #[test]
    fn space_bar_is_forwarded_end_to_end() {
        let mut st = state();
        let mut enc = Encoder::new(false);
        let mut co = Coalescer::new(128);
        for msg in [WM_KEYDOWN, WM_KEYUP] {
            let (sigs, swallow) = key(&mut st, 0x20, 0x39, msg, true, false);
            assert!(!swallow, "shared mode never swallows");
            assert_eq!(sigs.len(), 1);
            for s in sigs {
                let CaptureSignal::Input(ev, at) = s else { panic!("not input") };
                co.push_event_at(&mut enc, ev, at);
            }
        }
        assert_eq!(co.drain_tick(&enc).unwrap().payload, vec![0, 0, 0x2C, 0, 0, 0, 0, 0]);
        assert_eq!(co.drain_tick(&enc).unwrap().payload, vec![0; 8]);
        assert!(co.drain_tick(&enc).is_none());
    }

    #[test]
    fn alt_space_as_syskey() {
        let mut st = state();
        let mut enc = Encoder::new(false);
        let mut co = Coalescer::new(128);
        for (vk, scan, msg) in [(0xA4, 0x38, WM_SYSKEYDOWN), (0x20, 0x39, WM_SYSKEYDOWN), (0x20, 0x39, WM_SYSKEYUP), (0xA4, 0x38, WM_KEYUP)] {
            let (sigs, sw) = key(&mut st, vk, scan, msg, true, true);
            assert!(sw);
            for s in sigs {
                if let CaptureSignal::Input(ev, _) = s {
                    co.push_event(&mut enc, ev);
                }
            }
        }
        let r: Vec<_> = std::iter::from_fn(|| co.drain_tick(&enc)).map(|r| r.payload).collect();
        assert_eq!(r[1], vec![0x04, 0, 0x2C, 0, 0, 0, 0, 0]); // LAlt + space
        assert_eq!(r.last().unwrap(), &vec![0; 8]);
    }

    /// Locked: every VK is swallowed and forwarded, the hotkey, F1, F12 and Escape included.
    #[test]
    fn locked_swallows_and_forwards_every_key() {
        for vk in 0x01u16..=0xFE {
            for msg in [WM_KEYDOWN, WM_SYSKEYDOWN, WM_KEYUP, WM_SYSKEYUP] {
                let mut st = state();
                let (sigs, sw) = key(&mut st, vk, 0, msg, true, true);
                assert!(sw, "vk {vk:#04x} msg {msg:#x}");
                assert!(matches!(sigs.as_slice(), [CaptureSignal::Input(..)]), "vk {vk:#04x}: {sigs:?}");
            }
        }
    }

    /// The Windows-handled shortcuts reach the phone as keys and never the PC.
    #[test]
    fn system_shortcuts_go_to_the_phone() {
        // Win+R, Alt+Tab, Alt+F4, Ctrl+Esc, Print Screen, Ctrl+Alt+F12 (the hotkey)
        let r = locked_reports(&[(0x5B, 0x5B, true, true), (0x52, 0x13, false, true), (0x52, 0x13, false, false), (0x5B, 0x5B, true, false)]);
        assert_eq!(r, vec![vec![0x08, 0, 0, 0, 0, 0, 0, 0], vec![0x08, 0, 0x15, 0, 0, 0, 0, 0], vec![0x08, 0, 0, 0, 0, 0, 0, 0], vec![0; 8]]);
        let r = locked_reports(&[(0xA4, 0x38, false, true), (0x09, 0x0F, false, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x04, 0, 0x2B, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0xA4, 0x38, false, true), (0x73, 0x3E, false, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x04, 0, 0x3D, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0xA2, 0x1D, false, true), (0x1B, 0x01, false, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x01, 0, 0x29, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0x2C, 0x37, true, true)]);
        assert_eq!(r.last().unwrap(), &vec![0, 0, 0x46, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0xA2, 0x1D, false, true), (0xA4, 0x38, false, true), (0x7B, 0x58, false, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x05, 0, 0x45, 0, 0, 0, 0, 0]);
    }

    /// Hook path: all eight modifiers by their own VKs.
    #[test]
    fn modifier_byte_from_the_hook() {
        let mods = [(0xA2, 0x1D, false), (0xA0, 0x2A, false), (0xA4, 0x38, false), (0x5B, 0x5B, true), (0xA3, 0x1D, true), (0xA1, 0x36, false), (0xA5, 0x38, true), (0x5C, 0x5C, true)];
        let downs: Vec<_> = mods.iter().map(|&(v, s, e)| (v, s, e, true)).collect();
        let r = locked_reports(&downs);
        let want = [0x01, 0x03, 0x07, 0x0F, 0x1F, 0x3F, 0x7F, 0xFF];
        assert_eq!(r.iter().map(|p| p[0]).collect::<Vec<_>>(), want);
    }

    /// Raw input path: generic Shift/Ctrl/Alt split by scan code and the E0 flag.
    #[test]
    fn modifier_byte_from_raw_input() {
        let mods = [(0x11, 0x1D, false), (0x10, 0x2A, false), (0x12, 0x38, false), (0x5B, 0x5B, true), (0x11, 0x1D, true), (0x10, 0x36, false), (0x12, 0x38, true), (0x5C, 0x5C, true)];
        let downs: Vec<_> = mods.iter().map(|&(v, s, e)| (v, s, e, true)).collect();
        let r = locked_reports(&downs);
        let want = [0x01, 0x03, 0x07, 0x0F, 0x1F, 0x3F, 0x7F, 0xFF];
        assert_eq!(r.iter().map(|p| p[0]).collect::<Vec<_>>(), want);
        let ups: Vec<_> = mods.iter().map(|&(v, s, e)| (v, s, e, false)).collect();
        let r = locked_reports(&[downs, ups].concat());
        assert_eq!(r.last().unwrap(), &vec![0; 8]);
    }

    /// Shift+Right arrow, Ctrl+Left, with the hook's scan codes.
    #[test]
    fn arrows_with_modifiers() {
        let r = locked_reports(&[(0xA0, 0x2A, false, true), (0x27, 0x4D, true, true), (0x27, 0x4D, true, false), (0xA0, 0x2A, false, false)]);
        assert_eq!(r[1], vec![0x02, 0, 0x4F, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0xA2, 0x1D, false, true), (0x25, 0x4B, true, true)]);
        assert_eq!(r[1], vec![0x01, 0, 0x50, 0, 0, 0, 0, 0]);
    }

    /// Every key class as the low-level hook reports it (vk, scan, LLKHF_EXTENDED): a press sends
    /// its usage in the key array with an empty modifier byte, the release clears it.
    #[test]
    fn every_key_class_through_the_hook() {
        let cases: &[(u16, u32, bool, u8)] = &[
            // letters, digits, punctuation
            (0x41, 0x1E, false, 0x04), (0x5A, 0x2C, false, 0x1D), (0x31, 0x02, false, 0x1E), (0x30, 0x0B, false, 0x27),
            (0xBD, 0x0C, false, 0x2D), (0xBA, 0x27, false, 0x33), (0xBF, 0x35, false, 0x38), (0xC0, 0x29, false, 0x35),
            // editing
            (0x0D, 0x1C, false, 0x28), (0x1B, 0x01, false, 0x29), (0x08, 0x0E, false, 0x2A), (0x09, 0x0F, false, 0x2B),
            (0x20, 0x39, false, 0x2C), (0x14, 0x3A, false, 0x39),
            // function row
            (0x70, 0x3B, false, 0x3A), (0x75, 0x40, false, 0x3F), (0x79, 0x44, false, 0x43), (0x7A, 0x57, false, 0x44),
            (0x7B, 0x58, false, 0x45), (0x7C, 0x64, false, 0x68), (0x87, 0x76, false, 0x73),
            // arrows and the navigation cluster (E0)
            (0x25, 0x4B, true, 0x50), (0x26, 0x48, true, 0x52), (0x27, 0x4D, true, 0x4F), (0x28, 0x50, true, 0x51),
            (0x2D, 0x52, true, 0x49), (0x2E, 0x53, true, 0x4C), (0x24, 0x47, true, 0x4A), (0x23, 0x4F, true, 0x4D),
            (0x21, 0x49, true, 0x4B), (0x22, 0x51, true, 0x4E),
            // the same keys with the E0 flag lost (injected or remapped): still navigation, never keypad digits
            (0x25, 0x4B, false, 0x50), (0x26, 0x48, false, 0x52), (0x27, 0x4D, false, 0x4F), (0x28, 0x50, false, 0x51),
            (0x24, 0x47, false, 0x4A), (0x23, 0x4F, false, 0x4D), (0x21, 0x49, false, 0x4B), (0x22, 0x51, false, 0x4E),
            (0x2D, 0x52, false, 0x49), (0x2E, 0x53, false, 0x4C),
            // numpad with Num Lock on
            (0x67, 0x47, false, 0x5F), (0x68, 0x48, false, 0x60), (0x64, 0x4B, false, 0x5C), (0x60, 0x52, false, 0x62),
            (0x6E, 0x53, false, 0x63), (0x6F, 0x35, true, 0x54), (0x6A, 0x37, false, 0x55), (0x6D, 0x4A, false, 0x56),
            (0x6B, 0x4E, false, 0x57), (0x0D, 0x1C, true, 0x58), (0x90, 0x45, true, 0x53),
            // system keys
            (0x2C, 0x37, true, 0x46), (0x91, 0x46, false, 0x47), (0x13, 0x45, false, 0x48), (0x5D, 0x5D, true, 0x65),
        ];
        for &(vk, scan, ext, usage) in cases {
            let r = locked_reports(&[(vk, scan, ext, true), (vk, scan, ext, false)]);
            assert_eq!(r, vec![vec![0, 0, usage, 0, 0, 0, 0, 0], vec![0; 8]], "vk {vk:#04x} scan {scan:#04x} ext {ext}");
        }
    }

    /// Modifiers only ever set bits of byte 0; the key array never holds 0xE0..=0xE7, and each
    /// modifier's release clears its own bit.
    #[test]
    fn modifiers_stay_in_the_modifier_byte_and_release_one_by_one() {
        let mods = [(0xA2, 0x1D, false, 0x01), (0xA0, 0x2A, false, 0x02), (0xA4, 0x38, false, 0x04), (0x5B, 0x5B, true, 0x08), (0xA3, 0x1D, true, 0x10), (0xA1, 0x36, false, 0x20), (0xA5, 0x38, true, 0x40), (0x5C, 0x5C, true, 0x80)];
        let mut keys: Vec<_> = mods.iter().map(|&(v, s, e, _)| (v, s, e, true)).collect();
        keys.push((0x27, 0x4D, true, true));
        keys.push((0x27, 0x4D, true, false));
        keys.extend(mods.iter().map(|&(v, s, e, _)| (v, s, e, false)));
        let r = locked_reports(&keys);
        assert_eq!(r[8], vec![0xFF, 0, 0x4F, 0, 0, 0, 0, 0], "all eight with Right arrow");
        assert_eq!(r[9], vec![0xFF, 0, 0, 0, 0, 0, 0, 0]);
        let mut byte = 0xFFu8;
        for (i, &(_, _, _, bit)) in mods.iter().enumerate() {
            byte &= !bit;
            assert_eq!(r[10 + i][0], byte, "release {i}");
        }
        for p in &r {
            assert!(p[2..].iter().all(|&u| !(0xE0..=0xE7).contains(&u)), "{p:02x?}");
        }
        assert_eq!(r.last().unwrap(), &vec![0; 8]);
    }

    /// Ctrl+Shift+Left, Cmd(Win)+Up, Alt+Shift+Down: the combos text editing on the phone uses.
    #[test]
    fn editing_combos() {
        let r = locked_reports(&[(0xA2, 0x1D, false, true), (0xA0, 0x2A, false, true), (0x25, 0x4B, true, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x03, 0, 0x50, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0x5B, 0x5B, true, true), (0x26, 0x48, true, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x08, 0, 0x52, 0, 0, 0, 0, 0]);
        let r = locked_reports(&[(0xA4, 0x38, false, true), (0xA1, 0x36, false, true), (0x28, 0x50, true, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x24, 0, 0x51, 0, 0, 0, 0, 0]);
    }

    /// Media and volume keys from the hook go out as Consumer reports (ID 3), press and release.
    #[test]
    fn media_keys_through_the_hook() {
        use crate::hid::usage::{consumer, REPORT_ID_CONSUMER};
        for (vk, usage) in [(0xAFu16, consumer::VOLUME_UP), (0xAE, consumer::VOLUME_DOWN), (0xAD, consumer::MUTE), (0xB3, consumer::PLAY_PAUSE)] {
            let mut st = state();
            let mut enc = Encoder::new(true);
            let mut co = Coalescer::new(128);
            for msg in [WM_KEYDOWN, WM_KEYUP] {
                let (sigs, sw) = key_full(&mut st, vk, 0x30, true, msg, true, true);
                assert!(sw);
                for s in sigs {
                    let CaptureSignal::Input(ev, at) = s else { panic!() };
                    co.push_event_at(&mut enc, ev, at);
                }
            }
            let r: Vec<_> = std::iter::from_fn(|| co.drain_tick(&enc)).map(|r| (r.report_id, r.payload)).collect();
            assert_eq!(r, vec![(REPORT_ID_CONSUMER, usage.to_le_bytes().to_vec()), (REPORT_ID_CONSUMER, vec![0, 0])], "vk {vk:#04x}");
        }
    }

    /// The hold-Escape state machine never touches other keys: they forward while Escape is armed.
    #[test]
    fn keys_forward_while_escape_is_held() {
        let mut h = EscHold::default();
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Arm);
        for vk in [0xA0u16, 0xA2, 0x25, 0x41] {
            assert_eq!(h.on_key(vk, WM_KEYDOWN, true, true), HoldTimer::Keep);
            assert_eq!(h.on_key(vk, WM_KEYUP, true, true), HoldTimer::Keep);
        }
        let r = locked_reports(&[(VK_ESCAPE, 0x01, false, true), (0xA0, 0x2A, false, true), (0x25, 0x4B, true, true)]);
        assert_eq!(r.last().unwrap(), &vec![0x02, 0, 0x29, 0x50, 0, 0, 0, 0]);
    }

    #[derive(Clone, Copy)]
    enum Path {
        Hook,
        Raw,
    }

    /// One locked session fed from either path, the way capture.rs does it; reports as payloads.
    struct Session {
        st: KeyState,
        enc: Encoder,
        co: Coalescer,
    }

    impl Session {
        fn new() -> Self {
            Self { st: state(), enc: Encoder::new(true), co: Coalescer::new(128) }
        }
        fn push(&mut self, sigs: Vec<CaptureSignal>) {
            for s in sigs {
                let CaptureSignal::Input(ev, at) = s else { panic!("{s:?}") };
                self.co.push_event_at(&mut self.enc, ev, at);
            }
        }
        /// `vk` as that path reports it: the hook gives left/right VKs, raw input generic ones.
        fn key(&mut self, path: Path, vk: u16, scan: u32, ext: bool, down: bool) {
            let msg = if down { WM_KEYDOWN } else { WM_KEYUP };
            let mut out = Vec::new();
            let sw = self.st.on_key(vk, scan, ext, msg, true, true, Instant::now(), &mut |s| out.push(s));
            assert!(sw);
            if let Path::Raw = path {
                self.st.mark_passed(vk, scan, ext);
            }
            self.push(out);
        }
        fn resync(&mut self, scope: Resync, down: &[u16]) -> usize {
            let mut out = Vec::new();
            let n = self.st.resync(scope, Instant::now(), |vk| down.contains(&vk), &mut |s| out.push(s));
            self.push(out);
            n
        }
        fn reports(&mut self) -> Vec<Vec<u8>> {
            std::iter::from_fn(|| self.co.drain_tick(&self.enc)).map(|r| r.payload).collect()
        }
    }

    /// Every modifier and E0 key pressed on one path and released on the other (the hook dying or
    /// coming back in between) leaves nothing held: both paths map a key the same way.
    #[test]
    fn press_and_release_on_different_paths_match() {
        // (hook vk, raw vk, scan, E0)
        let keys = [
            (0xA2, 0x11, 0x1D, false), (0xA3, 0x11, 0x1D, true), (0xA0, 0x10, 0x2A, false), (0xA1, 0x10, 0x36, false),
            (0xA4, 0x12, 0x38, false), (0xA5, 0x12, 0x38, true), (0x5B, 0x5B, 0x5B, true), (0x5C, 0x5C, 0x5C, true),
            (0x2E, 0x2E, 0x53, true), (0x6E, 0x6E, 0x53, false), (0x2D, 0x2D, 0x52, true), (0x25, 0x25, 0x4B, true),
            (0x24, 0x24, 0x47, true), (0x0D, 0x0D, 0x1C, true), (0x4C, 0x4C, 0x26, false),
        ];
        for (hook_vk, raw_vk, scan, ext) in keys {
            for (down_path, up_path) in [(Path::Hook, Path::Raw), (Path::Raw, Path::Hook), (Path::Raw, Path::Raw)] {
                let mut s = Session::new();
                let vk = |p| if let Path::Hook = p { hook_vk } else { raw_vk };
                s.key(down_path, vk(down_path), scan, ext, true);
                s.key(up_path, vk(up_path), scan, ext, false);
                let r = s.reports();
                assert_eq!(r.len(), 2, "vk {hook_vk:#04x}: {r:02x?}");
                assert_ne!(r[0], vec![0; 8], "vk {hook_vk:#04x} sent nothing");
                assert_eq!(r[1], vec![0; 8], "vk {hook_vk:#04x} stuck: {r:02x?}");
            }
        }
        // Delete and the keypad's . share make code 0x53; only E0 tells them apart
        let mut s = Session::new();
        s.key(Path::Raw, 0x2E, 0x53, true, true);
        s.key(Path::Raw, 0x6E, 0x53, false, true);
        assert_eq!(s.reports().last().unwrap(), &vec![0, 0, 0x4C, 0x63, 0, 0, 0, 0]);
    }

    /// A release reported without its scan code or E0 flag still releases what the press sent.
    #[test]
    fn release_goes_out_as_the_press_did() {
        let mut s = Session::new();
        s.key(Path::Hook, 0x2E, 0x53, true, true);
        s.key(Path::Raw, 0x2E, 0, false, false);
        assert_eq!(s.reports(), vec![vec![0, 0, 0x4C, 0, 0, 0, 0, 0], vec![0; 8]]);
    }

    /// The 2026-12-14 live run: the hook was dead (keys came from raw input) and Ctrl+Alt+Del
    /// took the secure desktop, so the releases of Ctrl, Alt and Delete never came; every later
    /// report carried `05 .. 4c`. Now the press of Delete with Ctrl+Alt lets go of everything on
    /// the phone and is not forwarded.
    #[test]
    fn ctrl_alt_del_from_raw_input_leaves_nothing_stuck() {
        let mut s = Session::new();
        let mut r = Vec::new();
        // each report goes out before the next key, as on the link
        for (vk, scan, ext, down) in [(0x12, 0x38, false, true), (0x11, 0x1D, false, true), (0x2E, 0x53, true, true), (0x4C, 0x26, false, true), (0x4C, 0x26, false, false)] {
            s.key(Path::Raw, vk, scan, ext, down);
            r.extend(s.reports());
        }
        assert_eq!(r[0], vec![0x04, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(r[1], vec![0x05, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(r[2], vec![0; 8], "released at Ctrl+Alt+Del");
        assert!(r.iter().all(|p| !p[2..].contains(&0x4C)), "Delete never forwarded: {r:02x?}");
        assert_eq!(&r[r.len() - 2..], &[vec![0, 0, 0x0F, 0, 0, 0, 0, 0], vec![0; 8]]);
        // the hook path too
        let r = locked_reports(&[(0xA2, 0x1D, false, true), (0xA4, 0x38, false, true), (0x2E, 0x53, true, true)]);
        let kbd: Vec<_> = r.iter().filter(|p| p.len() == 8).collect();
        assert_eq!(kbd.last().unwrap(), &&vec![0; 8], "{r:02x?}");
        assert!(r.iter().all(|p| p.len() != 8 || !p[2..].contains(&0x4C)));
    }

    /// Releases lost on the PC (lock screen, a dead hook) are made good by the async key state.
    #[test]
    fn resync_releases_keys_that_are_up() {
        let mut s = Session::new();
        // Ctrl and Delete seen by Windows (raw input), Shift swallowed by a live hook
        s.key(Path::Raw, 0x11, 0x1D, false, true);
        s.key(Path::Raw, 0x2E, 0x53, true, true);
        s.key(Path::Hook, 0xA0, 0x2A, false, true);
        assert_eq!(s.reports().last().unwrap(), &vec![0x03, 0, 0x4C, 0, 0, 0, 0, 0]);
        // a rehook: Ctrl still down, Delete up; Shift's async state means nothing, so it stays
        assert_eq!(s.resync(Resync::Seen, &[0xA2]), 1);
        assert_eq!(s.reports(), vec![vec![0x03, 0, 0, 0, 0, 0, 0, 0]]);
        // back from the lock screen: everything up is released, swallowed or not
        assert_eq!(s.resync(Resync::All, &[]), 2);
        assert_eq!(s.reports().last().unwrap(), &vec![0; 8]);
        assert_eq!(s.resync(Resync::All, &[]), 0, "nothing left");
    }

    /// Every way the capture thread resyncs short of a desktop switch: lock start, a hook
    /// reinstall (watch timer or a leak), the mirror window refocused. All use `Resync::Seen`.
    fn routine_resync(s: &mut Session) {
        // the async state never has a swallowed key down
        assert_eq!(s.resync(Resync::Seen, &[]), 0, "a resync released a key the hook swallowed");
    }

    /// The owner's report (2026-12-14): Shift held, a hook reinstall resynced it away and Shift+A
    /// went out as a bare A. Lock on, Shift down, reinstall plus resync, A down/up, Shift up.
    #[test]
    fn shift_survives_a_hook_reinstall() {
        let mut s = Session::new();
        routine_resync(&mut s); // lock start
        s.key(Path::Hook, 0xA0, 0x2A, false, true);
        routine_resync(&mut s); // "Windows stopped calling them"
        s.key(Path::Hook, 0x41, 0x1E, false, true);
        routine_resync(&mut s); // the mirror window refocused
        s.key(Path::Hook, 0x41, 0x1E, false, false);
        s.key(Path::Hook, 0xA0, 0x2A, false, false);
        assert_eq!(
            s.reports(),
            vec![vec![0x02, 0, 0, 0, 0, 0, 0, 0], vec![0x02, 0, 0x04, 0, 0, 0, 0, 0], vec![0x02, 0, 0, 0, 0, 0, 0, 0], vec![0; 8]],
        );
    }

    /// Ctrl, Alt, Win and their combos (left and right) held through resyncs between every key.
    #[test]
    fn modifier_combos_survive_resyncs() {
        // (modifiers as (vk, scan, E0, bit), key (vk, scan, E0, usage))
        type K = (u16, u32, bool, u8);
        let cases: &[(&[K], K)] = &[
            (&[(0xA2, 0x1D, false, 0x01)], (0x25, 0x4B, true, 0x50)),                              // Ctrl+Left
            (&[(0xA3, 0x1D, true, 0x10)], (0x43, 0x2E, false, 0x06)),                              // RCtrl+C
            (&[(0xA4, 0x38, false, 0x04)], (0x09, 0x0F, false, 0x2B)),                             // Alt+Tab
            (&[(0xA5, 0x38, true, 0x40)], (0x45, 0x12, false, 0x08)),                              // AltGr+E
            (&[(0x5B, 0x5B, true, 0x08)], (0x20, 0x39, false, 0x2C)),                              // Win+Space
            (&[(0x5C, 0x5C, true, 0x80)], (0x48, 0x23, false, 0x0B)),                              // RWin+H
            (&[(0xA2, 0x1D, false, 0x01), (0xA0, 0x2A, false, 0x02)], (0x25, 0x4B, true, 0x50)), // Ctrl+Shift+Left
            (&[(0xA4, 0x38, false, 0x04), (0xA1, 0x36, false, 0x20)], (0x28, 0x50, true, 0x51)), // Alt+RShift+Down
            (&[(0x5B, 0x5B, true, 0x08), (0xA0, 0x2A, false, 0x02)], (0x33, 0x04, false, 0x20)), // Cmd+Shift+3
            (&[(0xA2, 0x1D, false, 0x01), (0xA4, 0x38, false, 0x04), (0x5B, 0x5B, true, 0x08)], (0x26, 0x48, true, 0x52)),
        ];
        for &(mods, (kv, ks, ke, usage)) in cases {
            let mut s = Session::new();
            let mut bits = 0u8;
            let mut want = Vec::new();
            routine_resync(&mut s);
            for &(v, sc, e, bit) in mods {
                s.key(Path::Hook, v, sc, e, true);
                routine_resync(&mut s);
                bits |= bit;
                want.push(vec![bits, 0, 0, 0, 0, 0, 0, 0]);
            }
            // auto-repeat of the key, with resyncs in between
            for _ in 0..3 {
                s.key(Path::Hook, kv, ks, ke, true);
                routine_resync(&mut s);
            }
            want.push(vec![bits, 0, usage, 0, 0, 0, 0, 0]);
            s.key(Path::Hook, kv, ks, ke, false);
            routine_resync(&mut s);
            want.push(vec![bits, 0, 0, 0, 0, 0, 0, 0]);
            for &(v, sc, e, bit) in mods.iter().rev() {
                s.key(Path::Hook, v, sc, e, false);
                bits &= !bit;
                want.push(vec![bits, 0, 0, 0, 0, 0, 0, 0]);
            }
            assert_eq!(s.reports(), want, "{mods:x?} + {kv:#04x}");
        }
    }

    /// Raw input seeing a press the hook swallowed (late message time or not) is no leak: Windows
    /// never got it, so it stays swallowed and a resync keeps it. Its release, which the hook
    /// already forwarded, is no leak either.
    #[test]
    fn a_swallowed_key_seen_by_raw_input_stays_held() {
        let mut s = Session::new();
        s.key(Path::Hook, 0xA2, 0x1D, false, true);
        assert!(!s.st.raw_key_passed(0x11, 0x1D, false, WM_KEYDOWN, false), "the async state has it up");
        routine_resync(&mut s);
        s.key(Path::Hook, 0x25, 0x4B, true, true);
        assert_eq!(s.reports().last().unwrap(), &vec![0x01, 0, 0x50, 0, 0, 0, 0, 0]);
        s.key(Path::Hook, 0x25, 0x4B, true, false);
        assert!(!s.st.raw_key_passed(0x25, 0x4B, true, WM_KEYUP, false), "released by the hook already");
        assert!(s.st.raw_key_passed(0x11, 0x1D, false, WM_KEYUP, false), "a dead hook's release of a held key");
        assert!(s.st.raw_key_passed(0x41, 0x1E, false, WM_KEYDOWN, true), "a press Windows got");
    }

    /// The hook dies with Shift held: its release reaches Windows and raw input forwards it, no
    /// resync needed. A key pressed while the hook was dead (Windows saw it) is exact in the async state.
    #[test]
    fn a_dead_hook_loses_no_release() {
        let mut s = Session::new();
        s.key(Path::Hook, 0xA0, 0x2A, false, true);
        s.key(Path::Raw, 0x41, 0x1E, false, true);
        routine_resync_with(&mut s, &[0x41], 0);
        s.key(Path::Raw, 0x41, 0x1E, false, false);
        s.key(Path::Raw, 0x10, 0x2A, false, false);
        assert_eq!(s.reports(), vec![vec![0x02, 0, 0, 0, 0, 0, 0, 0], vec![0x02, 0, 0x04, 0, 0, 0, 0, 0], vec![0x02, 0, 0, 0, 0, 0, 0, 0], vec![0; 8]]);
        // a key Windows saw go down whose release went to Windows alone is released by a reinstall
        s.key(Path::Raw, 0x42, 0x30, false, true);
        routine_resync_with(&mut s, &[], 1);
        assert_eq!(s.reports().last().unwrap(), &vec![0; 8]);
    }

    fn routine_resync_with(s: &mut Session, down: &[u16], released: usize) {
        assert_eq!(s.resync(Resync::Seen, down), released);
    }

    /// A key held in shared mode is passed to Windows; once locked its repeats are swallowed, but
    /// its async state stays exact, so a resync still sees it down.
    #[test]
    fn a_key_held_from_shared_mode_keeps_its_async_state() {
        let mut st = state();
        let mut out = Vec::new();
        st.on_key(0xA0, 0x2A, false, WM_KEYDOWN, true, false, Instant::now(), &mut |s| out.push(s));
        st.on_key(0xA0, 0x2A, false, WM_KEYDOWN, true, true, Instant::now(), &mut |s| out.push(s));
        assert_eq!(st.resync(Resync::Seen, Instant::now(), |vk| vk == 0xA0, &mut |s| out.push(s)), 0);
        assert_eq!(st.resync(Resync::Seen, Instant::now(), |_| false, &mut |s| out.push(s)), 1, "released on the PC while the hook was gone");
    }

    #[test]
    fn hook_watch_needs_new_unseen_input_twice() {
        let mut w = HookWatch::new();
        assert!(!w.tick(1000, 1000), "fresh");
        // one stray input no hook sees (touch, pen): not enough
        assert!(!w.tick(2000, 1000));
        assert!(!w.tick(2000, 1000), "no newer input");
        assert!(!w.tick(2000, 1000));
        // the hooks see input again: all clear
        assert!(!w.tick(2100, 2100));
        assert!(!w.tick(3000, 2100));
        assert!(w.tick(3500, 2100), "newer input the hooks still missed");
        assert!(!w.tick(4000, 2100), "starts over after a reinstall");
        assert!(w.tick(4500, 2100));
    }

    /// The Win key held at Win+L (L never reaches a hook) is released once the desktop is back.
    #[test]
    fn win_l_leaves_no_gui_held_after_resync() {
        let mut s = Session::new();
        s.key(Path::Hook, 0x5B, 0x5B, true, true);
        assert_eq!(s.reports(), vec![vec![0x08, 0, 0, 0, 0, 0, 0, 0]]);
        assert_eq!(s.resync(Resync::All, &[]), 1);
        assert_eq!(s.reports(), vec![vec![0; 8]]);
    }

    #[test]
    fn fake_keys_are_swallowed_not_forwarded() {
        // PS/2 fake shift around a navigation key
        let r = locked_reports(&[(0xA0, 0x2A, true, true), (0x24, 0x47, true, true), (0x24, 0x47, true, false), (0xA0, 0x2A, true, false)]);
        assert_eq!(r, vec![vec![0, 0, 0x4A, 0, 0, 0, 0, 0], vec![0; 8]]);
        // AltGr: synthetic Left Ctrl, then Right Alt
        let r = locked_reports(&[(0xA2, 0x21D, false, true), (0xA5, 0x38, true, true)]);
        assert_eq!(r, vec![vec![0x40, 0, 0, 0, 0, 0, 0, 0]]);
    }

    #[test]
    fn hotkey_toggles_when_not_locked() {
        for capturing in [false, true] {
            let mut st = state();
            key(&mut st, 0xA2, 0x1D, WM_KEYDOWN, capturing, false);
            key(&mut st, 0xA4, 0x38, WM_SYSKEYDOWN, capturing, false);
            let (sigs, swallow) = key(&mut st, 0x7B, 0x58, WM_SYSKEYDOWN, capturing, false);
            assert!(swallow);
            assert!(matches!(sigs.as_slice(), [CaptureSignal::ToggleCapture]));
        }
    }

    #[test]
    fn nothing_forwarded_or_swallowed_while_off() {
        let mut st = state();
        let (sigs, swallow) = key(&mut st, 0x41, 0x1E, WM_KEYDOWN, false, true);
        assert!(sigs.is_empty() && !swallow);
        let mut out = Vec::new();
        assert!(!on_mouse(WM_LBUTTONDOWN, 0, false, true, Instant::now(), &mut |s| out.push(s)));
        assert!(out.is_empty());
    }

    /// Ctrl+Alt is just Ctrl+Alt now: the held Escape key is the only escape.
    #[test]
    fn ctrl_alt_does_not_escape() {
        let r = locked_reports(&[(0xA2, 0x1D, false, true), (0xA4, 0x38, false, true), (0xA4, 0x38, false, false), (0xA2, 0x1D, false, false)]);
        assert_eq!(r.iter().map(|p| p[0]).collect::<Vec<_>>(), vec![0x01, 0x05, 0x01, 0x00]);
    }

    /// F1 and F12 are keys, not swipes, and auto-repeat is one press.
    #[test]
    fn f1_f12_are_keys_and_repeat_is_one_press() {
        let r = locked_reports(&[(0x70, 0x3B, false, true), (0x70, 0x3B, false, true), (0x70, 0x3B, false, true), (0x70, 0x3B, false, false), (0x7B, 0x58, false, true)]);
        assert_eq!(r, vec![vec![0, 0, 0x3A, 0, 0, 0, 0, 0], vec![0; 8], vec![0, 0, 0x45, 0, 0, 0, 0, 0]]);
    }

    #[test]
    fn escape_hold_arms_once_and_ignores_repeat() {
        let mut h = EscHold::default();
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Arm);
        // auto-repeat must not restart the hold
        for _ in 0..50 {
            assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Keep);
        }
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYUP, true, true), HoldTimer::Disarm);
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Arm, "a new press arms again");
        assert_eq!(HOLD_TO_ESCAPE, std::time::Duration::from_secs(1));
    }

    #[test]
    fn escape_hold_ignores_other_keys_and_the_mouse_and_syskeys_count() {
        let mut h = EscHold::default();
        assert_eq!(h.on_key(0x41, WM_KEYDOWN, true, true), HoldTimer::Keep);
        assert_eq!(h.on_key(VK_ESCAPE, WM_SYSKEYDOWN, true, true), HoldTimer::Arm, "Alt+Esc");
        assert_eq!(h.on_key(0xA4, WM_SYSKEYUP, true, true), HoldTimer::Keep);
        assert_eq!(h.on_key(0x41, WM_KEYUP, true, true), HoldTimer::Keep, "other keys never disarm it");
        assert_eq!(h.on_key(VK_ESCAPE, WM_SYSKEYUP, true, true), HoldTimer::Disarm);
    }

    #[test]
    fn escape_hold_only_while_locked() {
        let mut h = EscHold::default();
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, false), HoldTimer::Keep, "shared");
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, false, true), HoldTimer::Keep, "off");
        // held before the lock: the next repeat after it starts arms
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Arm);
        // the lock ended some other way: the next key disarms
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, false, false), HoldTimer::Disarm);
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Arm);
        h.reset();
        assert_eq!(h.on_key(VK_ESCAPE, WM_KEYDOWN, true, true), HoldTimer::Arm, "armed again after reset");
    }

    /// Escape still reaches the phone (a tap is the phone's Escape) and never the PC.
    #[test]
    fn escape_is_forwarded_and_swallowed_while_locked() {
        let r = locked_reports(&[(VK_ESCAPE, 0x01, false, true), (VK_ESCAPE, 0x01, false, false)]);
        assert_eq!(r, vec![vec![0, 0, 0x29, 0, 0, 0, 0, 0], vec![0; 8]]);
    }

    #[test]
    fn a_raw_key_the_hook_saw_is_not_a_leak() {
        assert!(!key_leaked(1000, 1000));
        assert!(!key_leaked(1000 + KEY_LEAK_MS, 1000));
        assert!(key_leaked(1001 + KEY_LEAK_MS, 1000));
        assert!(key_leaked(5000, 0), "never called");
        assert!(!key_leaked(900, 1000));
        assert!(key_leaked(5, u32::MAX - 300), "the tick count wraps");
    }

    #[test]
    fn hooks_stale_when_input_outran_them() {
        assert!(!hooks_stale(1000, 1000));
        assert!(!hooks_stale(1000 + HOOK_STALE_MS, 1000));
        assert!(hooks_stale(1001 + HOOK_STALE_MS, 1000));
        assert!(!hooks_stale(900, 1000), "a hook call newer than the last input");
        assert!(hooks_stale(5, u32::MAX - 300), "the tick count wraps");
    }

    #[test]
    fn wheel_goes_out_raw() {
        let mut out = Vec::new();
        let data = ((-40i16) as u16 as u32) << 16;
        assert!(!on_mouse(WM_MOUSEWHEEL, data, true, false, Instant::now(), &mut |s| out.push(s)));
        assert!(matches!(out.as_slice(), [CaptureSignal::Input(InputEvent::WheelDelta(-40), _)]));
        out.clear();
        assert!(on_mouse(WM_MOUSEHWHEEL, 120 << 16, true, true, Instant::now(), &mut |s| out.push(s)));
        assert!(matches!(out.as_slice(), [CaptureSignal::Input(InputEvent::PanDelta(120), _)]));
    }
}
