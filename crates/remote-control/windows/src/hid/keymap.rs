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
    pub const CANCEL: u16 = 0x03; // Ctrl+Pause
    pub const BACK: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const CLEAR: u16 = 0x0C; // keypad 5 without Num Lock
    pub const RETURN: u16 = 0x0D;
    pub const PAUSE: u16 = 0x13;
    pub const CAPITAL: u16 = 0x14;
    pub const KANA_HANGUL: u16 = 0x15;
    pub const KANJI_HANJA: u16 = 0x19;
    pub const ESCAPE: u16 = 0x1B;
    pub const CONVERT: u16 = 0x1C;
    pub const NONCONVERT: u16 = 0x1D;
    pub const SPACE: u16 = 0x20;
    pub const PRIOR: u16 = 0x21; // Page Up
    pub const NEXT: u16 = 0x22; // Page Down
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const SELECT: u16 = 0x29;
    pub const EXECUTE: u16 = 0x2B;
    pub const SNAPSHOT: u16 = 0x2C; // Print Screen
    pub const INSERT: u16 = 0x2D;
    pub const DELETE: u16 = 0x2E;
    pub const HELP: u16 = 0x2F;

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
    pub const OEM_NEC_EQUAL: u16 = 0x92; // keypad =

    pub const LSHIFT: u16 = 0xA0;
    pub const RSHIFT: u16 = 0xA1;
    pub const LCONTROL: u16 = 0xA2;
    pub const RCONTROL: u16 = 0xA3;
    pub const LMENU: u16 = 0xA4; // Left Alt
    pub const RMENU: u16 = 0xA5; // Right Alt

    pub const BROWSER_BACK: u16 = 0xA6;
    pub const BROWSER_FORWARD: u16 = 0xA7;
    pub const BROWSER_REFRESH: u16 = 0xA8;
    pub const BROWSER_STOP: u16 = 0xA9;
    pub const BROWSER_SEARCH: u16 = 0xAA;
    pub const BROWSER_FAVORITES: u16 = 0xAB;
    pub const BROWSER_HOME: u16 = 0xAC;
    pub const VOLUME_MUTE: u16 = 0xAD;
    pub const VOLUME_DOWN: u16 = 0xAE;
    pub const VOLUME_UP: u16 = 0xAF;
    pub const MEDIA_NEXT_TRACK: u16 = 0xB0;
    pub const MEDIA_PREV_TRACK: u16 = 0xB1;
    pub const MEDIA_STOP: u16 = 0xB2;
    pub const MEDIA_PLAY_PAUSE: u16 = 0xB3;
    pub const LAUNCH_MAIL: u16 = 0xB4;
    pub const LAUNCH_MEDIA_SELECT: u16 = 0xB5;
    pub const LAUNCH_APP1: u16 = 0xB6;
    pub const LAUNCH_APP2: u16 = 0xB7;

    pub const OEM_1: u16 = 0xBA; // ;:
    pub const OEM_PLUS: u16 = 0xBB; // =+
    pub const OEM_COMMA: u16 = 0xBC; // ,<
    pub const OEM_MINUS: u16 = 0xBD; // -_
    pub const OEM_PERIOD: u16 = 0xBE; // .>
    pub const OEM_2: u16 = 0xBF; // /?
    pub const OEM_3: u16 = 0xC0; // `~
    pub const ABNT_C1: u16 = 0xC1; // Brazilian /?
    pub const ABNT_C2: u16 = 0xC2; // Brazilian keypad .
    pub const OEM_4: u16 = 0xDB; // [{
    pub const OEM_5: u16 = 0xDC; // \|
    pub const OEM_6: u16 = 0xDD; // ]}
    pub const OEM_7: u16 = 0xDE; // '"
    pub const OEM_102: u16 = 0xE2; // ISO <> next to Left Shift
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
        vk::BROWSER_HOME => consumer::AC_HOME,
        vk::BROWSER_SEARCH => consumer::AC_SEARCH,
        vk::BROWSER_BACK => consumer::AC_BACK,
        vk::BROWSER_FORWARD => consumer::AC_FORWARD,
        vk::BROWSER_STOP => consumer::AC_STOP,
        vk::BROWSER_REFRESH => consumer::AC_REFRESH,
        vk::BROWSER_FAVORITES => consumer::AC_BOOKMARKS,
        vk::LAUNCH_MAIL => consumer::AL_EMAIL,
        vk::LAUNCH_MEDIA_SELECT => consumer::AL_MEDIA_SELECT,
        vk::LAUNCH_APP1 => consumer::AL_FILE_BROWSER,
        vk::LAUNCH_APP2 => consumer::AL_CALCULATOR,
        _ => return None,
    })
}

/// Keys whose scan code Windows reports oddly (Pause and Num Lock share 0x45, Print Screen is
/// 0x54 with Alt): the VK is the reliable name.
fn vk_override(vk: u16) -> Option<u8> {
    Some(match vk {
        vk::PAUSE | vk::CANCEL => 0x48,
        vk::NUMLOCK => 0x53,
        vk::SNAPSHOT => 0x46,
        vk::KANA_HANGUL => 0x90, // LANG1
        vk::KANJI_HANJA => 0x91, // LANG2
        _ => return None,
    })
}

/// Set 1 make code (E0 prefix as `extended`) to a Keyboard page usage: the physical key.
pub fn scan_to_usage(scan: u8, extended: bool) -> Option<u8> {
    let u = if extended {
        match scan {
            0x1C => 0x58, // keypad Enter
            0x1D => 0xE4, // right Ctrl
            0x35 => 0x54, // keypad /
            0x37 => 0x46, // Print Screen
            0x38 => 0xE6, // right Alt
            0x46 => 0x48, // Ctrl+Break
            0x47 => 0x4A, // Home
            0x48 => 0x52, // Up
            0x49 => 0x4B, // Page Up
            0x4B => 0x50, // Left
            0x4D => 0x4F, // Right
            0x4F => 0x4D, // End
            0x50 => 0x51, // Down
            0x51 => 0x4E, // Page Down
            0x52 => 0x49, // Insert
            0x53 => 0x4C, // Delete
            0x5B => 0xE3, // left Win
            0x5C => 0xE7, // right Win
            0x5D => 0x65, // Application
            0x5E => 0x66, // Power
            _ => return None,
        }
    } else {
        match scan {
            0x01 => 0x29,
            0x02..=0x0A => 0x1E + (scan - 0x02), // 1..9
            0x0B => 0x27,                        // 0
            0x0C => 0x2D,
            0x0D => 0x2E,
            0x0E => 0x2A, // Backspace
            0x0F => 0x2B, // Tab
            0x10 => 0x14, // Q
            0x11 => 0x1A,
            0x12 => 0x08,
            0x13 => 0x15,
            0x14 => 0x17,
            0x15 => 0x1C,
            0x16 => 0x18,
            0x17 => 0x0C,
            0x18 => 0x12,
            0x19 => 0x13, // P
            0x1A => 0x2F,
            0x1B => 0x30,
            0x1C => 0x28, // Enter
            0x1D => 0xE0, // left Ctrl
            0x1E => 0x04, // A
            0x1F => 0x16,
            0x20 => 0x07,
            0x21 => 0x09,
            0x22 => 0x0A,
            0x23 => 0x0B,
            0x24 => 0x0D,
            0x25 => 0x0E,
            0x26 => 0x0F, // L
            0x27 => 0x33,
            0x28 => 0x34,
            0x29 => 0x35, // ` (Hankaku/Zenkaku on JIS)
            0x2A => 0xE1, // left Shift
            0x2B => 0x31, // \ (ISO #~ sits here too)
            0x2C => 0x1D, // Z
            0x2D => 0x1B,
            0x2E => 0x06,
            0x2F => 0x19,
            0x30 => 0x05,
            0x31 => 0x11,
            0x32 => 0x10, // M
            0x33 => 0x36,
            0x34 => 0x37,
            0x35 => 0x38,
            0x36 => 0xE5, // right Shift
            0x37 => 0x55, // keypad *
            0x38 => 0xE2, // left Alt
            0x39 => 0x2C, // Space
            0x3A => 0x39, // Caps Lock
            0x3B..=0x44 => 0x3A + (scan - 0x3B), // F1..F10
            0x46 => 0x47, // Scroll Lock
            0x47 => 0x5F, // keypad 7
            0x48 => 0x60,
            0x49 => 0x61,
            0x4A => 0x56, // keypad -
            0x4B => 0x5C,
            0x4C => 0x5D,
            0x4D => 0x5E,
            0x4E => 0x57, // keypad +
            0x4F => 0x59,
            0x50 => 0x5A,
            0x51 => 0x5B,
            0x52 => 0x62, // keypad 0
            0x53 => 0x63, // keypad .
            0x54 => 0x46, // SysRq (Alt+Print Screen)
            0x56 => 0x64, // ISO \| next to left Shift
            0x57 => 0x44, // F11
            0x58 => 0x45, // F12
            0x59 => 0x67, // keypad =
            0x64..=0x6E => 0x68 + (scan - 0x64), // F13..F23
            0x70 => 0x88, // Katakana/Hiragana
            0x71 | 0xF1 => 0x91, // Hanja
            0x72 | 0xF2 => 0x90, // Hangul
            0x73 => 0x87, // JIS Ro, Brazilian /?
            0x76 => 0x73, // F24
            0x79 => 0x8A, // Henkan
            0x7B => 0x8B, // Muhenkan
            0x7D => 0x89, // Yen
            0x7E => 0x85, // Brazilian keypad .
            _ => return None,
        }
    };
    Some(u)
}

/// Without a scan code (injected keys, tests). The numpad without Num Lock reads as the
/// navigation keys here; the scan code tells them apart.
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

        vk::SCROLL => 0x47,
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
        vk::DIVIDE => 0x54,
        vk::MULTIPLY => 0x55,
        vk::SUBTRACT => 0x56,
        vk::ADD => 0x57,
        vk::NUMPAD0 => 0x62,
        0x61..=0x69 => 0x59 + (vk - 0x61) as u8, // NUMPAD1..NUMPAD9
        vk::CLEAR => 0x9C,
        vk::DECIMAL => 0x63,
        vk::OEM_102 => 0x64,
        vk::APPS => 0x65, // Application / context-menu key
        vk::OEM_NEC_EQUAL => 0x67,
        vk::EXECUTE => 0x74,
        vk::HELP => 0x75,
        vk::SELECT => 0x77,
        vk::ABNT_C2 => 0x85,
        vk::ABNT_C1 => 0x87,
        vk::CONVERT => 0x8A,
        vk::NONCONVERT => 0x8B,
        _ => return None,
    };
    Some(usage)
}

/// Keys whose character depends on the PC's layout: letters, digits and OEM punctuation.
fn is_layout_vk(vk: u16) -> bool {
    matches!(vk, 0x30..=0x39 | 0x41..=0x5A | vk::OEM_1..=vk::OEM_3 | vk::ABNT_C1 | vk::OEM_4..=0xDF | vk::OEM_102)
}

/// The usage of a modifier key (0xE0..=0xE7) as its bit in the modifier byte.
fn modifier_bit(usage: u8) -> Option<u8> {
    (0xE0..=0xE7).contains(&usage).then(|| 1 << (usage - 0xE0))
}

pub fn map_key(key: KeyId) -> KeyMapping {
    if let Some(bit) = vk_to_modifier(key.vk) {
        return KeyMapping::Modifier(bit);
    }
    if let Some(usage) = vk_to_consumer(key.vk) {
        return KeyMapping::Consumer(usage);
    }
    if let Some(u) = vk_override(key.vk) {
        return KeyMapping::Key(u);
    }
    // the scan code names the physical key only for layout keys (the phone applies its own
    // layout); everything else goes by the VK, which never mistakes an arrow or Home whose E0
    // flag went missing (injected input, remappers, some laptop keyboards) for a keypad digit
    let by_vk = vk_to_key_usage(key);
    let usage = if key.scan != 0 && (is_layout_vk(key.vk) || by_vk.is_none()) {
        scan_to_usage(key.scan, key.extended).or(by_vk)
    } else {
        by_vk
    };
    match usage {
        Some(u) => match modifier_bit(u) {
            Some(bit) => KeyMapping::Modifier(bit),
            None => KeyMapping::Key(u),
        },
        None => KeyMapping::None,
    }
}
