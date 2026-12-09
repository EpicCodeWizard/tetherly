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
const VK_F1: u16 = 0x70;
const VK_F12: u16 = 0x7B;

/// Live modifiers for the hotkey and the F1/F12 press edges.
#[derive(Debug, Clone)]
pub struct KeyState {
    pub hotkey: Hotkey,
    /// F1/F12 horizontal swipe magnitude (F1 = -units left, F12 = +units right).
    pub sidescroll_units: i32,
    /// Shift+F1/Shift+F12 vertical scroll magnitude.
    pub scroll_units: i32,
    ctrl: bool,
    alt: bool,
    win: bool,
    lshift: bool,
    rshift: bool,
    f1_down: bool,
    f12_down: bool,
}

impl KeyState {
    pub fn new(hotkey: Hotkey, sidescroll_units: i32, scroll_units: i32) -> Self {
        Self {
            hotkey,
            sidescroll_units,
            scroll_units,
            ctrl: false,
            alt: false,
            win: false,
            lshift: false,
            rshift: false,
            f1_down: false,
            f12_down: false,
        }
    }

    fn shift(&self) -> bool {
        self.lshift || self.rshift
    }

    fn modifier_mask(&self) -> u32 {
        let mut m = 0;
        if self.ctrl {
            m |= MOD_CONTROL;
        }
        if self.alt {
            m |= MOD_ALT;
        }
        if self.shift() {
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

    /// One `WH_KEYBOARD_LL` message (`vk` is the raw `vkCode`). Returns true to swallow it.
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
        let vk = normalize_vk(vk, scan, extended);
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if is_down || is_up {
            self.update_modifiers(vk, is_down);
        }

        // swallowed: never leaks locally or to the target
        if is_down && vk == self.hotkey.vk && self.modifier_mask() == self.hotkey.modifiers {
            emit(CaptureSignal::ToggleCapture);
            return true;
        }

        // one scroll per physical press, never forwarded
        if capturing && (vk == VK_F1 || vk == VK_F12) {
            let is_f1 = vk == VK_F1;
            let held = if is_f1 { &mut self.f1_down } else { &mut self.f12_down };
            if is_down {
                if !*held {
                    *held = true;
                    if self.shift() {
                        let units = if is_f1 { self.scroll_units } else { -self.scroll_units };
                        tracing::debug!("[SHORTCUT] Shift+F{} -> vertical scroll {units}", if is_f1 { 1 } else { 12 });
                        // with Shift held, hosts turn wheel scroll into horizontal scroll
                        emit(CaptureSignal::Input(InputEvent::KeyUp(KeyId::new(VK_LSHIFT, false)), now));
                        emit(CaptureSignal::Input(InputEvent::KeyUp(KeyId::new(VK_RSHIFT, false)), now));
                        emit(CaptureSignal::Input(InputEvent::VertScroll(units), now));
                    } else {
                        let units = if is_f1 { -self.sidescroll_units } else { self.sidescroll_units };
                        tracing::debug!("[SHORTCUT] F{} -> horizontal scroll {units}", if is_f1 { 1 } else { 12 });
                        emit(CaptureSignal::Input(InputEvent::SideScroll(units), now));
                    }
                }
            } else if is_up {
                *held = false;
            }
            return true;
        }

        if capturing && (is_down || is_up) {
            let key = KeyId::new(vk, extended);
            let ev = if is_down { InputEvent::KeyDown(key) } else { InputEvent::KeyUp(key) };
            emit(CaptureSignal::Input(ev, now));
            return exclusive;
        }
        false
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
            if scan == 0x36 {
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
        KeyState::new(Hotkey::parse("Ctrl+Alt+F12").unwrap(), 8, 13)
    }

    fn key(st: &mut KeyState, vk: u16, scan: u32, msg: u32, capturing: bool, exclusive: bool) -> (Vec<CaptureSignal>, bool) {
        let mut out = Vec::new();
        let swallow = st.on_key(vk, scan, false, msg, capturing, exclusive, Instant::now(), &mut |s| out.push(s));
        (out, swallow)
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
        let down = co.drain_tick(&enc).unwrap();
        assert_eq!(down.payload, vec![0, 0, 0x2C, 0, 0, 0, 0, 0]);
        let up = co.drain_tick(&enc).unwrap();
        assert_eq!(up.payload, vec![0; 8]);
        assert!(co.drain_tick(&enc).is_none());
    }

    #[test]
    fn space_with_modifiers_and_alt_as_syskey() {
        let mut st = state();
        let mut enc = Encoder::new(false);
        let mut co = Coalescer::new(128);
        // Alt+Space arrives as WM_SYSKEYDOWN.
        for (vk, scan, msg) in [(0x12, 0x38, WM_SYSKEYDOWN), (0x20, 0x39, WM_SYSKEYDOWN), (0x20, 0x39, WM_SYSKEYUP), (0x12, 0x38, WM_KEYUP)] {
            let (sigs, _) = key(&mut st, vk, scan, msg, true, true);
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

    #[test]
    fn no_key_is_lost_to_the_shortcuts_or_the_hotkey() {
        // Every VK other than F1, F12 and the hotkey is forwarded while capturing.
        for vk in 0x08u16..=0xFE {
            if vk == VK_F1 || vk == VK_F12 {
                continue;
            }
            let mut st = state();
            let (sigs, _) = key(&mut st, vk, 0, WM_KEYDOWN, true, false);
            assert_eq!(sigs.len(), 1, "vk {vk:#04x}");
        }
    }

    #[test]
    fn hotkey_toggles_and_is_swallowed() {
        let mut st = state();
        key(&mut st, VK_CONTROL, 0x1D, WM_KEYDOWN, false, false);
        key(&mut st, VK_MENU, 0x38, WM_SYSKEYDOWN, false, false);
        let (sigs, swallow) = key(&mut st, VK_F12, 0x58, WM_SYSKEYDOWN, false, false);
        assert!(swallow);
        assert!(matches!(sigs.as_slice(), [CaptureSignal::ToggleCapture]));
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

    #[test]
    fn f1_is_one_swipe_per_press() {
        let mut st = state();
        let (a, sw) = key(&mut st, VK_F1, 0x3B, WM_KEYDOWN, true, false);
        assert!(sw);
        let (b, _) = key(&mut st, VK_F1, 0x3B, WM_KEYDOWN, true, false); // auto-repeat
        let (c, _) = key(&mut st, VK_F1, 0x3B, WM_KEYUP, true, false);
        assert!(matches!(a.as_slice(), [CaptureSignal::Input(InputEvent::SideScroll(-8), _)]));
        assert!(b.is_empty() && c.is_empty());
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
