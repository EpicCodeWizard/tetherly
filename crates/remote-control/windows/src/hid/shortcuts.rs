//! Windows shortcuts as iOS expects them. iOS ignores Ctrl for app shortcuts (it uses Cmd, the
//! HID GUI key) and moves by word with Option, so Ctrl+C typed on the PC did nothing on the phone.
//! A key pressed with these modifiers goes out as:
//!
//! - Ctrl+letter, digit or punctuation: Cmd+same (copy, paste, cut, undo, select all, find, ...).
//! - Ctrl+Y: Cmd+Shift+Z (redo).
//! - Ctrl+Left/Right, Ctrl+Backspace/Delete: Option+same (word move, select, delete).
//! - Home/End: Cmd+Left/Right (line start and end); Ctrl+Home/End: Cmd+Up/Down (document).
//!
//! Shift rides along in every case. Win stays Cmd and Alt stays Option, alone or with a key.
//! Ctrl with Alt (AltGr on many layouts types @, {, ...) and Ctrl+Tab are left as they are.
//!
//! The rule is picked once, when the key goes down, and applied to the live modifiers while that
//! key is held, so a release always undoes exactly what its press sent: with no key held the
//! modifiers go out as pressed, and Cmd or Option never outlives the key that brought it.

/// Modifier byte bits (Keyboard page 0xE0..=0xE7).
pub mod bit {
    pub const LCTRL: u8 = 1 << 0;
    pub const LSHIFT: u8 = 1 << 1;
    pub const LALT: u8 = 1 << 2;
    pub const LGUI: u8 = 1 << 3;
    pub const RCTRL: u8 = 1 << 4;
    pub const RSHIFT: u8 = 1 << 5;
    pub const RALT: u8 = 1 << 6;
    pub const RGUI: u8 = 1 << 7;
    pub const CTRL: u8 = LCTRL | RCTRL;
    pub const SHIFT: u8 = LSHIFT | RSHIFT;
    pub const ALT: u8 = LALT | RALT;
    pub const GUI: u8 = LGUI | RGUI;
}

/// Keyboard page usages used here.
pub mod key {
    pub const A: u8 = 0x04;
    pub const Y: u8 = 0x1C;
    pub const Z: u8 = 0x1D;
    pub const DIGIT_1: u8 = 0x1E;
    pub const DIGIT_0: u8 = 0x27;
    pub const BACKSPACE: u8 = 0x2A;
    pub const TAB: u8 = 0x2B;
    pub const MINUS: u8 = 0x2D;
    pub const SLASH: u8 = 0x38;
    pub const HOME: u8 = 0x4A;
    pub const DELETE: u8 = 0x4C;
    pub const END: u8 = 0x4D;
    pub const RIGHT: u8 = 0x4F;
    pub const LEFT: u8 = 0x50;
    pub const DOWN: u8 = 0x51;
    pub const UP: u8 = 0x52;
}

/// How a held key changes the modifiers that go out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// As pressed.
    Pass,
    /// Ctrl becomes Cmd (same side).
    CtrlToCmd,
    /// Ctrl becomes Cmd and Shift is added while Ctrl is held (redo).
    CtrlToCmdShift,
    /// Ctrl becomes Option (same side).
    CtrlToOption,
    /// Cmd is added (Home and End).
    AddCmd,
}

/// The usage to send and its rule, for `usage` pressed while `mods` (the PC's modifiers) are down.
pub fn translate(usage: u8, mods: u8) -> (u8, Rule) {
    let ctrl = mods & bit::CTRL != 0;
    let shift = mods & bit::SHIFT != 0;
    let alt = mods & bit::ALT != 0;
    let gui = mods & bit::GUI != 0;
    match usage {
        key::HOME | key::END if ctrl => (if usage == key::HOME { key::UP } else { key::DOWN }, Rule::CtrlToCmd),
        key::HOME | key::END if !alt && !gui => (if usage == key::HOME { key::LEFT } else { key::RIGHT }, Rule::AddCmd),
        key::LEFT | key::RIGHT | key::BACKSPACE | key::DELETE if ctrl && !alt => (usage, Rule::CtrlToOption),
        key::Y if ctrl && !alt && !shift => (key::Z, Rule::CtrlToCmdShift),
        u if ctrl && !alt && shortcut_key(u) => (u, Rule::CtrlToCmd),
        u => (u, Rule::Pass),
    }
}

/// Letters, digits and the punctuation keys (- = [ ] \ # ; ' ` , . /).
fn shortcut_key(u: u8) -> bool {
    (key::A..=key::DIGIT_0).contains(&u) || (key::MINUS..=key::SLASH).contains(&u)
}

/// The modifier byte to send for the PC's `mods` under `rule`.
pub fn apply(rule: Rule, mods: u8) -> u8 {
    let swap = |to_left: u8, to_right: u8| {
        let mut m = mods & !bit::CTRL;
        if mods & bit::LCTRL != 0 {
            m |= to_left;
        }
        if mods & bit::RCTRL != 0 {
            m |= to_right;
        }
        m
    };
    match rule {
        Rule::Pass => mods,
        Rule::CtrlToCmd => swap(bit::LGUI, bit::RGUI),
        Rule::CtrlToCmdShift if mods & bit::CTRL != 0 => swap(bit::LGUI, bit::RGUI) | bit::LSHIFT,
        Rule::CtrlToCmdShift => mods,
        Rule::CtrlToOption => swap(bit::LALT, bit::RALT),
        Rule::AddCmd => mods | bit::LGUI,
    }
}

#[cfg(test)]
mod tests {
    use super::bit::*;
    use super::key::*;
    use super::*;

    const C: u8 = 0x06;
    const V: u8 = 0x19;
    const X: u8 = 0x1B;
    const S: u8 = 0x16;
    const F: u8 = 0x09;
    const T: u8 = 0x17;
    const W: u8 = 0x1A;
    const COMMA: u8 = 0x36;

    fn sent(usage: u8, mods: u8) -> (u8, u8) {
        let (u, r) = translate(usage, mods);
        (u, apply(r, mods))
    }

    #[test]
    fn ctrl_shortcuts_become_cmd() {
        for k in [C, V, X, A, Z, S, F, T, W, COMMA, DIGIT_1, DIGIT_0, MINUS, SLASH] {
            assert_eq!(sent(k, LCTRL), (k, LGUI), "{k:#04x}");
            assert_eq!(sent(k, RCTRL), (k, RGUI), "{k:#04x}");
            assert_eq!(sent(k, LCTRL | LSHIFT), (k, LGUI | LSHIFT), "{k:#04x}");
        }
    }

    #[test]
    fn ctrl_y_is_redo() {
        assert_eq!(sent(Y, LCTRL), (Z, LGUI | LSHIFT));
        // Ctrl+Shift+Z is redo already: Cmd+Shift+Z
        assert_eq!(sent(Z, LCTRL | LSHIFT), (Z, LGUI | LSHIFT));
    }

    #[test]
    fn ctrl_arrows_and_deletes_move_by_word_with_option() {
        for k in [LEFT, RIGHT, BACKSPACE, DELETE] {
            assert_eq!(sent(k, LCTRL), (k, LALT), "{k:#04x}");
            assert_eq!(sent(k, LCTRL | LSHIFT), (k, LALT | LSHIFT), "{k:#04x}");
            assert_eq!(sent(k, RCTRL), (k, RALT), "{k:#04x}");
        }
        // plain arrows and Up/Down are left alone
        assert_eq!(sent(LEFT, 0), (LEFT, 0));
        assert_eq!(sent(UP, LCTRL), (UP, LCTRL));
    }

    #[test]
    fn home_and_end_go_to_the_line_or_document_edge() {
        assert_eq!(sent(HOME, 0), (LEFT, LGUI));
        assert_eq!(sent(END, 0), (RIGHT, LGUI));
        assert_eq!(sent(HOME, LSHIFT), (LEFT, LGUI | LSHIFT));
        assert_eq!(sent(END, RSHIFT), (RIGHT, LGUI | RSHIFT));
        assert_eq!(sent(HOME, LCTRL), (UP, LGUI));
        assert_eq!(sent(END, LCTRL), (DOWN, LGUI));
        assert_eq!(sent(HOME, LCTRL | LSHIFT), (UP, LGUI | LSHIFT));
        assert_eq!(sent(END, LCTRL | LSHIFT), (DOWN, LGUI | LSHIFT));
    }

    #[test]
    fn win_alt_and_altgr_pass_through() {
        assert_eq!(sent(C, LGUI), (C, LGUI));
        assert_eq!(sent(HOME, LGUI), (HOME, LGUI));
        assert_eq!(sent(0x14, LALT), (0x14, LALT));
        assert_eq!(sent(LEFT, LALT), (LEFT, LALT));
        // AltGr is LCtrl+RAlt on many layouts: Q types @ on German
        assert_eq!(sent(0x14, LCTRL | RALT), (0x14, LCTRL | RALT));
        assert_eq!(sent(TAB, LCTRL), (TAB, LCTRL));
        assert_eq!(sent(C, 0), (C, 0));
    }

    #[test]
    fn redo_shift_lasts_only_while_ctrl_does() {
        assert_eq!(apply(Rule::CtrlToCmdShift, 0), 0);
        assert_eq!(apply(Rule::CtrlToCmd, 0), 0);
        assert_eq!(apply(Rule::CtrlToOption, LSHIFT), LSHIFT);
        assert_eq!(apply(Rule::Pass, LCTRL), LCTRL);
    }
}
