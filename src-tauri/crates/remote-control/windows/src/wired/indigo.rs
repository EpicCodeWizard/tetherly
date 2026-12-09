//! `com.apple.coredevice.hid.indigo`: one-way RemoteXPC events served by `dtuhidd` from the
//! Xcode 27 Developer Disk Image. Each message is `{messageType, payload, featureIdentifier}`.
//! Layouts follow pymobiledevice3 (`remote/core_device/hid_service.py`) and jkcoxson/idevice
//! (`services/core_device/hid.rs`), both decoded from Xcode Device Hub sessions.

use idevice::xpc::{Dictionary, XPCObject};

use super::input::{Action, Phase};

pub const SERVICE: &str = "com.apple.coredevice.hid.indigo";

const BUTTON_DOWN: u64 = 1;
const BUTTON_UP: u64 = 2;

pub const DIGITIZER_START: u64 = 0;
pub const DIGITIZER_POSITION: u64 = 1;
pub const DIGITIZER_END: u64 = 2;

const EDGE_NONE: u64 = 0;
const TARGET_MAIN_SCREEN: u64 = 0;

fn envelope(message_type: &str, feature: &str, payload: Dictionary) -> Dictionary {
    let mut m = Dictionary::new();
    m.insert("messageType".into(), XPCObject::String(message_type.into()));
    m.insert("payload".into(), XPCObject::Dictionary(payload));
    m.insert("featureIdentifier".into(), XPCObject::String(feature.into()));
    m
}

fn state(down: bool) -> XPCObject {
    XPCObject::UInt64(if down { BUTTON_DOWN } else { BUTTON_UP })
}

pub fn keyboard(usage: u8, down: bool) -> Dictionary {
    let mut p = Dictionary::new();
    p.insert("usageCode".into(), XPCObject::UInt64(usage as u64));
    p.insert("state".into(), state(down));
    envelope("IndigoKeyboardButtonEvent", "com.apple.coredevice.feature.remote.hid.keyboard", p)
}

pub fn button(page: u16, usage: u16, down: bool) -> Dictionary {
    let mut p = Dictionary::new();
    p.insert("state".into(), state(down));
    p.insert("usagePage".into(), XPCObject::UInt64(page as u64));
    p.insert("usageCode".into(), XPCObject::UInt64(usage as u64));
    envelope("IndigoButtonEvent", "com.apple.coredevice.feature.remote.hid.button", p)
}

/// One finger; x and y are 0..1 of the panel in its native orientation.
pub fn digitizer(phase: Phase, x: f64, y: f64) -> Dictionary {
    let mut point = Dictionary::new();
    point.insert("x".into(), XPCObject::Double(x.clamp(0.0, 1.0)));
    point.insert("y".into(), XPCObject::Double(y.clamp(0.0, 1.0)));
    let event_type = match phase {
        Phase::Start => DIGITIZER_START,
        Phase::Move => DIGITIZER_POSITION,
        Phase::End => DIGITIZER_END,
    };
    let mut p = Dictionary::new();
    p.insert("pointOne".into(), XPCObject::Dictionary(point));
    p.insert("eventType".into(), XPCObject::UInt64(event_type));
    p.insert("edge".into(), XPCObject::UInt64(EDGE_NONE));
    p.insert("target".into(), XPCObject::UInt64(TARGET_MAIN_SCREEN));
    envelope("IndigoDigitizerEvent", "com.apple.coredevice.feature.remote.hid.digitizer", p)
}

pub fn message(a: &Action) -> Dictionary {
    match *a {
        Action::Key { usage, down } => keyboard(usage, down),
        Action::Button { page, usage, down } => button(page, usage, down),
        Action::Touch { phase, x, y } => digitizer(phase, x, y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(d: &'a Dictionary, path: &[&str]) -> &'a XPCObject {
        let mut cur = d.get(path[0]).unwrap_or_else(|| panic!("no {}", path[0]));
        for k in &path[1..] {
            let XPCObject::Dictionary(inner) = cur else { panic!("{k}: not a dictionary") };
            cur = inner.get(*k).unwrap_or_else(|| panic!("no {k}"));
        }
        cur
    }

    #[test]
    fn keyboard_event_layout() {
        let m = keyboard(0x04, true);
        assert_eq!(get(&m, &["messageType"]), &XPCObject::String("IndigoKeyboardButtonEvent".into()));
        assert_eq!(get(&m, &["featureIdentifier"]), &XPCObject::String("com.apple.coredevice.feature.remote.hid.keyboard".into()));
        assert_eq!(get(&m, &["payload", "usageCode"]), &XPCObject::UInt64(4));
        assert_eq!(get(&m, &["payload", "state"]), &XPCObject::UInt64(1));
        assert_eq!(get(&keyboard(0xE1, false), &["payload", "state"]), &XPCObject::UInt64(2));
    }

    #[test]
    fn button_event_layout() {
        let m = button(0x0C, 0x40, true);
        assert_eq!(get(&m, &["messageType"]), &XPCObject::String("IndigoButtonEvent".into()));
        assert_eq!(get(&m, &["featureIdentifier"]), &XPCObject::String("com.apple.coredevice.feature.remote.hid.button".into()));
        assert_eq!(get(&m, &["payload", "usagePage"]), &XPCObject::UInt64(0x0C));
        assert_eq!(get(&m, &["payload", "usageCode"]), &XPCObject::UInt64(0x40));
    }

    #[test]
    fn digitizer_event_layout() {
        let m = digitizer(Phase::Move, 0.25, 1.5);
        assert_eq!(get(&m, &["messageType"]), &XPCObject::String("IndigoDigitizerEvent".into()));
        assert_eq!(get(&m, &["payload", "eventType"]), &XPCObject::UInt64(DIGITIZER_POSITION));
        assert_eq!(get(&m, &["payload", "pointOne", "x"]), &XPCObject::Double(0.25));
        assert_eq!(get(&m, &["payload", "pointOne", "y"]), &XPCObject::Double(1.0), "clamped to the panel");
        assert_eq!(get(&m, &["payload", "edge"]), &XPCObject::UInt64(0));
        assert_eq!(get(&m, &["payload", "target"]), &XPCObject::UInt64(0));
        let XPCObject::Dictionary(p) = get(&m, &["payload"]) else { panic!() };
        assert!(!p.contains_key("pointTwo"), "one finger: pointTwo is left out");
        assert_eq!(get(&digitizer(Phase::Start, 0.0, 0.0), &["payload", "eventType"]), &XPCObject::UInt64(0));
        assert_eq!(get(&digitizer(Phase::End, 0.0, 0.0), &["payload", "eventType"]), &XPCObject::UInt64(2));
    }

    #[test]
    fn actions_pick_their_message() {
        let m = message(&Action::Touch { phase: Phase::Start, x: 0.5, y: 0.5 });
        assert_eq!(get(&m, &["messageType"]), &XPCObject::String("IndigoDigitizerEvent".into()));
        let m = message(&Action::Button { page: 0x0C, usage: 0xE9, down: false });
        assert_eq!(get(&m, &["payload", "state"]), &XPCObject::UInt64(2));
    }
}
