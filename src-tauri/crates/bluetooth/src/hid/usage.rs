//! HID and BLE assigned numbers (Bluetooth SIG Assigned Numbers, USB HID Usage Tables).

pub const UUID_HID_SERVICE: u16 = 0x1812;
pub const UUID_HID_INFORMATION: u16 = 0x2A4A;
pub const UUID_REPORT_MAP: u16 = 0x2A4B;
pub const UUID_HID_CONTROL_POINT: u16 = 0x2A4C;
pub const UUID_REPORT: u16 = 0x2A4D;
pub const UUID_PROTOCOL_MODE: u16 = 0x2A4E;
pub const UUID_BOOT_KEYBOARD_INPUT: u16 = 0x2A22;
pub const UUID_BOOT_KEYBOARD_OUTPUT: u16 = 0x2A32;
pub const UUID_BOOT_MOUSE_INPUT: u16 = 0x2A33;
pub const UUID_REPORT_REFERENCE: u16 = 0x2908; // descriptor
pub const UUID_CCCD: u16 = 0x2902; // descriptor (managed by the OS stack)

pub const UUID_DEVICE_INFORMATION_SERVICE: u16 = 0x180A;
pub const UUID_PNP_ID: u16 = 0x2A50;
pub const UUID_MANUFACTURER_NAME: u16 = 0x2A29;
pub const UUID_MODEL_NUMBER: u16 = 0x2A24;

pub const UUID_BATTERY_SERVICE: u16 = 0x180F;
pub const UUID_BATTERY_LEVEL: u16 = 0x2A19;

pub const REPORT_TYPE_INPUT: u8 = 0x01;
pub const REPORT_TYPE_OUTPUT: u8 = 0x02;
pub const REPORT_TYPE_FEATURE: u8 = 0x03;

// must match the Report ID items in report_map.rs
pub const REPORT_ID_KEYBOARD: u8 = 0x01;
pub const REPORT_ID_MOUSE: u8 = 0x02;
pub const REPORT_ID_CONSUMER: u8 = 0x03;

/// "Human Interface Device": HID without claiming keyboard-only or mouse-only.
pub const APPEARANCE_HID_GENERIC: u16 = 0x03C0;
pub const APPEARANCE_KEYBOARD: u16 = 0x03C1;
pub const APPEARANCE_MOUSE: u16 = 0x03C2;

/// Fills all six key slots on rollover overflow.
pub const KEY_ERROR_ROLLOVER: u8 = 0x01;

pub mod consumer {
    pub const PLAY_PAUSE: u16 = 0x00CD;
    pub const SCAN_NEXT: u16 = 0x00B5;
    pub const SCAN_PREVIOUS: u16 = 0x00B6;
    pub const STOP: u16 = 0x00B7;
    pub const MUTE: u16 = 0x00E2;
    pub const VOLUME_UP: u16 = 0x00E9;
    pub const VOLUME_DOWN: u16 = 0x00EA;
    pub const AL_MEDIA_SELECT: u16 = 0x0183;
    pub const AL_EMAIL: u16 = 0x018A;
    pub const AL_CALCULATOR: u16 = 0x0192;
    pub const AL_FILE_BROWSER: u16 = 0x0194;
    pub const AC_SEARCH: u16 = 0x0221;
    pub const AC_HOME: u16 = 0x0223;
    pub const AC_BACK: u16 = 0x0224;
    pub const AC_FORWARD: u16 = 0x0225;
    pub const AC_STOP: u16 = 0x0226;
    pub const AC_REFRESH: u16 = 0x0227;
    pub const AC_BOOKMARKS: u16 = 0x022A;
}
