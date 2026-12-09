//! Windows VK -> HID usage (Keyboard/Keypad page 0x07), modifier bits and Consumer usages.
//! Generic modifier VKs must already be split into left/right by the capture layer.

use super::events::KeyId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMapping {
    /// Bit in the modifier byte.
    Modifier(u8),
    /// Usage for the key array.
    Key(u8),
    /// Media key, sent as a Consumer report.
    Consumer(u16),
    None,
}

// winuser.h values
mod vk {
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const RETURN: u16 = 0x0D;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1B;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21; // Page Up
    pub const NEXT: u16 = 0x22; // Page Down
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SNAPSHOT: u16 = 0x2C; // Print Screen
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;

    pub const LWIN: u16 = 0x5B;
    pub const RWIN: u16 = 0x5C;
    pub const APPS: u16 = 0x5D;

    pub const NUMPAD0: u16 = 0x60;
    pub const MULTIPLY: u16 = 0x6A;
    pub const ADD: u16 = 0x6B;
    pub const SUBTRACT: u16 = 0x6D;
    pub const DECIMAL: u16 = 0x6E;
    pub const DIVIDE: u16 = 0x6F;
    pub const F1: u16 = 0x70;
    pub const F12: u16 = 0x7B;
    pub const F13: u16 = 0x7C;
    pub const F24: u16 = 0x87;

    pub const NUMLOCK: u16 = 0x90;
    pub const SCROLL: u16 = 0x91;

    pub const LSHIFT: u16 = 0xA0;
    pub const RSHIFT: u16 = 0xA1;
    pub const LCONTROL: u16 = 0xA2;
    pub const RCONTROL: u16 = 0xA3;
    pub const LMENU: u16 = 0xA4; // Left Alt
    pub const RMENU: u16 = 0xA5; // Right Alt

    pub const VOLUME_MUTE: u16 = 0xAD;
    pub const VOLUME_DOWN: u16 = 0xAE;
    pub const VOLUME_UP: u16 = 0xAF;
    pub const MEDIA_NEXT_TRACK: u16 = 0xB0;
    pub const MEDIA_PREV_TRACK: u16 = 0xB1;
    pub const MEDIA_STOP: u16 = 0xB2;
    pub const MEDIA_PLAY_PAUSE: u16 = 0xB3;

    pub const OEM_1: u16 = 0xBA; // ;:
    pub const OEM_PLUS: u16 = 0xBB; // =+
    pub const OEM_COMMA: u16 = 0xBC; // ,<
    pub const OEM_MINUS: u16 = 0xBD; // -_
    pub const OEM_PERIOD: u16 = 0xBE; // .>
    pub const OEM_2: u16 = 0xBF; // /?
    pub const OEM_3: u16 = 0xC0; // `~
    pub const OEM_4: u16 = 0xDB; // [{
    pub const OEM_5: u16 = 0xDC; // \|
    pub const OEM_6: u16 = 0xDD; // ]}
    pub const OEM_7: u16 = 0xDE; // '"
}

mod modbit {
    pub const LCTRL: u8 = 1 << 0;
    pub const LSHIFT: u8 = 1 << 1;
    pub const LALT: u8 = 1 << 2;
    pub const LGUI: u8 = 1 << 3;
    pub const RCTRL: u8 = 1 << 4;
    pub const RSHIFT: u8 = 1 << 5;
    pub const RALT: u8 = 1 << 6;
    pub const RGUI: u8 = 1 << 7;
}

pub fn vk_to_modifier(vk: u16) -> Option<u8> {
    Some(match vk {
        vk::LCONTROL => modbit::LCTRL,
        vk::LSHIFT => modbit::LSHIFT,
        vk::LMENU => modbit::LALT,
        vk::LWIN => modbit::LGUI,
        vk::RCONTROL => modbit::RCTRL,
        vk::RSHIFT => modbit::RSHIFT,
        vk::RMENU => modbit::RALT,
        vk::RWIN => modbit::RGUI,
        _ => return None,
    })
}

pub fn vk_to_consumer(vk: u16) -> Option<u16> {
    use super::usage::consumer;
    Some(match vk {
        vk::VOLUME_MUTE => consumer::MUTE,
        vk::VOLUME_DOWN => consumer::VOLUME_DOWN,
        vk::VOLUME_UP => consumer::VOLUME_UP,
        vk::MEDIA_NEXT_TRACK => consumer::SCAN_NEXT,
        vk::MEDIA_PREV_TRACK => consumer::SCAN_PREVIOUS,
        vk::MEDIA_STOP => consumer::STOP,
        vk::MEDIA_PLAY_PAUSE => consumer::PLAY_PAUSE,
        _ => return None,
    })
}

fn vk_to_key_usage(key: KeyId) -> Option<u8> {
    let vk = key.vk;
    let usage: u8 = match vk {
        0x41..=0x5A => 0x04 + (vk - 0x41) as u8,
        0x31..=0x39 => 0x1E + (vk - 0x31) as u8,
        0x30 => 0x27,

        vk::RETURN => {
            // extended = keypad Enter
            if key.extended { 0x58 } else { 0x28 }
        }
        vk::ESCAPE => 0x29,
        vk::BACK => 0x2A,
        vk::TAB => 0x2B,
        vk::SPACE => 0x2C,
        vk::OEM_MINUS => 0x2D,
        vk::OEM_PLUS => 0x2E,
        vk::OEM_4 => 0x2F,
        vk::OEM_6 => 0x30,
        vk::OEM_5 => 0x31,
        vk::OEM_1 => 0x33,
        vk::OEM_7 => 0x34,
        vk::OEM_3 => 0x35,
        vk::OEM_COMMA => 0x36,
        vk::OEM_PERIOD => 0x37,
        vk::OEM_2 => 0x38,
        vk::CAPITAL => 0x39,

        vk::F1..=vk::F12 => 0x3A + (vk - vk::F1) as u8,
        vk::F13..=vk::F24 => 0x68 + (vk - vk::F13) as u8,

        vk::SNAPSHOT => 0x46,
        vk::SCROLL => 0x47,
        vk::PAUSE => 0x48,
        vk::INSERT => 0x49,
        vk::HOME => 0x4A,
        vk::PRIOR => 0x4B,
        vk::DELETE => 0x4C,
        vk::END => 0x4D,
        vk::NEXT => 0x4E,
        vk::RIGHT => 0x4F,
        vk::LEFT => 0x50,
        vk::DOWN => 0x51,
        vk::UP => 0x52,
        vk::NUMLOCK => 0x53,
        vk::DIVIDE => 0x54,
        vk::MULTIPLY => 0x55,
        vk::SUBTRACT => 0x56,
        vk::ADD => 0x57,
        vk::NUMPAD0 => 0x62,
        0x61..=0x69 => 0x59 + (vk - 0x61) as u8, // NUMPAD1..NUMPAD9
        vk::DECIMAL => 0x63,
        vk::APPS => 0x65, // Application / context-menu key
        _ => return None,
    };
    Some(usage)
}

pub fn map_key(key: KeyId) -> KeyMapping {
    if let Some(bit) = vk_to_modifier(key.vk) {
        return KeyMapping::Modifier(bit);
    }
    if let Some(usage) = vk_to_consumer(key.vk) {
        return KeyMapping::Consumer(usage);
    }
    match vk_to_key_usage(key) {
        Some(u) => KeyMapping::Key(u),
        None => KeyMapping::None,
    }
}
