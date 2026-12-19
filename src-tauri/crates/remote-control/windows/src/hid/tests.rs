//! Unit and property tests for the HID core.

use super::*;
use encoder::Encoder;
use events::{InputEvent, KeyId, MouseButton};
use keymap::{map_key, KeyMapping};

fn key(vk: u16) -> KeyId {
    KeyId::new(vk, false)
}
fn key_ext(vk: u16) -> KeyId {
    KeyId::new(vk, true)
}
fn kbd(enc: &mut Encoder, e: InputEvent) -> Option<encoder::EncodedReport> {
    enc.handle(e)
}

#[test]
fn letter_a_produces_usage_0x04() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::KeyDown(key(0x41))).unwrap();
    assert_eq!(r.report_id, usage::REPORT_ID_KEYBOARD);
    assert_eq!(r.payload, vec![0, 0, 0x04, 0, 0, 0, 0, 0]);
}

#[test]
fn all_letters_map_sequentially() {
    for (i, vk) in (0x41u16..=0x5A).enumerate() {
        assert_eq!(map_key(key(vk)), KeyMapping::Key(0x04 + i as u8));
    }
}

#[test]
fn digits_map_correctly() {
    for (i, vk) in (0x31u16..=0x39).enumerate() {
        assert_eq!(map_key(key(vk)), KeyMapping::Key(0x1E + i as u8));
    }
    assert_eq!(map_key(key(0x30)), KeyMapping::Key(0x27));
}

#[test]
fn left_shift_sets_modifier_bit() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::KeyDown(key(0xA0))).unwrap(); // VK_LSHIFT
    assert_eq!(r.payload[0], 0x02);
    assert_eq!(e.modifiers(), 0x02);
}

#[test]
fn right_gui_sets_high_modifier_bit() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::KeyDown(key(0x5C))).unwrap(); // VK_RWIN
    assert_eq!(r.payload[0], 0x80);
}

#[test]
fn shift_plus_a() {
    let mut e = Encoder::new(false);
    kbd(&mut e, InputEvent::KeyDown(key(0xA0))); // LShift
    let r = kbd(&mut e, InputEvent::KeyDown(key(0x41))).unwrap(); // A
    assert_eq!(r.payload, vec![0x02, 0, 0x04, 0, 0, 0, 0, 0]);
}

#[test]
fn auto_repeat_is_suppressed() {
    let mut e = Encoder::new(false);
    assert!(kbd(&mut e, InputEvent::KeyDown(key(0x41))).is_some());
    // Second key-down of the same held key: no state change, no report.
    assert!(kbd(&mut e, InputEvent::KeyDown(key(0x41))).is_none());
    assert!(kbd(&mut e, InputEvent::KeyDown(key(0x41))).is_none());
}

#[test]
fn key_release_clears_slot() {
    let mut e = Encoder::new(false);
    kbd(&mut e, InputEvent::KeyDown(key(0x41)));
    let r = kbd(&mut e, InputEvent::KeyUp(key(0x41))).unwrap();
    assert_eq!(r.payload, vec![0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(e.held_key_count(), 0);
}

#[test]
fn six_key_rollover_holds_all_six() {
    let mut e = Encoder::new(false);
    for vk in 0x41u16..=0x46 {
        kbd(&mut e, InputEvent::KeyDown(key(vk)));
    }
    let r = e.keyboard_report();
    assert_eq!(r.payload, vec![0, 0, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09]);
}

#[test]
fn seventh_key_triggers_rollover_error() {
    let mut e = Encoder::new(false);
    for vk in 0x41u16..=0x47 {
        // A..G (7 keys)
        kbd(&mut e, InputEvent::KeyDown(key(vk)));
    }
    let r = e.keyboard_report();
    // All six slots become ErrorRollOver (0x01).
    assert_eq!(r.payload, vec![0, 0, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01]);
}

#[test]
fn rollover_recovers_when_key_released() {
    let mut e = Encoder::new(false);
    for vk in 0x41u16..=0x47 {
        kbd(&mut e, InputEvent::KeyDown(key(vk)));
    }
    assert!(e.held_key_count() > 6);
    // Release one; should drop back to a normal 6-key report.
    // A..G (0x41..0x47) map to usages 0x04..0x0A; releasing A leaves B..G.
    kbd(&mut e, InputEvent::KeyUp(key(0x41))); // release A
    let r = e.keyboard_report();
    assert_eq!(r.payload, vec![0, 0, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A]);
}

#[test]
fn main_enter_vs_keypad_enter() {
    assert_eq!(map_key(key(0x0D)), KeyMapping::Key(0x28)); // Enter
    assert_eq!(map_key(key_ext(0x0D)), KeyMapping::Key(0x58)); // Keypad Enter
}

#[test]
fn function_keys() {
    for (i, vk) in (0x70u16..=0x7B).enumerate() {
        assert_eq!(map_key(key(vk)), KeyMapping::Key(0x3A + i as u8));
    }
    for (i, vk) in (0x7Cu16..=0x87).enumerate() {
        assert_eq!(map_key(key(vk)), KeyMapping::Key(0x68 + i as u8));
    }
}

#[test]
fn left_button_down_up() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::MouseButtonDown(MouseButton::Left)).unwrap();
    assert_eq!(r.report_id, usage::REPORT_ID_MOUSE);
    assert_eq!(r.payload, vec![0x01, 0, 0, 0, 0, 0, 0]);
    let r = kbd(&mut e, InputEvent::MouseButtonUp(MouseButton::Left)).unwrap();
    assert_eq!(r.payload, vec![0x00, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn all_five_buttons_have_distinct_bits() {
    let mut e = Encoder::new(false);
    for b in [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::X1,
        MouseButton::X2,
    ] {
        kbd(&mut e, InputEvent::MouseButtonDown(b));
    }
    // 5 low bits set = 0x1F
    assert_eq!(e.buttons(), 0x1F);
}

#[test]
fn mouse_move_signed_le() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::MouseMove { dx: 5, dy: -3 }).unwrap();
    // x = 5 (05 00), y = -3 (FD FF), wheel 0, pan 0
    assert_eq!(r.payload, vec![0x00, 0x05, 0x00, 0xFD, 0xFF, 0x00, 0x00]);
}

#[test]
fn mouse_move_clamps_to_i16_range() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::MouseMove { dx: 40_000, dy: -40_000 }).unwrap();
    // clamp to +32767 (FF 7F) and -32767 (01 80)
    assert_eq!(r.payload, vec![0x00, 0xFF, 0x7F, 0x01, 0x80, 0x00, 0x00]);
}

#[test]
fn mouse_move_zero_is_noop() {
    let mut e = Encoder::new(false);
    assert!(kbd(&mut e, InputEvent::MouseMove { dx: 0, dy: 0 }).is_none());
}

#[test]
fn wheel_and_pan_signed() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::Wheel(-1)).unwrap();
    assert_eq!(r.payload, vec![0x00, 0, 0, 0, 0, 0xFF, 0x00]);
    let r = kbd(&mut e, InputEvent::Pan(1)).unwrap();
    assert_eq!(r.payload, vec![0x00, 0, 0, 0, 0, 0x00, 0x01]);
}

#[test]
fn wheel_clamps_to_i8() {
    let mut e = Encoder::new(false);
    let r = kbd(&mut e, InputEvent::Wheel(500)).unwrap();
    assert_eq!(r.payload[5], 127);
}

#[test]
fn motion_preserves_button_state() {
    let mut e = Encoder::new(false);
    kbd(&mut e, InputEvent::MouseButtonDown(MouseButton::Right));
    let r = kbd(&mut e, InputEvent::MouseMove { dx: 1, dy: 1 }).unwrap();
    assert_eq!(r.payload[0], MouseButton::Right.bit());
}

#[test]
fn consumer_disabled_emits_nothing() {
    let mut e = Encoder::new(false);
    assert!(kbd(&mut e, InputEvent::Consumer(usage::consumer::VOLUME_UP)).is_none());
}

#[test]
fn consumer_volume_up_report() {
    let mut e = Encoder::new(true);
    let r = kbd(&mut e, InputEvent::Consumer(usage::consumer::VOLUME_UP)).unwrap();
    assert_eq!(r.report_id, usage::REPORT_ID_CONSUMER);
    assert_eq!(r.payload, vec![0xE9, 0x00]); // 0x00E9 LE
    let r = kbd(&mut e, InputEvent::Consumer(0)).unwrap();
    assert_eq!(r.payload, vec![0x00, 0x00]);
}

#[test]
fn media_vk_routes_to_consumer() {
    // VK_VOLUME_UP (0xAF) should classify as Consumer, not a keyboard key.
    assert_eq!(map_key(key(0xAF)), KeyMapping::Consumer(usage::consumer::VOLUME_UP));
    let mut e = Encoder::new(true);
    let r = kbd(&mut e, InputEvent::KeyDown(key(0xAF))).unwrap();
    assert_eq!(r.report_id, usage::REPORT_ID_CONSUMER);
    assert_eq!(r.payload, vec![0xE9, 0x00]);
    let r = kbd(&mut e, InputEvent::KeyUp(key(0xAF))).unwrap();
    assert_eq!(r.payload, vec![0x00, 0x00]);
}

#[test]
fn release_all_clears_everything() {
    let mut e = Encoder::new(true);
    kbd(&mut e, InputEvent::KeyDown(key(0xA2))); // LCtrl
    kbd(&mut e, InputEvent::KeyDown(key(0x41))); // A
    kbd(&mut e, InputEvent::MouseButtonDown(MouseButton::Left));
    kbd(&mut e, InputEvent::Consumer(usage::consumer::PLAY_PAUSE));

    let reports = e.release_all();
    let kbd_r = &reports[0];
    assert_eq!(kbd_r.payload, vec![0, 0, 0, 0, 0, 0, 0, 0]);
    let mouse_r = &reports[1];
    assert_eq!(mouse_r.payload, vec![0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(reports[2].payload, vec![0, 0]);
    assert_eq!(e.modifiers(), 0);
    assert_eq!(e.buttons(), 0);
    assert_eq!(e.held_key_count(), 0);
}

#[test]
fn report_map_starts_with_keyboard_collection() {
    let m = report_map::build(false);
    assert_eq!(&m[0..6], &[0x05, 0x01, 0x09, 0x06, 0xA1, 0x01]);
}

#[test]
fn consumer_collection_only_present_when_enabled() {
    let without = report_map::build(false);
    let with = report_map::build(true);
    assert!(with.len() > without.len());
}

/// Walks the report map as HID short items and sums the Input bit widths per Report ID.
fn parse_input_bits(map: &[u8]) -> (std::collections::BTreeMap<u8, u32>, i32) {
    use std::collections::BTreeMap;
    let mut i = 0usize;
    let mut report_id = 0u8;
    let mut report_size = 0u32;
    let mut report_count = 0u32;
    let mut depth = 0i32;
    let mut bits: BTreeMap<u8, u32> = BTreeMap::new();

    while i < map.len() {
        let b = map[i];
        let size = match b & 0x03 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        let mut data: u32 = 0;
        for j in 0..size {
            data |= (map[i + 1 + j] as u32) << (8 * j);
        }
        let tag_type = b & 0xFC;
        match tag_type {
            0x84 => report_id = data as u8,          // Global: Report ID
            0x74 => report_size = data,              // Global: Report Size
            0x94 => report_count = data,             // Global: Report Count
            0x80 => {
                *bits.entry(report_id).or_insert(0) += report_size * report_count; // Input
            }
            0xA0 => depth += 1,                      // Collection
            0xC0 => depth -= 1,                      // End Collection
            _ => {}
        }
        i += 1 + size;
    }
    (bits, depth)
}

#[test]
fn report_map_field_widths_are_consistent() {
    let m = report_map::build(true);
    let (bits, depth) = parse_input_bits(&m);
    assert_eq!(depth, 0, "collections must be balanced");
    assert_eq!(bits.get(&usage::REPORT_ID_KEYBOARD), Some(&64)); // 8 bytes
    assert_eq!(bits.get(&usage::REPORT_ID_MOUSE), Some(&56)); // 7 bytes
    assert_eq!(bits.get(&usage::REPORT_ID_CONSUMER), Some(&16)); // 2 bytes
    assert_eq!(report_map::KEYBOARD_REPORT_LEN * 8, 64);
    assert_eq!(report_map::MOUSE_REPORT_LEN * 8, 56);
    assert_eq!(report_map::CONSUMER_REPORT_LEN * 8, 16);
}

#[test]
fn no_duplicate_key_usages() {
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    // VK_CANCEL is Ctrl+Pause: the same key
    for vk in (0u16..=0xFF).filter(|&v| v != 0x03) {
        if let KeyMapping::Key(u) = map_key(key(vk)) {
            assert!(seen.insert(u), "duplicate HID usage 0x{u:02x} from vk 0x{vk:02x}");
        }
    }
}

#[test]
fn all_eight_modifiers_map_to_distinct_bits() {
    use std::collections::HashSet;
    let mods = [0xA0u16, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];
    let mut bits = HashSet::new();
    let mut or = 0u8;
    for vk in mods {
        if let KeyMapping::Modifier(bit) = map_key(key(vk)) {
            assert!(bits.insert(bit));
            or |= bit;
        } else {
            panic!("vk 0x{vk:02x} should be a modifier");
        }
    }
    assert_eq!(or, 0xFF, "the eight modifiers should cover all 8 bits");
}

use coalesce::Coalescer;

#[test]
fn motion_deltas_sum_into_one_report() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::MouseMove { dx: 3, dy: 0 });
    c.push_event(&mut e, InputEvent::MouseMove { dx: 4, dy: 1 });
    c.push_event(&mut e, InputEvent::MouseMove { dx: -2, dy: 0 });
    let r = c.drain_tick(&e).unwrap();
    assert_eq!(r.payload, vec![0x00, 0x05, 0x00, 0x01, 0x00, 0x00, 0x00]);
    assert!(c.drain_tick(&e).is_none());
}

/// Sum the signed pan byte (payload[6]) across all drained mouse reports.
fn drain_total_pan(c: &mut Coalescer, e: &Encoder) -> (i32, usize) {
    let mut total = 0i32;
    let mut reports = 0usize;
    while let Some(r) = c.drain_tick(e) {
        if r.report_id == usage::REPORT_ID_MOUSE {
            total += r.payload[6] as i8 as i32;
            reports += 1;
        }
    }
    (total, reports)
}

#[test]
fn side_scroll_delivers_full_units_right() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::SideScroll(50));
    let (total, _) = drain_total_pan(&mut c, &e);
    assert_eq!(total, 50); // not clamped by the touchpad smoothing cap
}

#[test]
fn side_scroll_negative_is_left() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::SideScroll(-30));
    let (total, _) = drain_total_pan(&mut c, &e);
    assert_eq!(total, -30);
}

#[test]
fn side_scroll_glide_speed_limits_per_report() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_side_rate(28.0); // smooth glide: 28 units/report
    c.push_event(&mut e, InputEvent::SideScroll(168));
    let mut per_report = Vec::new();
    while let Some(r) = c.drain_tick(&e) {
        if r.report_id == usage::REPORT_ID_MOUSE {
            per_report.push(r.payload[6] as i8 as i32);
        }
    }
    assert_eq!(per_report.iter().sum::<i32>(), 168); // full amount still delivered
    assert!(per_report.iter().all(|&p| p.abs() <= 28)); // never more than the glide step
    assert_eq!(per_report.len(), 6); // 168 / 28 = 6 reports of glide
}

#[test]
fn side_scroll_sub_unit_rate_spans_many_reports() {
    // 0.25 releases one unit about every 4 reports
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_side_rate(0.25);
    c.push_event(&mut e, InputEvent::SideScroll(10));
    let mut per_report = Vec::new();
    while let Some(r) = c.drain_tick(&e) {
        if r.report_id == usage::REPORT_ID_MOUSE {
            per_report.push(r.payload[6] as i8 as i32);
        }
    }
    assert_eq!(per_report.iter().sum::<i32>(), 10); // exact total
    assert!(per_report.iter().all(|&p| p.abs() <= 1)); // at most one notch per report
    assert!(per_report.len() >= 30, "0.25/report should span ~40 reports, got {}", per_report.len());
}

#[test]
fn vert_scroll_lands_on_wheel_axis() {
    // wheel byte (payload[5]) only, exact total
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_vert_rate(8.0);
    c.set_vert_easing(simple_easing::cubic_in_out);
    c.push_event(&mut e, InputEvent::VertScroll(40));
    let mut total = 0i32;
    while let Some(r) = c.drain_tick(&e) {
        if r.report_id == usage::REPORT_ID_MOUSE {
            total += r.payload[5] as i8 as i32; // wheel
            assert_eq!(r.payload[6], 0); // pan untouched
        }
    }
    assert_eq!(total, 40);
}

#[test]
fn side_and_vert_scroll_are_independent() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_side_rate(8.0);
    c.set_vert_rate(8.0);
    c.push_event(&mut e, InputEvent::SideScroll(-20)); // left
    c.push_event(&mut e, InputEvent::VertScroll(30)); // up
    let (mut wheel, mut pan) = (0i32, 0i32);
    while let Some(r) = c.drain_tick(&e) {
        if r.report_id == usage::REPORT_ID_MOUSE {
            wheel += r.payload[5] as i8 as i32;
            pan += r.payload[6] as i8 as i32;
        }
    }
    assert_eq!(pan, -20);
    assert_eq!(wheel, 30);
}

#[test]
fn side_scroll_easing_reaches_exact_total_and_eases() {
    // exact total, monotonic for a non-overshoot curve
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_side_rate(8.0);
    c.set_side_easing(simple_easing::quad_in_out);
    c.push_event(&mut e, InputEvent::SideScroll(168));
    let mut deltas = Vec::new();
    while let Some(r) = c.drain_tick(&e) {
        if r.report_id == usage::REPORT_ID_MOUSE {
            deltas.push(r.payload[6] as i8 as i32);
        }
    }
    assert_eq!(deltas.iter().sum::<i32>(), 168); // exact total
    assert!(deltas.iter().all(|&d| d >= 0)); // never scrolls backward
    // The middle report should move faster than the first (ease-in accel).
    let first = deltas.first().copied().unwrap_or(0);
    let mid = deltas[deltas.len() / 2];
    assert!(mid > first, "ease-in-out should accelerate: first={first} mid={mid}");
}

#[test]
fn side_scroll_large_spans_multiple_reports() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::SideScroll(300));
    let (total, reports) = drain_total_pan(&mut c, &e);
    assert_eq!(total, 300); // exact, even beyond the i8 per-report limit
    assert!(reports >= 3, "300 units must span multiple i8-limited reports");
}

#[test]
fn discrete_events_are_ordered_after_motion() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::MouseMove { dx: 10, dy: 0 });
    c.push_event(&mut e, InputEvent::KeyDown(key(0x41)));
    let r1 = c.drain_tick(&e).unwrap();
    assert_eq!(r1.report_id, usage::REPORT_ID_MOUSE);
    let r2 = c.drain_tick(&e).unwrap();
    assert_eq!(r2.report_id, usage::REPORT_ID_KEYBOARD);
    assert_eq!(r2.payload[2], 0x04);
}

#[test]
fn release_all_via_coalescer_flushes_release_reports() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::KeyDown(key(0x41)));
    c.push_event(&mut e, InputEvent::MouseButtonDown(MouseButton::Left));
    c.push_event(&mut e, InputEvent::ReleaseAll);
    let mut last_kbd = None;
    let mut last_mouse = None;
    while let Some(r) = c.drain_tick(&e) {
        match r.report_id {
            x if x == usage::REPORT_ID_KEYBOARD => last_kbd = Some(r),
            x if x == usage::REPORT_ID_MOUSE => last_mouse = Some(r),
            _ => {}
        }
    }
    assert_eq!(last_kbd.unwrap().payload, vec![0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(last_mouse.unwrap().payload, vec![0, 0, 0, 0, 0, 0, 0]);
}

use proptest::prelude::*;

/// Model of what a receiving host holds: the latest report per Report ID.
#[derive(Default)]
struct Host {
    kbd: Option<Vec<u8>>,
    mouse_buttons: Option<u8>,
}

proptest! {
    /// However presses and motion interleave, the host ends with exactly the encoder's
    /// keyboard and button state: no key is ever stranded.
    #[test]
    fn coalescer_never_strands_state(ops in prop::collection::vec(0u8..12, 0..400)) {
        let mut e = Encoder::new(false);
        let mut c = Coalescer::new(8); // small cap to force the drop policy
        let keys = [0x41u16, 0x42, 0x43, 0x44]; // A B C D
        let btns = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

        for op in &ops {
            let ev = match op {
                0..=3 => InputEvent::KeyDown(key(keys[*op as usize])),
                4..=7 => InputEvent::KeyUp(key(keys[(*op - 4) as usize])),
                8 => InputEvent::MouseButtonDown(btns[0]),
                9 => InputEvent::MouseButtonUp(btns[0]),
                10 => InputEvent::MouseButtonDown(btns[1]),
                _ => InputEvent::MouseMove { dx: 3, dy: -1 },
            };
            c.push_event(&mut e, ev);
        }

        let mut host = Host::default();
        while let Some(r) = c.drain_tick(&e) {
            if r.report_id == usage::REPORT_ID_KEYBOARD {
                host.kbd = Some(r.payload);
            } else if r.report_id == usage::REPORT_ID_MOUSE {
                host.mouse_buttons = Some(r.payload[0]);
            }
        }

        let truth_kbd = e.keyboard_report().payload;
        if let Some(h) = host.kbd {
            prop_assert_eq!(h, truth_kbd);
        } else {
            // No keyboard report ever emitted => keyboard must be idle.
            prop_assert_eq!(truth_kbd, vec![0u8; 8]);
        }
        if let Some(mb) = host.mouse_buttons {
            prop_assert_eq!(mb, e.buttons());
        } else {
            prop_assert_eq!(e.buttons(), 0);
        }
    }
}

/// Feature-report bits per Report ID (tag 0xB0).
fn parse_feature_bits(map: &[u8]) -> std::collections::BTreeMap<u8, u32> {
    let mut i = 0usize;
    let (mut id, mut size, mut count) = (0u8, 0u32, 0u32);
    let mut bits = std::collections::BTreeMap::new();
    while i < map.len() {
        let b = map[i];
        let n = match b & 0x03 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        let mut data = 0u32;
        for j in 0..n {
            data |= (map[i + 1 + j] as u32) << (8 * j);
        }
        match b & 0xFC {
            0x84 => id = data as u8,
            0x74 => size = data,
            0x94 => count = data,
            0xB0 => *bits.entry(id).or_insert(0) += size * count,
            _ => {}
        }
        i += 1 + n;
    }
    bits
}

#[test]
fn hires_map_keeps_the_input_layout_and_adds_one_feature_byte() {
    for consumer in [false, true] {
        let m = report_map::build_with(consumer, true);
        let (bits, depth) = parse_input_bits(&m);
        assert_eq!(depth, 0);
        assert_eq!(bits.get(&usage::REPORT_ID_KEYBOARD), Some(&64));
        assert_eq!(bits.get(&usage::REPORT_ID_MOUSE), Some(&56));
        let f = parse_feature_bits(&m);
        assert_eq!(f.get(&usage::REPORT_ID_MOUSE), Some(&(report_map::MOUSE_FEATURE_LEN as u32 * 8)));
        assert_eq!(f.len(), 1);
    }
    // The plain map is unchanged by the option.
    assert_eq!(report_map::build_with(false, false), report_map::build(false));
    assert!(parse_feature_bits(&report_map::build(true)).is_empty());
}

#[test]
fn hires_map_resets_physical_range_before_each_wheel() {
    let m = report_map::build_with(false, true);
    let reset = [0x35, 0x00, 0x45, 0x00];
    for usage in [[0x09u8, 0x38], [0x0A, 0x38]] {
        let at = m.windows(2).position(|w| w == usage).unwrap();
        let before = &m[..at];
        let last_reset = before.windows(4).rposition(|w| w == reset).unwrap();
        let last_set = before.windows(2).rposition(|w| w == [0x35, 0x01]).unwrap();
        assert!(last_reset > last_set, "physical range leaks into usage {usage:02x?}");
    }
}

fn wheel_of(r: &encoder::EncodedReport) -> i8 {
    r.payload[5] as i8
}

#[test]
fn wheel_delta_accumulates_sub_steps() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_scroll_steps(120, 120);
    for _ in 0..3 {
        c.push_event(&mut e, InputEvent::WheelDelta(40));
    }
    assert_eq!(wheel_of(&c.drain_tick(&e).unwrap()), 1);
    assert!(c.drain_tick(&e).is_none());
    c.push_event(&mut e, InputEvent::WheelDelta(-119));
    assert!(c.drain_tick(&e).is_none());
    c.push_event(&mut e, InputEvent::WheelDelta(-1));
    assert_eq!(wheel_of(&c.drain_tick(&e).unwrap()), -1);
}

#[test]
fn multiplier_makes_units_finer_with_the_same_distance_cap() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_scroll_steps(120, 120);
    c.set_hires(true, true);
    c.push_event(&mut e, InputEvent::WheelDelta(15)); // 1/8 notch
    assert_eq!(wheel_of(&c.drain_tick(&e).unwrap()), 1);
    // Five notches at once: capped at 2 notches (16 fine units) per report.
    c.push_event(&mut e, InputEvent::WheelDelta(600));
    let got: Vec<i8> = std::iter::from_fn(|| c.drain_tick(&e)).map(|r| wheel_of(&r)).collect();
    assert_eq!(got, vec![16, 16, 8]);
    // Back to 1x: pending scroll is rescaled, not lost.
    c.push_event(&mut e, InputEvent::Wheel(1)); // 8 fine units pending
    c.set_hires(false, false);
    assert_eq!(wheel_of(&c.drain_tick(&e).unwrap()), 1);
}

#[test]
fn glide_distance_is_the_same_with_the_multiplier() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.set_vert_rate(2.0);
    c.set_hires(true, false);
    c.push_event(&mut e, InputEvent::VertScroll(5));
    let mut total = 0i32;
    let mut n = 0;
    while let Some(r) = c.drain_tick(&e) {
        total += wheel_of(&r) as i32;
        n += 1;
    }
    assert_eq!(total, 5 * report_map::HIRES_MULTIPLIER);
    assert!((2..=4).contains(&n), "duration follows the rate, not the units: {n}");
}

#[test]
fn queued_motion_report_takes_newer_motion() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::MouseMove { dx: 5, dy: 0 });
    c.push_event(&mut e, InputEvent::KeyDown(key(0x41))); // queues [motion, key]
    c.push_event(&mut e, InputEvent::MouseMove { dx: 1, dy: 0 });
    c.push_event(&mut e, InputEvent::KeyUp(key(0x41))); // tail is a key: new motion entry
    assert_eq!(c.queue_len(), 4);
    // Motion after a pure-motion tail joins it instead of queueing behind it.
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::MouseMove { dx: 5, dy: 0 });
    c.push_event(&mut e, InputEvent::Consumer(0)); // flushes motion; consumer disabled: no report
    c.push_event(&mut e, InputEvent::MouseMove { dx: 2, dy: 3 });
    c.push_event(&mut e, InputEvent::Consumer(0));
    assert_eq!(c.queue_len(), 1);
    let r = c.drain_tick(&e).unwrap();
    assert_eq!(r.payload, vec![0, 7, 0, 3, 0, 0, 0]);
}

#[test]
fn motion_is_never_merged_into_a_button_press() {
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    c.push_event(&mut e, InputEvent::MouseButtonDown(MouseButton::Left));
    c.push_event(&mut e, InputEvent::MouseMove { dx: 4, dy: 0 });
    let press = c.drain_tick(&e).unwrap();
    assert_eq!(press.payload, vec![1, 0, 0, 0, 0, 0, 0]);
    let drag = c.drain_tick(&e).unwrap();
    assert_eq!(drag.payload, vec![1, 4, 0, 0, 0, 0, 0]);
}

#[test]
fn timed_drain_reports_the_earliest_input() {
    use std::time::{Duration, Instant};
    let mut e = Encoder::new(false);
    let mut c = Coalescer::new(128);
    let t0 = Instant::now();
    c.push_event_at(&mut e, InputEvent::MouseMove { dx: 1, dy: 0 }, t0);
    c.push_event_at(&mut e, InputEvent::MouseMove { dx: 1, dy: 0 }, t0 + Duration::from_millis(3));
    let (_, at) = c.drain_tick_timed(&e).unwrap();
    assert_eq!(at, Some(t0));
    c.push_event_at(&mut e, InputEvent::KeyDown(key(0x20)), t0 + Duration::from_millis(9));
    let (r, at) = c.drain_tick_timed(&e).unwrap();
    assert_eq!(r.payload[2], 0x2C);
    assert_eq!(at, Some(t0 + Duration::from_millis(9)));
    // Shortcut glides carry no input time.
    c.push_event(&mut e, InputEvent::SideScroll(3));
    assert_eq!(c.drain_tick_timed(&e).unwrap().1, None);
}

proptest! {
    /// With a tiny queue that forces drops, all pushed motion still reaches the host and the
    /// last button state is exact.
    #[test]
    fn overload_keeps_every_bit_of_motion(ops in prop::collection::vec(0u8..8, 0..300)) {
        let mut e = Encoder::new(false);
        let mut c = Coalescer::new(4);
        let mut pushed = (0i64, 0i64);
        for op in &ops {
            let ev = match op {
                0 => InputEvent::MouseButtonDown(MouseButton::Left),
                1 => InputEvent::MouseButtonUp(MouseButton::Left),
                2 => InputEvent::KeyDown(key(0x41)),
                3 => InputEvent::KeyUp(key(0x41)),
                n => InputEvent::MouseMove { dx: *n as i32, dy: -(*n as i32) },
            };
            if let InputEvent::MouseMove { dx, dy } = ev {
                pushed.0 += dx as i64;
                pushed.1 += dy as i64;
            }
            c.push_event(&mut e, ev);
        }
        let mut got = (0i64, 0i64);
        let mut last_buttons = None;
        while let Some(r) = c.drain_tick(&e) {
            if r.report_id == usage::REPORT_ID_MOUSE {
                got.0 += i16::from_le_bytes([r.payload[1], r.payload[2]]) as i64;
                got.1 += i16::from_le_bytes([r.payload[3], r.payload[4]]) as i64;
                last_buttons = Some(r.payload[0]);
            }
        }
        prop_assert_eq!(got, pushed);
        prop_assert_eq!(last_buttons.unwrap_or(0), e.buttons());
    }
}

fn sc(vk: u16, scan: u8) -> KeyId {
    KeyId::with_scan(vk, scan, false)
}
fn sc_ext(vk: u16, scan: u8) -> KeyId {
    KeyId::with_scan(vk, scan, true)
}

/// Every group of the scan code table, as the hook reports the keys.
#[test]
fn scan_table_covers_every_key_group() {
    let k = KeyMapping::Key;
    let cases: &[(KeyId, KeyMapping)] = &[
        // letters by position: QWERTY row, home row, bottom row
        (sc(0x51, 0x10), k(0x14)), (sc(0x50, 0x19), k(0x13)), (sc(0x41, 0x1E), k(0x04)),
        (sc(0x4C, 0x26), k(0x0F)), (sc(0x5A, 0x2C), k(0x1D)), (sc(0x4D, 0x32), k(0x10)),
        // AZERTY: the key Windows calls A sits where Q is, and goes out as the Q position
        (sc(0x41, 0x10), k(0x14)),
        // digits
        (sc(0x31, 0x02), k(0x1E)), (sc(0x39, 0x0A), k(0x26)), (sc(0x30, 0x0B), k(0x27)),
        // punctuation
        (sc(0xBD, 0x0C), k(0x2D)), (sc(0xBB, 0x0D), k(0x2E)), (sc(0xDB, 0x1A), k(0x2F)),
        (sc(0xDD, 0x1B), k(0x30)), (sc(0xDC, 0x2B), k(0x31)), (sc(0xBA, 0x27), k(0x33)),
        (sc(0xDE, 0x28), k(0x34)), (sc(0xC0, 0x29), k(0x35)), (sc(0xBC, 0x33), k(0x36)),
        (sc(0xBE, 0x34), k(0x37)), (sc(0xBF, 0x35), k(0x38)),
        // ISO and JIS extras
        (sc(0xE2, 0x56), k(0x64)), (sc(0xC1, 0x73), k(0x87)), (sc(0xFF, 0x7D), k(0x89)),
        (sc(0xF2, 0x70), k(0x88)), (sc(0x1C, 0x79), k(0x8A)), (sc(0x1D, 0x7B), k(0x8B)),
        (sc(0xC2, 0x7E), k(0x85)), (key(0x15), k(0x90)), (key(0x19), k(0x91)),
        // editing keys
        (sc(0x0D, 0x1C), k(0x28)), (sc(0x1B, 0x01), k(0x29)), (sc(0x08, 0x0E), k(0x2A)),
        (sc(0x09, 0x0F), k(0x2B)), (sc(0x20, 0x39), k(0x2C)), (sc(0x14, 0x3A), k(0x39)),
        // function keys
        (sc(0x70, 0x3B), k(0x3A)), (sc(0x79, 0x44), k(0x43)), (sc(0x7A, 0x57), k(0x44)),
        (sc(0x7B, 0x58), k(0x45)), (sc(0x7C, 0x64), k(0x68)), (sc(0x86, 0x6E), k(0x72)),
        (sc(0x87, 0x76), k(0x73)),
        // system keys
        (sc_ext(0x2C, 0x37), k(0x46)), (sc(0x2C, 0x54), k(0x46)), (sc(0x91, 0x46), k(0x47)),
        (sc(0x13, 0x45), k(0x48)), (sc_ext(0x03, 0x46), k(0x48)), (sc_ext(0x90, 0x45), k(0x53)),
        (sc_ext(0x5D, 0x5D), k(0x65)),
        // navigation cluster (E0)
        (sc_ext(0x2D, 0x52), k(0x49)), (sc_ext(0x24, 0x47), k(0x4A)), (sc_ext(0x21, 0x49), k(0x4B)),
        (sc_ext(0x2E, 0x53), k(0x4C)), (sc_ext(0x23, 0x4F), k(0x4D)), (sc_ext(0x22, 0x51), k(0x4E)),
        (sc_ext(0x27, 0x4D), k(0x4F)), (sc_ext(0x25, 0x4B), k(0x50)), (sc_ext(0x28, 0x50), k(0x51)),
        (sc_ext(0x26, 0x48), k(0x52)),
        // numpad with Num Lock on: keypad usages
        (sc(0x67, 0x47), k(0x5F)), (sc(0x68, 0x48), k(0x60)), (sc(0x65, 0x4C), k(0x5D)),
        (sc(0x60, 0x52), k(0x62)), (sc(0x6E, 0x53), k(0x63)), (sc(0x61, 0x4F), k(0x59)),
        (sc(0x63, 0x51), k(0x5B)),
        // Num Lock off: what the PC means, navigation (the VK decides)
        (sc(0x24, 0x47), k(0x4A)), (sc(0x26, 0x48), k(0x52)), (sc(0x2D, 0x52), k(0x49)),
        (sc(0x2E, 0x53), k(0x4C)),
        (sc_ext(0x6F, 0x35), k(0x54)), (sc(0x6A, 0x37), k(0x55)), (sc(0x6D, 0x4A), k(0x56)),
        (sc(0x6B, 0x4E), k(0x57)), (sc_ext(0x0D, 0x1C), k(0x58)), (sc(0x92, 0x59), k(0x67)),
    ];
    for &(id, want) in cases {
        assert_eq!(map_key(id), want, "{id:?}");
    }
}

#[test]
fn modifiers_by_vk_and_by_scan() {
    let m = KeyMapping::Modifier;
    // generic VKs (raw input) fall back to the scan code
    assert_eq!(map_key(sc(0x10, 0x2A)), m(0x02));
    assert_eq!(map_key(sc(0x10, 0x36)), m(0x20));
    assert_eq!(map_key(sc(0x11, 0x1D)), m(0x01));
    assert_eq!(map_key(sc_ext(0x11, 0x1D)), m(0x10));
    assert_eq!(map_key(sc(0x12, 0x38)), m(0x04));
    assert_eq!(map_key(sc_ext(0x12, 0x38)), m(0x40));
    assert_eq!(map_key(sc_ext(0x5B, 0x5B)), m(0x08));
    assert_eq!(map_key(sc_ext(0x5C, 0x5C)), m(0x80));
}

#[test]
fn consumer_keys() {
    use usage::consumer as c;
    let cases = [
        (0xAD, c::MUTE), (0xAE, c::VOLUME_DOWN), (0xAF, c::VOLUME_UP), (0xB0, c::SCAN_NEXT),
        (0xB1, c::SCAN_PREVIOUS), (0xB2, c::STOP), (0xB3, c::PLAY_PAUSE), (0xAC, c::AC_HOME),
        (0xAA, c::AC_SEARCH), (0xA6, c::AC_BACK), (0xA7, c::AC_FORWARD), (0xA8, c::AC_REFRESH),
        (0xA9, c::AC_STOP), (0xAB, c::AC_BOOKMARKS), (0xB4, c::AL_EMAIL), (0xB5, c::AL_MEDIA_SELECT),
        (0xB6, c::AL_FILE_BROWSER), (0xB7, c::AL_CALCULATOR),
    ];
    for (vk, u) in cases {
        // the hook reports media keys with an E0 scan code
        assert_eq!(map_key(sc_ext(vk, 0x22)), KeyMapping::Consumer(u), "vk {vk:#04x}");
        assert!(u <= 0x03FF, "inside the report map's usage range");
    }
    let mut e = Encoder::new(true);
    let r = kbd(&mut e, InputEvent::KeyDown(sc_ext(0xB3, 0x22))).unwrap();
    assert_eq!((r.report_id, r.payload), (usage::REPORT_ID_CONSUMER, vec![0xCD, 0x00]));
    assert!(kbd(&mut e, InputEvent::KeyDown(sc_ext(0xB3, 0x22))).is_none(), "repeat");
    let r = kbd(&mut e, InputEvent::KeyUp(sc_ext(0xB3, 0x22))).unwrap();
    assert_eq!(r.payload, vec![0, 0]);
}

/// Every make code in the table maps to a distinct usage (bar the deliberate aliases).
#[test]
fn scan_table_has_no_accidental_duplicates() {
    use std::collections::HashMap;
    let aliases = [(0x54u8, false), (0x71, false), (0x72, false), (0xF1, false), (0xF2, false), (0x46, true)];
    let mut seen = HashMap::new();
    for ext in [false, true] {
        for scan in 1u8..=0xFF {
            if aliases.contains(&(scan, ext)) {
                continue;
            }
            if let Some(u) = keymap::scan_to_usage(scan, ext) {
                if let Some(prev) = seen.insert(u, (scan, ext)) {
                    panic!("usage {u:#04x} from {prev:?} and {:?}", (scan, ext));
                }
            }
        }
    }
}

/// The keyboard collection declares the modifier byte (0xE0..=0xE7 as 8 one-bit variables) and a
/// six-slot array whose logical and usage maximum cover arrows (0x4F..=0x52) and every usage the
/// keymap can send.
#[test]
fn report_map_key_array_covers_arrows_and_modifiers() {
    let map = report_map::build(true);
    let find = |pat: &[u8]| map.windows(pat.len()).position(|w| w == pat);
    let mods = find(&[0x75, 0x01, 0x95, 0x08, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x81, 0x02]);
    assert!(mods.is_some(), "modifier byte");
    let array = find(&[0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x05, 0x07, 0x19, 0x00, 0x29, 0xFF, 0x81, 0x00]);
    assert!(array.is_some(), "key array 0..=0xFF");
    assert!(mods < array);
    for vk in 0u16..=0xFF {
        for ext in [false, true] {
            if let KeyMapping::Key(u) = map_key(KeyId::new(vk, ext)) {
                assert!(!(0xE0..=0xE7).contains(&u), "vk {vk:#04x} sends modifier usage {u:#04x} in the array");
            }
        }
    }
}

// ---- Windows shortcuts as iOS expects them (hid::shortcuts) ----

const LCTRL_VK: u16 = 0xA2;
const RCTRL_VK: u16 = 0xA3;
const LSHIFT_VK: u16 = 0xA0;
const LWIN_VK: u16 = 0x5B;
const LALT_VK: u16 = 0xA4;
const RALT_VK: u16 = 0xA5;

fn ios() -> Encoder {
    let mut e = Encoder::new(false);
    e.set_ios_shortcuts(true);
    e
}

/// Every keyboard report a sequence of (vk, extended, down) produces.
fn play(e: &mut Encoder, keys: &[(u16, bool, bool)]) -> Vec<Vec<u8>> {
    keys.iter()
        .filter_map(|&(vk, ext, down)| {
            let k = KeyId::new(vk, ext);
            e.handle(if down { InputEvent::KeyDown(k) } else { InputEvent::KeyUp(k) })
        })
        .map(|r| r.payload)
        .collect()
}

fn report(mods: u8, keys: &[u8]) -> Vec<u8> {
    let mut v = vec![mods, 0, 0, 0, 0, 0, 0, 0];
    v[2..2 + keys.len()].copy_from_slice(keys);
    v
}

#[test]
fn ctrl_c_goes_out_as_cmd_c_and_lets_go_of_cmd() {
    let mut e = ios();
    let r = play(&mut e, &[(LCTRL_VK, false, true), (0x43, false, true), (0x43, false, false), (LCTRL_VK, false, false)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x08, &[0x06]), report(0x01, &[]), report(0, &[])]);
}

#[test]
fn ctrl_released_first_drops_cmd_with_it() {
    let mut e = ios();
    let r = play(&mut e, &[(LCTRL_VK, false, true), (0x56, false, true), (LCTRL_VK, false, false), (0x56, false, false)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x08, &[0x19]), report(0, &[0x19]), report(0, &[])]);
}

#[test]
fn every_windows_shortcut_has_its_ios_form() {
    // (modifier VKs, key VK, extended) -> (modifier byte, usage) while held
    let cases: &[(&[u16], u16, bool, u8, u8)] = &[
        (&[LCTRL_VK], 0x43, false, 0x08, 0x06),               // copy
        (&[LCTRL_VK], 0x56, false, 0x08, 0x19),               // paste
        (&[LCTRL_VK], 0x58, false, 0x08, 0x1B),               // cut
        (&[LCTRL_VK], 0x5A, false, 0x08, 0x1D),               // undo
        (&[LCTRL_VK], 0x59, false, 0x0A, 0x1D),               // Ctrl+Y redo: Cmd+Shift+Z
        (&[LCTRL_VK, LSHIFT_VK], 0x5A, false, 0x0A, 0x1D),    // Ctrl+Shift+Z redo
        (&[LCTRL_VK], 0x41, false, 0x08, 0x04),               // select all
        (&[LCTRL_VK], 0x46, false, 0x08, 0x09),               // find
        (&[LCTRL_VK], 0x53, false, 0x08, 0x16),               // save
        (&[LCTRL_VK], 0x4E, false, 0x08, 0x11),               // new
        (&[LCTRL_VK], 0x54, false, 0x08, 0x17),               // new tab
        (&[LCTRL_VK], 0x57, false, 0x08, 0x1A),               // close tab
        (&[RCTRL_VK], 0x43, false, 0x80, 0x06),               // right Ctrl: right Cmd
        (&[LCTRL_VK], 0x25, true, 0x04, 0x50),                // word left
        (&[LCTRL_VK], 0x27, true, 0x04, 0x4F),                // word right
        (&[LCTRL_VK, LSHIFT_VK], 0x25, true, 0x06, 0x50),     // select word left
        (&[LCTRL_VK, LSHIFT_VK], 0x27, true, 0x06, 0x4F),     // select word right
        (&[LCTRL_VK], 0x08, false, 0x04, 0x2A),               // delete word back
        (&[LCTRL_VK], 0x2E, true, 0x04, 0x4C),                // delete word forward
        (&[], 0x24, true, 0x08, 0x50),                        // Home: line start
        (&[], 0x23, true, 0x08, 0x4F),                        // End: line end
        (&[LSHIFT_VK], 0x24, true, 0x0A, 0x50),               // select to line start
        (&[LSHIFT_VK], 0x23, true, 0x0A, 0x4F),               // select to line end
        (&[LCTRL_VK], 0x24, true, 0x08, 0x52),                // document start
        (&[LCTRL_VK], 0x23, true, 0x08, 0x51),                // document end
        (&[LCTRL_VK, LSHIFT_VK], 0x24, true, 0x0A, 0x52),     // select to document start
        (&[LCTRL_VK, LSHIFT_VK], 0x23, true, 0x0A, 0x51),     // select to document end
        (&[LWIN_VK], 0x43, false, 0x08, 0x06),                // Win+C stays Cmd+C
        (&[LALT_VK], 0x45, false, 0x04, 0x08),                // Alt+E stays Option+E
        (&[LCTRL_VK, RALT_VK], 0x51, false, 0x41, 0x14),      // AltGr+Q stays (types @ on German)
        (&[LCTRL_VK], 0x09, false, 0x01, 0x2B),               // Ctrl+Tab stays
    ];
    for &(mods, vk, ext, want_mods, want_key) in cases {
        let mut e = ios();
        let mut seq: Vec<(u16, bool, bool)> = mods.iter().map(|&m| (m, false, true)).collect();
        seq.push((vk, ext, true));
        let held = play(&mut e, &seq).pop().unwrap();
        assert_eq!(held, report(want_mods, &[want_key]), "{mods:02x?} + {vk:#04x}");
        // releases in reverse undo it all
        let mut rel: Vec<(u16, bool, bool)> = vec![(vk, ext, false)];
        rel.extend(mods.iter().rev().map(|&m| (m, false, false)));
        let r = play(&mut e, &rel);
        assert_eq!(r.last().unwrap(), &report(0, &[]), "{mods:02x?} + {vk:#04x}");
        assert_eq!(e.held_key_count(), 0);
    }
}

#[test]
fn win_alone_is_cmd_and_alt_alone_is_option() {
    let mut e = ios();
    assert_eq!(play(&mut e, &[(LWIN_VK, true, true), (LWIN_VK, true, false)]), vec![report(0x08, &[]), report(0, &[])]);
    assert_eq!(play(&mut e, &[(LALT_VK, false, true), (LALT_VK, false, false)]), vec![report(0x04, &[]), report(0, &[])]);
}

#[test]
fn shortcuts_off_sends_ctrl_as_pressed() {
    let mut e = Encoder::new(false);
    let r = play(&mut e, &[(LCTRL_VK, false, true), (0x43, false, true), (0x24, true, true)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x01, &[0x06]), report(0x01, &[0x06, 0x4A])]);
}

#[test]
fn no_modifier_outlives_its_keys_in_any_release_order() {
    // Ctrl, Shift, then a translated key each; every release order ends all clear, and Cmd or
    // Option is never sent once the key that brought it is up
    let keys: &[(u16, bool)] = &[(0x43, false), (0x59, false), (0x25, true), (0x08, false), (0x24, true), (0x23, true)];
    for &(vk, ext) in keys {
        let presses = [(LCTRL_VK, false), (LSHIFT_VK, false), (vk, ext)];
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            let mut e = ios();
            play(&mut e, &presses.iter().map(|&(v, x)| (v, x, true)).collect::<Vec<_>>());
            let mut last = None;
            for (n, &i) in order.iter().enumerate() {
                let (v, x) = presses[i];
                let r = play(&mut e, &[(v, x, false)]);
                last = r.last().cloned().or(last);
                let key_up = order[..=n].contains(&2);
                if key_up {
                    let m = last.as_ref().unwrap()[0];
                    assert_eq!(m & 0xCC, 0, "vk {vk:#04x} order {order:?}: Cmd/Option left after the key went up: {m:#04x}");
                }
            }
            assert_eq!(last.unwrap(), report(0, &[]), "vk {vk:#04x} order {order:?}");
            assert_eq!(e.held_key_count(), 0);
        }
    }
}

#[test]
fn auto_repeat_and_two_keys_on_one_usage_stay_balanced() {
    let mut e = ios();
    // Home held (sent as Left), then the real Left: one Left goes out, and it stays down until both are up
    let r = play(&mut e, &[(0x24, true, true), (0x24, true, true), (0x25, true, true)]);
    assert_eq!(r, vec![report(0x08, &[0x50]), report(0, &[0x50])]);
    let r = play(&mut e, &[(0x24, true, false), (0x25, true, false)]);
    assert_eq!(r, vec![report(0, &[0x50]), report(0, &[])]);
    assert_eq!(e.release_all()[0].payload, report(0, &[]));
}

// ---- modifiers (issue 46): the modifier byte is byte 0 of report 1, bits E0..E7 ----

/// Reports for (vk, scan, extended, down) as the capture layer passes them: generic VKs
/// (Shift, Ctrl, Alt from raw input or the window) carry the scan code that names the side.
fn play_scan(e: &mut Encoder, keys: &[(u16, u8, bool, bool)]) -> Vec<Vec<u8>> {
    keys.iter()
        .filter_map(|&(vk, scan, ext, down)| {
            let k = KeyId::with_scan(vk, scan, ext);
            e.handle(if down { InputEvent::KeyDown(k) } else { InputEvent::KeyUp(k) })
        })
        .map(|r| r.payload)
        .collect()
}

#[test]
fn shift_letter_is_a_capital() {
    for on in [false, true] {
        let mut e = Encoder::new(false);
        e.set_ios_shortcuts(on);
        let r = play(&mut e, &[(LSHIFT_VK, false, true), (0x41, false, true), (0x41, false, false), (LSHIFT_VK, false, false)]);
        assert_eq!(r, vec![report(0x02, &[]), report(0x02, &[0x04]), report(0x02, &[]), report(0, &[])], "shortcuts {on}");
    }
}

#[test]
fn a_modifier_alone_sends_its_own_report() {
    for (vk, bit) in [(LSHIFT_VK, 0x02u8), (0xA1, 0x20), (LCTRL_VK, 0x01), (RCTRL_VK, 0x10), (LALT_VK, 0x04), (RALT_VK, 0x40), (LWIN_VK, 0x08), (0x5C, 0x80)] {
        for on in [false, true] {
            let mut e = Encoder::new(false);
            e.set_ios_shortcuts(on);
            let r = play(&mut e, &[(vk, false, true), (vk, false, true), (vk, false, false)]);
            // auto-repeat of a held modifier sends nothing
            assert_eq!(r, vec![report(bit, &[]), report(0, &[])], "vk {vk:#04x} shortcuts {on}");
        }
    }
}

#[test]
fn generic_modifier_vks_take_their_side_from_the_scan_code() {
    // VK_SHIFT, VK_CONTROL, VK_MENU as raw input and WM_(SYS)KEYDOWN report them
    let cases = [(0x10u16, 0x2Au8, false, 0x02u8), (0x10, 0x36, false, 0x20), (0x11, 0x1D, false, 0x01), (0x11, 0x1D, true, 0x10), (0x12, 0x38, false, 0x04), (0x12, 0x38, true, 0x40)];
    for (vk, scan, ext, bit) in cases {
        let mut e = Encoder::new(false);
        let r = play_scan(&mut e, &[(vk, scan, ext, true), (0x41, 0x1E, false, true), (0x41, 0x1E, false, false), (vk, scan, ext, false)]);
        assert_eq!(r, vec![report(bit, &[]), report(bit, &[0x04]), report(bit, &[]), report(0, &[])], "vk {vk:#04x} scan {scan:#04x} ext {ext}");
    }
}

#[test]
fn shift_arrows_select_and_alt_arrows_move_by_word() {
    let mut e = ios();
    let r = play(&mut e, &[(LSHIFT_VK, false, true), (0x27, true, true), (0x27, true, false), (LSHIFT_VK, false, false)]);
    assert_eq!(r, vec![report(0x02, &[]), report(0x02, &[0x4F]), report(0x02, &[]), report(0, &[])]);
    // Alt is Option and stays Option
    let r = play(&mut e, &[(LALT_VK, false, true), (0x25, true, true), (0x25, true, false), (LALT_VK, false, false)]);
    assert_eq!(r, vec![report(0x04, &[]), report(0x04, &[0x50]), report(0x04, &[]), report(0, &[])]);
}

#[test]
fn ctrl_shift_combos_keep_shift_beside_the_translated_modifier() {
    let mut e = ios();
    // Ctrl+Shift+Left: Option+Shift+Left (select a word)
    let r = play(&mut e, &[(LCTRL_VK, false, true), (LSHIFT_VK, false, true), (0x25, true, true), (0x25, true, false), (LSHIFT_VK, false, false), (LCTRL_VK, false, false)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x03, &[]), report(0x06, &[0x50]), report(0x03, &[]), report(0x01, &[]), report(0, &[])]);
    // Ctrl+Shift+V: Cmd+Shift+V
    let r = play(&mut e, &[(LCTRL_VK, false, true), (LSHIFT_VK, false, true), (0x56, false, true), (0x56, false, false), (LSHIFT_VK, false, false), (LCTRL_VK, false, false)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x03, &[]), report(0x0A, &[0x19]), report(0x03, &[]), report(0x01, &[]), report(0, &[])]);
}

#[test]
fn without_shortcuts_ctrl_goes_out_as_ctrl() {
    let mut e = Encoder::new(false);
    let r = play(&mut e, &[(LCTRL_VK, false, true), (0x43, false, true), (0x43, false, false), (LCTRL_VK, false, false)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x01, &[0x06]), report(0x01, &[]), report(0, &[])]);
}

#[test]
fn turning_shortcuts_on_while_ctrl_is_held_applies_to_the_next_key() {
    let mut e = Encoder::new(false);
    let r = play(&mut e, &[(LCTRL_VK, false, true), (0x43, false, true)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x01, &[0x06])]);
    e.set_ios_shortcuts(true);
    // C keeps what its press sent; V is the first key under the new setting
    let r = play(&mut e, &[(0x43, false, false), (0x56, false, true), (0x56, false, false), (LCTRL_VK, false, false)]);
    assert_eq!(r, vec![report(0x01, &[]), report(0x08, &[0x19]), report(0x01, &[]), report(0, &[])]);
}

/// Report 1's first input field is 8 one-bit variables over usages E0..E7, before anything else
/// in that report, so the payload's byte 0 is the modifier byte.
#[test]
fn report_map_puts_the_modifier_byte_first() {
    let m = report_map::build(false);
    let id = m.windows(2).position(|w| w == [0x85, usage::REPORT_ID_KEYBOARD]).unwrap();
    let first_input = id + m[id..].windows(2).position(|w| w == [0x81, 0x02]).unwrap();
    let head = &m[id..first_input];
    for item in [[0x75u8, 0x01], [0x95, 0x08], [0x05, 0x07], [0x19, 0xE0], [0x29, 0xE7], [0x15, 0x00], [0x25, 0x01]] {
        assert!(head.windows(2).any(|w| w == item), "{item:02x?} missing before the first input");
    }
}

#[test]
fn keyboard_only_map_has_no_pointer() {
    for consumer in [false, true] {
        for hires in [false, true] {
            assert_eq!(report_map::build_for(consumer, hires, true), report_map::build_with(consumer, hires));
            let m = report_map::build_for(consumer, hires, false);
            assert!(!m.windows(2).any(|w| w == [0x09, 0x02]), "a Mouse usage is left");
            assert!(!m.windows(2).any(|w| w == [0x85, usage::REPORT_ID_MOUSE]), "report 2 is left");
            assert!(m.windows(2).any(|w| w == [0x09, 0x06]), "the keyboard is gone");
            let collections = m.iter().filter(|&&b| b == 0xA1).count();
            assert_eq!(collections, if consumer { 2 } else { 1 });
        }
    }
}

/// The key reports of the 2026-12-18 hid-diag log, replayed through raw input's generic VKs:
/// Ctrl (0x11, scan 0x1D) and Shift (0x10, scan 0x2A) with Left. Both settings keep both bits.
#[test]
fn raw_input_ctrl_shift_left_matches_the_logged_reports() {
    let seq = [(0x11u16, 0x1Du8, false, true), (0x10, 0x2A, false, true), (0x25, 0x4B, true, true), (0x25, 0x4B, true, false), (0x10, 0x2A, false, false), (0x11, 0x1D, false, false)];
    let mut off = Encoder::new(false);
    assert_eq!(
        play_scan(&mut off, &seq),
        vec![report(0x01, &[]), report(0x03, &[]), report(0x03, &[0x50]), report(0x03, &[]), report(0x01, &[]), report(0, &[])]
    );
    let mut on = ios();
    assert_eq!(
        play_scan(&mut on, &seq),
        vec![report(0x01, &[]), report(0x03, &[]), report(0x06, &[0x50]), report(0x03, &[]), report(0x01, &[]), report(0, &[])]
    );
}

#[test]
fn raw_input_ctrl_c_with_and_without_shortcuts() {
    let seq = [(0x11u16, 0x1Du8, false, true), (0x43, 0x2E, false, true), (0x43, 0x2E, false, false), (0x11, 0x1D, false, false)];
    let mut off = Encoder::new(false);
    assert_eq!(play_scan(&mut off, &seq), vec![report(0x01, &[]), report(0x01, &[0x06]), report(0x01, &[]), report(0, &[])]);
    let mut on = ios();
    assert_eq!(play_scan(&mut on, &seq), vec![report(0x01, &[]), report(0x08, &[0x06]), report(0x01, &[]), report(0, &[])]);
}

#[test]
fn alt_arrow_is_option_arrow_with_and_without_shortcuts() {
    for on in [false, true] {
        let mut e = Encoder::new(false);
        e.set_ios_shortcuts(on);
        let r = play(&mut e, &[(LALT_VK, false, true), (0x27, true, true), (0x27, true, false), (LALT_VK, false, false)]);
        assert_eq!(r, vec![report(0x04, &[]), report(0x04, &[0x4F]), report(0x04, &[]), report(0, &[])], "shortcuts {on}");
        // right Alt keeps its side
        let r = play(&mut e, &[(RALT_VK, true, true), (0x25, true, true), (0x25, true, false), (RALT_VK, true, false)]);
        assert_eq!(r, vec![report(0x40, &[]), report(0x40, &[0x50]), report(0x40, &[]), report(0, &[])], "shortcuts {on}");
    }
}

#[test]
fn shift_letter_by_scan_code_is_a_capital_with_and_without_shortcuts() {
    for on in [false, true] {
        let mut e = Encoder::new(false);
        e.set_ios_shortcuts(on);
        // raw input: VK_SHIFT with the right Shift scan code, then H
        let r = play_scan(&mut e, &[(0x10, 0x36, false, true), (0x48, 0x23, false, true), (0x48, 0x23, false, false), (0x10, 0x36, false, false)]);
        assert_eq!(r, vec![report(0x20, &[]), report(0x20, &[0x0B]), report(0x20, &[]), report(0, &[])], "shortcuts {on}");
    }
}

/// The keyboard + mouse map iOS reads is the one from before the keyboard-only option (216 bytes
/// with consumer and hires, as every hid-diag session since 2026-12-15 logged).
#[test]
fn keyboard_and_mouse_map_size_is_unchanged() {
    assert_eq!(report_map::build_with(true, true).len(), 216);
    assert_eq!(report_map::build_for(true, true, true), report_map::build_with(true, true));
}
