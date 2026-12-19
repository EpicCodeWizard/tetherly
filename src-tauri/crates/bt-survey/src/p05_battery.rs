//! Protocol 5: Battery Service 0x180F, Current Time Service 0x1805 and Device Information 0x180A
//! over LE GATT. Read only apart from CCCD subscriptions for a short window (about 10 s) that logs
//! every notification with its delta. No prompts.

use crate::device::Phone;
use crate::gatt::{self, Note};
use crate::log::{Ctx, Status};
use crate::util::{bit_names, hex, le16, Fail};
use crate::winrt::{guid_text, short_of, uuid16};
use crate::{sysinfo, Opts};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Devices::Bluetooth::GenericAttributeProfile::{GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Cccd, GattProtectionLevel};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};

// ---------- pure decoders ----------

pub fn battery_level(v: &[u8]) -> String {
    match v.first() {
        Some(&p) if p <= 100 => format!("battery {p}%"),
        Some(&p) => format!("INVALID battery value {p} (over 100)"),
        None => "INVALID empty value".into(),
    }
}

/// Battery Level Status 0x2BED (BAS 1.1).
pub fn level_status(v: &[u8]) -> String {
    if v.len() < 3 {
        return format!("INVALID: {} bytes, need at least 3", v.len());
    }
    let flags = v[0];
    let ps = u16::from_le_bytes([v[1], v[2]]);
    let tri = |x: u16| match x {
        0 => "no",
        1 => "yes",
        2 => "unknown",
        _ => "reserved",
    };
    let mut s = format!(
        "flags 0x{flags:02X} [{}]; power state 0x{ps:04X}: battery present {}, wired power {}, wireless power {}, charge state {}, charge level {}, charging type {}, fault bits [{}]",
        bit_names(flags as u64, &[(0, "identifier present"), (1, "battery level present"), (2, "additional status present")]),
        ps & 1 != 0,
        tri((ps >> 1) & 3),
        tri((ps >> 3) & 3),
        match (ps >> 5) & 3 {
            0 => "unknown",
            1 => "charging",
            2 => "discharging active",
            _ => "discharging inactive",
        },
        match (ps >> 7) & 3 {
            0 => "unknown",
            1 => "good",
            2 => "low",
            _ => "critical",
        },
        match (ps >> 9) & 7 {
            0 => "unknown or not charging",
            1 => "constant current",
            2 => "constant voltage",
            3 => "trickle",
            4 => "float",
            _ => "reserved",
        },
        bit_names(((ps >> 12) & 7) as u64, &[(0, "battery"), (1, "external power source"), (2, "other")])
    );
    let mut i = 3;
    if flags & 1 != 0 {
        if let Some(id) = le16(v, i) {
            s.push_str(&format!("; identifier 0x{id:04X}"));
        }
        i += 2;
    }
    if flags & 2 != 0 {
        if let Some(&l) = v.get(i) {
            s.push_str(&format!("; battery level {l}%"));
        }
        i += 1;
    }
    if flags & 4 != 0 {
        if let Some(&a) = v.get(i) {
            s.push_str(&format!("; additional status 0x{a:02X} (service required {}, battery fault {})", a & 3, a & 4 != 0));
        }
    }
    s
}

/// Battery Power State 0x2A1A (deprecated).
pub fn power_state(v: &[u8]) -> String {
    let Some(&b) = v.first() else { return "INVALID empty".into() };
    let n = |x: u8| match x {
        0 => "unknown",
        1 => "not supported",
        2 => "no/not",
        _ => "yes",
    };
    format!("present {}, discharging {}, charging {}, level {}", n(b & 3), n((b >> 2) & 3), n((b >> 4) & 3), n((b >> 6) & 3))
}

pub fn current_time(v: &[u8]) -> String {
    if v.len() < 10 {
        return format!("INVALID: {} bytes, need 10", v.len());
    }
    let y = u16::from_le_bytes([v[0], v[1]]);
    let wd = ["unknown", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].get(v[7] as usize).copied().unwrap_or("invalid");
    let valid = (1582..=9999).contains(&y) && (1..=12).contains(&v[2]) && (1..=31).contains(&v[3]) && v[4] < 24 && v[5] < 60 && v[6] < 60;
    format!(
        "{y:04}-{:02}-{:02} {:02}:{:02}:{:02} {wd} +{}/256 s, adjust reason 0x{:02X} [{}]{}",
        v[2],
        v[3],
        v[4],
        v[5],
        v[6],
        v[8],
        v[9],
        bit_names(v[9] as u64, &[(0, "manual update"), (1, "external reference"), (2, "time zone change"), (3, "DST change")]),
        if valid { "" } else { " INVALID fields" }
    )
}

pub fn local_time(v: &[u8]) -> String {
    if v.len() < 2 {
        return "INVALID: need 2 bytes".into();
    }
    let tz = v[0] as i8;
    let dst = v[1];
    let tzs = if tz == -128 { "unknown".to_string() } else { format!("{tz} quarters ({:+.2} h)", tz as f64 / 4.0) };
    let dsts = match dst {
        0 => "standard time".to_string(),
        2 => "+0.5 h".into(),
        4 => "+1 h".into(),
        8 => "+2 h".into(),
        255 => "unknown".into(),
        x => format!("invalid {x}"),
    };
    format!("time zone {tzs}, DST {dsts}")
}

pub fn reference_time(v: &[u8]) -> String {
    if v.len() < 4 {
        return "INVALID: need 4 bytes".into();
    }
    let src = match v[0] {
        0 => "unknown",
        1 => "NTP",
        2 => "GPS",
        3 => "radio time signal",
        4 => "manual",
        5 => "atomic clock",
        6 => "cellular network",
        _ => "reserved",
    };
    format!("source {src}, accuracy {} (1/8 s; 254 over 31.6 s, 255 unknown), {} days and {} hours since update", v[1], v[2], v[3])
}

/// Seconds since 1970 for a Current Time value read as UTC, plus the local offset.
pub fn phone_utc(ct: &[u8], lt: Option<&[u8]>) -> Option<f64> {
    if ct.len() < 7 {
        return None;
    }
    let y = u16::from_le_bytes([ct[0], ct[1]]) as i64;
    let days = days_from_civil(y, ct[2] as i64, ct[3] as i64);
    let local = (days * 86_400 + ct[4] as i64 * 3600 + ct[5] as i64 * 60 + ct[6] as i64) as f64 + ct.get(8).copied().unwrap_or(0) as f64 / 256.0;
    let off = match lt {
        Some(l) if l.len() >= 2 && l[0] as i8 != -128 => (l[0] as i8 as i64 + if l[1] == 255 { 0 } else { l[1] as i64 }) * 900,
        _ => 0,
    };
    Some(local - off as f64)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn decode(short: u16, v: &[u8]) -> String {
    match short {
        0x2A19 => battery_level(v),
        0x2BED => level_status(v),
        0x2A1A => power_state(v),
        0x2A2B => current_time(v),
        0x2A0F => local_time(v),
        0x2A14 => reference_time(v),
        0x2A23 => format!("system ID {}", hex(v)),
        0x2A50 if v.len() >= 7 => format!(
            "PnP ID source {} vendor 0x{:04X} product 0x{:04X} version 0x{:04X}",
            v[0],
            le16(v, 1).unwrap_or(0),
            le16(v, 3).unwrap_or(0),
            le16(v, 5).unwrap_or(0)
        ),
        0x2A29 | 0x2A24 | 0x2A25 | 0x2A26 | 0x2A27 | 0x2A28 | 0x2A00 => format!("{:?}", String::from_utf8_lossy(v).trim_end_matches('\0')),
        _ => format!("raw {}", hex(v)),
    }
}

// ---------- Windows ----------

fn short(c: &GattCharacteristic) -> u16 {
    c.Uuid().ok().and_then(|g| short_of(&g)).unwrap_or(0)
}

fn now_utc_text() -> (f64, String) {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let secs = t as i64;
    let (y, m, d) = sysinfo::civil_from_days(secs.div_euclid(86_400));
    let r = secs.rem_euclid(86_400);
    (t, format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", r / 3600, r % 3600 / 60, r % 60))
}

pub fn run(ctx: Ctx, phone: &Phone, _opts: &Opts) {
    ctx.say("Read only, plus CCCD subscriptions for about 10 s. No prompts.");
    let Some(dev) = phone.le.clone() else {
        ctx.fail("device", "BluetoothLEDevice for the phone", &Fail::new("NOT_FOUND", "no LE record; pair the iPhone (an LE bond is needed for these services)"));
        ctx.set_status(Status::Unavailable, "no LE device");
        return;
    };
    ctx.ok(
        "device",
        "BluetoothLEDevice",
        &[],
        &format!(
            "id {:?} address {} ConnectionStatus {} paired {:?} protection {:?} access {:?}",
            phone.le_id.as_ref().map(|h| h.to_string()).unwrap_or_default(),
            dev.BluetoothAddress().map(bluetooth::addr::format_bt_address).unwrap_or_default(),
            crate::device::status_text(dev.ConnectionStatus()),
            bluetooth::devices::le_paired(&dev),
            dev.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.ProtectionLevel()).ok(),
            dev.DeviceAccessInformation().and_then(|a| a.CurrentStatus()).ok()
        ),
    );
    let session = gatt::session(ctx, &dev);
    gatt::wait_connected(&dev, 10);

    // GattServicesChanged (Service Changed is consumed by Windows)
    let ctx2 = ctx;
    let sc_tok = dev.GattServicesChanged(&windows::Foundation::TypedEventHandler::<BluetoothLEDevice, windows_core::IInspectable>::new(move |_, _| {
        ctx2.ev("service-changed", &[], "BluetoothLEDevice.GattServicesChanged (Service Changed indication)");
        Ok(())
    }));

    // 3: enumeration
    let svcs = gatt::services(ctx, "enumerate", &dev, BluetoothCacheMode::Uncached);
    let present: Vec<u16> = svcs.iter().filter_map(|s| s.Uuid().ok().and_then(|g| short_of(&g))).collect();
    for (s, n) in [(0x180F, "Battery"), (0x1805, "Current Time"), (0x180A, "Device Information"), (0x1801, "Generic Attribute")] {
        ctx.say(&format!("Service 0x{s:04X} {n}: {}", if present.contains(&s) { "present" } else { "absent" }));
    }
    let mut all_chars: Vec<GattCharacteristic> = Vec::new();
    for s in &svcs {
        let su = s.Uuid().ok().and_then(|g| short_of(&g)).unwrap_or(0);
        if ![0x180F, 0x1805, 0x180A, 0x1801].contains(&su) {
            continue;
        }
        for c in gatt::chars(ctx, "enumerate", s) {
            gatt::describe(ctx, "enumerate", &c, &format!("{su:04X}/{}", gatt::cuuid(&c)));
            all_chars.push(c);
        }
    }
    let shorts: Vec<u16> = all_chars.iter().map(short).collect();
    let extras: Vec<String> = [0x2BED, 0x2BEC, 0x2BE9, 0x2BEA, 0x2BEB, 0x2BEE, 0x2BEF, 0x2A1A, 0x2A14]
        .iter()
        .map(|u| format!("{u:04X} {}", if shorts.contains(u) { "present" } else { "absent" }))
        .collect();
    ctx.say(&format!("BAS 1.1 and optional characteristics: {}", extras.join(", ")));

    // 4-6: reads
    let mut values: Vec<(u16, Vec<u8>)> = Vec::new();
    for c in &all_chars {
        let sh = short(c);
        if !gatt::has(c, 1) {
            continue;
        }
        if let Ok(v) = gatt::read(ctx, "read", &format!("{sh:04X}"), c, |v| decode(sh, v)) {
            values.push((sh, v));
        }
    }
    if let Some(c) = all_chars.iter().find(|c| short(c) == 0x2A19) {
        let before = c.ProtectionLevel().ok();
        let _ = c.SetProtectionLevel(GattProtectionLevel::EncryptionRequired);
        let r = gatt::read(ctx, "read-encrypted", "2A19 with ProtectionLevel EncryptionRequired", c, battery_level);
        if let Some(b) = before {
            let _ = c.SetProtectionLevel(b);
        }
        let first = values.iter().find(|(s, _)| *s == 0x2A19).map(|(_, v)| v.clone());
        if let (Ok(v2), Some(v1)) = (&r, first) {
            ctx.say(&format!("2A19 plain vs encryption-required read: {} vs {}", hex(&v1), hex(v2)));
        }
    }
    let ct = values.iter().find(|(s, _)| *s == 0x2A2B).map(|(_, v)| v.clone());
    let lt = values.iter().find(|(s, _)| *s == 0x2A0F).map(|(_, v)| v.clone());
    let (pc, pc_text) = now_utc_text();
    if let Some(ct) = &ct {
        match phone_utc(ct, lt.as_deref()) {
            Some(p) => ctx.ok(
                "time",
                "phone UTC from 2A2B and 2A0F",
                ct,
                &format!("PC now {pc_text}; skew phone minus PC {:+.0} ms{}", (p - pc) * 1000.0, if lt.is_none() { " (no 2A0F: offset assumed 0)" } else { "" }),
            ),
            None => ctx.fail("time", "phone UTC", &Fail::new("INVALID", "Current Time value too short")),
        }
    }

    // 7-8: subscriptions for about 10 s
    let (tx, rx) = mpsc::channel::<Note>();
    let mut subs: Vec<(GattCharacteristic, i64, &'static str)> = Vec::new();
    for (sh, tag) in [(0x2A19u16, "2A19"), (0x2BED, "2BED"), (0x2A2B, "2A2B"), (0x2A1A, "2A1A"), (0x2A05, "2A05")] {
        let Some(c) = all_chars.iter().find(|c| short(c) == sh) else {
            if sh == 0x2A05 {
                ctx.skip("subscribe", "Service Changed 0x2A05 is not exposed by Windows (it consumes it and raises GattServicesChanged)");
            }
            continue;
        };
        let val = if gatt::has(c, 4) {
            Cccd::Notify
        } else if gatt::has(c, 5) {
            Cccd::Indicate
        } else {
            ctx.skip("subscribe", &format!("{tag} offers neither notify nor indicate"));
            continue;
        };
        match gatt::on_value(c, tag, tx.clone()) {
            Ok(t) => {
                if gatt::cccd(ctx, "subscribe", tag, c, val).is_ok() {
                    subs.push((c.clone(), t, tag));
                } else {
                    let _ = c.RemoveValueChanged(t);
                }
            }
            Err(f) => ctx.fail("subscribe", &format!("{tag} ValueChanged"), &f),
        }
    }
    let watch = |secs: u64, label: &str, last: &mut Vec<(&'static str, Vec<u8>, Instant)>| {
        ctx.say(&format!("{label}: logging notifications for {secs} s (plug or unplug the charger to see changes)."));
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(secs) {
            if let Ok(n) = rx.recv_timeout(Duration::from_millis(200)) {
                let sh = u16::from_str_radix(n.tag, 16).unwrap_or(0);
                let prev = last.iter().find(|(t, _, _)| *t == n.tag).map(|(_, v, at)| (v.clone(), at.elapsed().as_secs_f64()));
                let delta = match (&prev, sh) {
                    (Some((pv, s)), 0x2A19) => format!(", delta {:+} over {s:.1} s", *n.data.first().unwrap_or(&0) as i32 - *pv.first().unwrap_or(&0) as i32),
                    (Some((_, s)), _) => format!(", {s:.1} s since the previous"),
                    _ => ", first".into(),
                };
                ctx.ev(&format!("notify {}", n.tag), &n.data, &format!("{}{delta}", decode(sh, &n.data)));
                last.retain(|(t, _, _)| *t != n.tag);
                last.push((n.tag, n.data, n.at));
            }
        }
    };
    let mut last = Vec::new();
    watch(10, "Subscribed", &mut last);

    // 9: Windows' own battery value
    if let Some(la) = phone.le_addr() {
        let ids: Vec<String> = sysinfo::find_ids("BTHLE", &[&format!("{la:012X}")]).into_iter().chain(sysinfo::find_ids("BTHLEDEVICE", &[&format!("{la:012X}")])).collect();
        let key = sysinfo::devpkey(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5, 2);
        if ids.is_empty() {
            ctx.skip("devpkey", "no BTHLE device node for the phone's LE address");
        }
        for id in ids {
            match sysinfo::prop(&id, &key) {
                Ok(v) => ctx.ok("devpkey", &format!("DEVPKEY battery {{104EA319...}} 2 on {id}"), &[], &format!("{v}; 2A19 read {}", values.iter().find(|(s, _)| *s == 0x2A19).map(|(_, v)| battery_level(v)).unwrap_or_else(|| "n/a".into()))),
                Err(f) => ctx.fail("devpkey", &format!("DEVPKEY battery on {id}"), &f),
            }
        }
    }

    // 10: reconnect test
    if let Some(s) = &session {
        ctx.say("Reconnect test: releasing the maintained session for 3 s, then taking it again.");
        let _ = s.SetMaintainConnection(false);
        std::thread::sleep(Duration::from_secs(3));
        let up_before = bluetooth::devices::le_connected(&dev);
        let _ = s.SetMaintainConnection(true);
        let up = gatt::wait_connected(&dev, 10);
        ctx.ok("reconnect", "MaintainConnection false then true", &[], &format!("connected while released: {up_before}; connected again: {up}"));
        watch(4, "After reconnect (BAS says 2A19 is re-notified if it changed while disconnected)", &mut last);
    }

    for (c, t, tag) in subs {
        let _ = gatt::cccd(ctx, "teardown", tag, &c, Cccd::None);
        let _ = c.RemoveValueChanged(t);
    }
    if let Ok(t) = sc_tok {
        let _ = dev.RemoveGattServicesChanged(t);
    }
    let got_batt = values.iter().any(|(s, _)| *s == 0x2A19);
    let got_time = values.iter().any(|(s, _)| *s == 0x2A2B);
    let got_dis = values.iter().any(|(s, _)| *s == 0x2A24 || *s == 0x2A29);
    match (got_batt, got_time, got_dis) {
        (true, true, true) => ctx.set_status(Status::Available, "battery, current time and device information read"),
        (false, false, false) => ctx.set_status(Status::Unavailable, "no battery, time or device information values read"),
        _ => ctx.set_status(Status::Partial, &format!("battery {got_batt}, time {got_time}, device information {got_dis}")),
    }
    let _ = guid_text(&uuid16(0x180F));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery() {
        assert_eq!(battery_level(&[87]), "battery 87%");
        assert!(battery_level(&[101]).starts_with("INVALID"));
    }

    #[test]
    fn level_status_fields() {
        // present, wired yes, charging, level good, flags: battery level present (0x02), level 55
        let ps: u16 = 1 | (1 << 1) | (1 << 5) | (1 << 7);
        let b = ps.to_le_bytes();
        let s = level_status(&[0x02, b[0], b[1], 55]);
        assert!(s.contains("wired power yes") && s.contains("charge state charging") && s.contains("charge level good") && s.contains("battery level 55%"), "{s}");
        assert!(level_status(&[0]).starts_with("INVALID"));
    }

    #[test]
    fn time_values() {
        let ct = [0xEA, 0x07, 12, 13, 14, 30, 5, 7, 128, 0x01];
        let s = current_time(&ct);
        assert!(s.starts_with("2026-12-13 14:30:05 Sun +128/256 s"), "{s}");
        assert!(s.contains("manual update"));
        assert_eq!(local_time(&[(-20i8) as u8, 4]), "time zone -20 quarters (-5.00 h), DST +1 h");
        assert!(reference_time(&[6, 255, 0, 3]).contains("cellular network"));
        // 14:30:05.5 local at UTC-4 is 18:30:05.5 UTC
        let utc = phone_utc(&ct, Some(&[(-20i8) as u8, 4])).unwrap();
        assert_eq!(utc, 1_797_120_000.0 + 18.0 * 3600.0 + 30.0 * 60.0 + 5.5);
        assert!(power_state(&[0b1011_1011]).contains("present yes"));
        assert!(decode(0x2A50, &[1, 0x4C, 0, 0x0B, 0x76, 0, 1]).contains("vendor 0x004C"));
    }
}
