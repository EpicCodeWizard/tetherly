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
    for vk in 0u16..=0xFF {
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
