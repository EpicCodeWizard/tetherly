//! The HID report map (0x2A4B) and report payload lengths. Report IDs: 1 keyboard, 2 mouse,
//! 3 consumer. Notified payloads omit the Report ID byte (it is in the Report Reference).

use super::usage::{REPORT_ID_CONSUMER, REPORT_ID_KEYBOARD, REPORT_ID_MOUSE};

/// Keyboard input report payload length (excludes the Report ID byte).
pub const KEYBOARD_REPORT_LEN: usize = 8;
/// Mouse input report payload length (buttons + i16 x + i16 y + i8 wheel + i8 pan).
pub const MOUSE_REPORT_LEN: usize = 7;
pub const CONSUMER_REPORT_LEN: usize = 2;
/// Mouse Feature report (resolution multipliers) payload length.
pub const MOUSE_FEATURE_LEN: usize = 1;
/// Wheel units per notch while the host has the multiplier enabled.
pub const HIRES_MULTIPLIER: i32 = 8;

pub const BOOT_KEYBOARD_REPORT_LEN: usize = 8;
/// Boot mouse input report length: [buttons][x:i8][y:i8].
pub const BOOT_MOUSE_REPORT_LEN: usize = 3;

#[rustfmt::skip]
const KEYBOARD_COLLECTION: &[u8] = &[
    0x05, 0x01,             // Usage Page (Generic Desktop)
    0x09, 0x06,             // Usage (Keyboard)
    0xA1, 0x01,             // Collection (Application)
    0x85, REPORT_ID_KEYBOARD, //   Report ID (1)
    0x75, 0x01,             //   Report Size (1)
    0x95, 0x08,             //   Report Count (8)
    0x05, 0x07,             //   Usage Page (Keyboard/Keypad)
    0x19, 0xE0,             //   Usage Minimum (0xE0 = Left Control)
    0x29, 0xE7,             //   Usage Maximum (0xE7 = Right GUI)
    0x15, 0x00,             //   Logical Minimum (0)
    0x25, 0x01,             //   Logical Maximum (1)
    0x81, 0x02,             //   Input (Data,Var,Abs) — modifiers
    0x95, 0x01,             //   Report Count (1)
    0x75, 0x08,             //   Report Size (8)
    0x81, 0x01,             //   Input (Const) — reserved
    // LED output report: keeps it a well-formed boot keyboard
    0x95, 0x05,             //   Report Count (5)
    0x75, 0x01,             //   Report Size (1)
    0x05, 0x08,             //   Usage Page (LEDs)
    0x19, 0x01,             //   Usage Minimum (1 = Num Lock)
    0x29, 0x05,             //   Usage Maximum (5 = Kana)
    0x91, 0x02,             //   Output (Data,Var,Abs) — 5 LED bits
    0x95, 0x01,             //   Report Count (1)
    0x75, 0x03,             //   Report Size (3)
    0x91, 0x01,             //   Output (Const) — LED padding
    // 6-key array over the full 0x00..=0xFF usage range
    0x95, 0x06,             //   Report Count (6)
    0x75, 0x08,             //   Report Size (8)
    0x15, 0x00,             //   Logical Minimum (0)
    0x26, 0xFF, 0x00,       //   Logical Maximum (255)
    0x05, 0x07,             //   Usage Page (Keyboard/Keypad)
    0x19, 0x00,             //   Usage Minimum (0)
    0x29, 0xFF,             //   Usage Maximum (255)
    0x81, 0x00,             //   Input (Data,Array) — 6 key slots
    0xC0,                   // End Collection
];

#[rustfmt::skip]
const MOUSE_COLLECTION: &[u8] = &[
    0x05, 0x01,             // Usage Page (Generic Desktop)
    0x09, 0x02,             // Usage (Mouse)
    0xA1, 0x01,             // Collection (Application)
    0x85, REPORT_ID_MOUSE,  //   Report ID (2)
    0x09, 0x01,             //   Usage (Pointer)
    0xA1, 0x00,             //   Collection (Physical)
    0x05, 0x09,             //     Usage Page (Button)
    0x19, 0x01,             //     Usage Minimum (1)
    0x29, 0x05,             //     Usage Maximum (5)
    0x15, 0x00,             //     Logical Minimum (0)
    0x25, 0x01,             //     Logical Maximum (1)
    0x95, 0x05,             //     Report Count (5)
    0x75, 0x01,             //     Report Size (1)
    0x81, 0x02,             //     Input (Data,Var,Abs) — buttons
    0x95, 0x01,             //     Report Count (1)
    0x75, 0x03,             //     Report Size (3)
    0x81, 0x03,             //     Input (Const) — 3-bit padding
    0x05, 0x01,             //     Usage Page (Generic Desktop)
    0x09, 0x30,             //     Usage (X)
    0x09, 0x31,             //     Usage (Y)
    0x16, 0x01, 0x80,       //     Logical Minimum (-32767)
    0x26, 0xFF, 0x7F,       //     Logical Maximum (32767)
    0x75, 0x10,             //     Report Size (16)
    0x95, 0x02,             //     Report Count (2)
    0x81, 0x06,             //     Input (Data,Var,Rel) — X, Y
    0x09, 0x38,             //     Usage (Wheel)
    0x15, 0x81,             //     Logical Minimum (-127)
    0x25, 0x7F,             //     Logical Maximum (127)
    0x75, 0x08,             //     Report Size (8)
    0x95, 0x01,             //     Report Count (1)
    0x81, 0x06,             //     Input (Data,Var,Rel) — Wheel
    0x05, 0x0C,             //     Usage Page (Consumer)
    0x0A, 0x38, 0x02,       //     Usage (AC Pan)
    0x15, 0x81,             //     Logical Minimum (-127)
    0x25, 0x7F,             //     Logical Maximum (127)
    0x75, 0x08,             //     Report Size (8)
    0x95, 0x01,             //     Report Count (1)
    0x81, 0x06,             //     Input (Data,Var,Rel) — AC Pan
    0xC0,                   //   End Collection (Physical)
    0xC0,                   // End Collection (Application)
];

/// Resolution Multiplier (HID Usage Tables 4.3.1) on wheel and AC Pan, as a 1-byte Feature report
/// on ID 2: bits 0-1 wheel, 2-3 pan (0 = 1x, 1 = `HIRES_MULTIPLIER`x). The host writes it to opt in.
#[rustfmt::skip]
const MOUSE_COLLECTION_HIRES: &[u8] = &[
    0x05, 0x01,             // Usage Page (Generic Desktop)
    0x09, 0x02,             // Usage (Mouse)
    0xA1, 0x01,             // Collection (Application)
    0x85, REPORT_ID_MOUSE,  //   Report ID (2)
    0x09, 0x01,             //   Usage (Pointer)
    0xA1, 0x00,             //   Collection (Physical)
    0x05, 0x09,             //     Usage Page (Button)
    0x19, 0x01,             //     Usage Minimum (1)
    0x29, 0x05,             //     Usage Maximum (5)
    0x15, 0x00,             //     Logical Minimum (0)
    0x25, 0x01,             //     Logical Maximum (1)
    0x95, 0x05,             //     Report Count (5)
    0x75, 0x01,             //     Report Size (1)
    0x81, 0x02,             //     Input (Data,Var,Abs) — buttons
    0x95, 0x01,             //     Report Count (1)
    0x75, 0x03,             //     Report Size (3)
    0x81, 0x03,             //     Input (Const) — 3-bit padding
    0x05, 0x01,             //     Usage Page (Generic Desktop)
    0x09, 0x30,             //     Usage (X)
    0x09, 0x31,             //     Usage (Y)
    0x16, 0x01, 0x80,       //     Logical Minimum (-32767)
    0x26, 0xFF, 0x7F,       //     Logical Maximum (32767)
    0x75, 0x10,             //     Report Size (16)
    0x95, 0x02,             //     Report Count (2)
    0x81, 0x06,             //     Input (Data,Var,Rel) — X, Y
    0xA1, 0x02,             //     Collection (Logical)
    0x09, 0x48,             //       Usage (Resolution Multiplier)
    0x15, 0x00,             //       Logical Minimum (0)
    0x25, 0x01,             //       Logical Maximum (1)
    0x35, 0x01,             //       Physical Minimum (1)
    0x45, HIRES_MULTIPLIER as u8, // Physical Maximum (multiplier)
    0x75, 0x02,             //       Report Size (2)
    0x95, 0x01,             //       Report Count (1)
    0xB1, 0x02,             //       Feature (Data,Var,Abs)
    0x35, 0x00,             //       Physical Minimum (0) — reset before the input
    0x45, 0x00,             //       Physical Maximum (0)
    0x09, 0x38,             //       Usage (Wheel)
    0x15, 0x81,             //       Logical Minimum (-127)
    0x25, 0x7F,             //       Logical Maximum (127)
    0x75, 0x08,             //       Report Size (8)
    0x81, 0x06,             //       Input (Data,Var,Rel) — Wheel
    0xC0,                   //     End Collection
    0xA1, 0x02,             //     Collection (Logical)
    0x09, 0x48,             //       Usage (Resolution Multiplier)
    0x15, 0x00,             //       Logical Minimum (0)
    0x25, 0x01,             //       Logical Maximum (1)
    0x35, 0x01,             //       Physical Minimum (1)
    0x45, HIRES_MULTIPLIER as u8, // Physical Maximum (multiplier)
    0x75, 0x02,             //       Report Size (2)
    0xB1, 0x02,             //       Feature (Data,Var,Abs)
    0x35, 0x00,             //       Physical Minimum (0)
    0x45, 0x00,             //       Physical Maximum (0)
    0x75, 0x04,             //       Report Size (4)
    0xB1, 0x03,             //       Feature (Const) — pad the feature byte
    0x05, 0x0C,             //       Usage Page (Consumer)
    0x0A, 0x38, 0x02,       //       Usage (AC Pan)
    0x15, 0x81,             //       Logical Minimum (-127)
    0x25, 0x7F,             //       Logical Maximum (127)
    0x75, 0x08,             //       Report Size (8)
    0x81, 0x06,             //       Input (Data,Var,Rel) — AC Pan
    0xC0,                   //     End Collection
    0xC0,                   //   End Collection (Physical)
    0xC0,                   // End Collection (Application)
];

#[rustfmt::skip]
const CONSUMER_COLLECTION: &[u8] = &[
    0x05, 0x0C,             // Usage Page (Consumer)
    0x09, 0x01,             // Usage (Consumer Control)
    0xA1, 0x01,             // Collection (Application)
    0x85, REPORT_ID_CONSUMER, //   Report ID (3)
    0x15, 0x00,             //   Logical Minimum (0)
    0x26, 0xFF, 0x03,       //   Logical Maximum (0x03FF)
    0x19, 0x00,             //   Usage Minimum (0)
    0x2A, 0xFF, 0x03,       //   Usage Maximum (0x03FF)
    0x75, 0x10,             //   Report Size (16)
    0x95, 0x01,             //   Report Count (1)
    0x81, 0x00,             //   Input (Data,Array) — one 16-bit consumer usage
    0xC0,                   // End Collection
];

/// Keyboard and mouse always; consumer only with `--consumer`.
pub fn build(enable_consumer: bool) -> Vec<u8> {
    build_with(enable_consumer, false)
}

/// `hires` picks the mouse collection with the Resolution Multiplier feature.
pub fn build_with(enable_consumer: bool, hires: bool) -> Vec<u8> {
    build_for(enable_consumer, hires, true)
}

/// `mouse` false leaves the mouse out (`--no-mouse`). With `mouse` true the map is byte for byte
/// the keyboard + mouse map modifiers worked with; the modifier byte is the same either way.
pub fn build_for(enable_consumer: bool, hires: bool, mouse: bool) -> Vec<u8> {
    let mouse = match (mouse, hires) {
        (false, _) => &[][..],
        (true, true) => MOUSE_COLLECTION_HIRES,
        (true, false) => MOUSE_COLLECTION,
    };
    let mut map = Vec::with_capacity(KEYBOARD_COLLECTION.len() + mouse.len() + CONSUMER_COLLECTION.len());
    map.extend_from_slice(KEYBOARD_COLLECTION);
    map.extend_from_slice(mouse);
    if enable_consumer {
        map.extend_from_slice(CONSUMER_COLLECTION);
    }
    map
}

pub fn hex_dump(map: &[u8]) -> String {
    let mut out = String::new();
    for (i, chunk) in map.chunks(16).enumerate() {
        out.push_str(&format!("{:04x}: ", i * 16));
        for b in chunk {
            out.push_str(&format!("{b:02x} "));
        }
        out.push('\n');
    }
    out
}
