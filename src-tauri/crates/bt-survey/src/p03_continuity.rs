//! Protocol 3: Apple Continuity advertisements (company 0x004C), Instant Hotspot 0x0E included.
//! Read only: an unfiltered passive scan, an active scan with every packet sampled, and an
//! active scan with the Apple manufacturer filter and extended advertisements. Every Apple TLV
//! type is decoded per the research note (both readings where sources disagree), raw hex always,
//! and likely phone candidates are picked by bond address, RSSI and the iPhone signature.

use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::util::{be16, hex, le16, median};
use crate::Opts;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

// ---------- pure decoding ----------

/// Splits Apple manufacturer data into (type, value) TLVs; a length past the end stops the
/// loop and is reported.
pub fn tlvs(d: &[u8]) -> (Vec<(u8, Vec<u8>)>, Option<String>) {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 <= d.len() {
        let t = d[i];
        let l = d[i + 1] as usize;
        if i + 2 + l > d.len() {
            return (out, Some(format!("type 0x{t:02X} claims {l} bytes but only {} remain: {}", d.len() - i - 2, hex(&d[i..]))));
        }
        out.push((t, d[i + 2..i + 2 + l].to_vec()));
        i += 2 + l;
    }
    let tail = if i < d.len() { Some(format!("1 trailing byte: {}", hex(&d[i..]))) } else { None };
    (out, tail)
}

pub fn type_name(t: u8) -> &'static str {
    match t {
        0x02 => "iBeacon",
        0x03 => "AirPrint",
        0x05 => "AirDrop",
        0x06 => "HomeKit",
        0x07 => "Proximity Pairing",
        0x08 => "Hey Siri",
        0x09 => "AirPlay Target",
        0x0A => "AirPlay Source",
        0x0B => "Magic Switch / Watch Connection",
        0x0C => "Handoff",
        0x0D => "Tethering Target (Wi-Fi Settings)",
        0x0E => "Tethering Source (Instant Hotspot)",
        0x0F => "Nearby Action",
        0x10 => "Nearby Info",
        0x12 => "Find My / Offline Finding",
        _ => "undocumented",
    }
}

pub fn activity_name(n: u8) -> &'static str {
    match n {
        0x00 => "unknown",
        0x01 => "activity reporting disabled / recently updated",
        0x03 => "idle (locked screen)",
        0x05 => "audio playing, screen off",
        0x07 => "screen on (lock screen or transition)",
        0x09 => "screen on, video playing",
        0x0A => "watch on wrist and unlocked",
        0x0B => "recent user interaction (active user)",
        0x0D => "driving",
        0x0E => "phone call or FaceTime",
        _ => "not in the tables",
    }
}

/// apple_bleee's whole-byte phone-state table (heuristic).
pub fn phone_state_guess(b: u8) -> &'static str {
    match b {
        0x01 => "Disabled",
        0x03 => "Idle",
        0x05 => "Music",
        0x07 | 0x17 | 0x47 | 0x57 | 0x67 => "Lock screen",
        0x09 => "Video",
        0x0A | 0x0B | 0x11 | 0x1B | 0x1C | 0x4B | 0x5B | 0x6B => "Home screen",
        0x0D => "Driving",
        0x0E | 0x6E => "Incoming call",
        0x4E | 0x5E => "Outgoing call",
        0x13 | 0x18 | 0x1A | 0x23 | 0x5A => "Off",
        _ => "no guess",
    }
}

pub fn nettype_name(n: u16) -> String {
    match n {
        0 => "0 (4G GSM per furiousMAC, unknown per Celosia)".into(),
        1 => "1xRTT".into(),
        2 => "GPRS".into(),
        3 => "EDGE".into(),
        4 => "3G (EV-DO)".into(),
        5 => "3G".into(),
        6 => "4G".into(),
        7 => "LTE".into(),
        n => format!("unknown code {n}, possibly 5G"),
    }
}

pub fn action_name(t: u8) -> &'static str {
    match t {
        0x01 => "Apple TV Tap-to-Setup",
        0x04 => "Mobile Backup",
        0x05 => "Watch Setup",
        0x06 => "Apple TV Pair",
        0x07 => "Internet Relay",
        0x08 => "Wi-Fi Password",
        0x09 => "iOS Setup",
        0x0A => "Repair",
        0x0B => "Speaker Setup",
        0x0C => "Apple Pay",
        0x0D => "Whole Home Audio Setup",
        0x0E => "Developer Tools Pairing Request",
        0x0F => "Answered Call",
        0x10 => "Ended Call",
        0x11 => "DD Ping",
        0x12 => "DD Pong",
        0x13 => "Remote Auto Fill",
        0x14 => "Companion Link Prox",
        0x15 => "Remote Management",
        0x16 => "Remote Auto Fill Pong",
        0x17 => "Remote Display",
        _ => "unknown action",
    }
}

fn b(v: &[u8], i: usize) -> String {
    v.get(i).map(|x| format!("{x:02X}")).unwrap_or_else(|| "--".into())
}

fn field(off: usize, raw: &[u8], meaning: String) -> String {
    format!("    +{off:<2} [{}] {meaning}", hex(raw))
}

/// One decoded TLV as lines (field offset, raw hex, meaning).
pub fn decode(t: u8, v: &[u8]) -> Vec<String> {
    let mut l = vec![format!("  type 0x{t:02X} {} len {}: {}", type_name(t), v.len(), hex(v))];
    let g = |a: usize, n: usize| v.get(a..(a + n).min(v.len())).unwrap_or(&[]).to_vec();
    match t {
        0x10 => {
            if let Some(&b0) = v.first() {
                let lo = b0 & 0x0F;
                let hi = b0 >> 4;
                l.push(field(0, &[b0], format!(
                    "status/action: activity 0x{lo:X} ({}); high nibble 0x{hi:X} [{}]; whole-byte heuristic (apple_bleee): {}",
                    activity_name(lo),
                    crate::util::bit_names(hi as u64, &[(0, "primary iCloud device / location sharer"), (1, "unknown 0x20"), (2, "AirDrop receiving"), (3, "unknown 0x80")]),
                    phone_state_guess(b0)
                )));
            }
            if let Some(&b1) = v.get(1) {
                l.push(field(1, &[b1], format!(
                    "data flags 0x{b1:02X} [{}]; Wi-Fi {}",
                    crate::util::bit_names(b1 as u64, &[(0, "AirPods connected, screen on"), (1, "auth tag 4 bytes"), (2, "Wi-Fi on"), (3, "unknown 0x08"), (4, "auth tag present"), (5, "Apple Watch locked"), (6, "Watch Auto Unlock"), (7, "Auto Unlock")]),
                    if b1 & 0x04 != 0 { "on" } else { "off" }
                )));
                let tag_len = if b1 & 0x02 != 0 { 4 } else { 3 };
                if v.len() > 2 {
                    let tag = g(2, tag_len);
                    l.push(field(2, &tag, format!("auth tag ({} bytes)", tag.len())));
                    if v.len() > 2 + tag_len {
                        l.push(field(2 + tag_len, &v[2 + tag_len..], "extra bytes after the auth tag (newer iPhones; meaning unverified on iOS 26)".into()));
                    }
                }
            }
        }
        0x0C => {
            l.push(field(0, &g(0, 1), format!("version/clipboard 0x{} {}", b(v, 0), if v.first() == Some(&0x08) { "(clipboard copied)" } else { "" })));
            if v.len() >= 3 {
                l.push(field(1, &g(1, 2), format!("IV/sequence LE {} BE {}", le16(v, 1).unwrap_or(0), be16(v, 1).unwrap_or(0))));
            }
            l.push(field(3, &g(3, 1), "AES-GCM auth tag".into()));
            if v.len() > 4 {
                l.push(field(4, &v[4..], format!("encrypted payload ({} bytes)", v.len() - 4)));
            }
        }
        0x0E => {
            l.push(field(0, &g(0, 1), format!("version 0x{}", b(v, 0))));
            l.push(field(1, &g(1, 1), format!("flags 0x{}", b(v, 1))));
            if v.len() >= 6 {
                let a_batt = v[2] as u16;
                let a_net_le = le16(v, 3).unwrap();
                let a_net_be = be16(v, 3).unwrap();
                let b_batt_le = le16(v, 2).unwrap();
                let b_batt_be = be16(v, 2).unwrap();
                let b_net = v[4] as u16;
                let bars = v[5];
                let a_ok = a_batt <= 100 && (a_net_be <= 8 || a_net_le <= 8);
                let b_ok = (b_batt_le <= 100 || b_batt_be <= 100) && b_net <= 8;
                l.push(field(2, &g(2, 3), format!(
                    "reading A (furiousMAC): battery {a_batt}% network u16 LE {a_net_le} / BE {a_net_be} = {} [{}]",
                    nettype_name(a_net_be.min(a_net_le)),
                    if a_ok { "passes sanity checks" } else { "fails sanity checks" }
                )));
                l.push(field(2, &g(2, 3), format!(
                    "reading B (Celosia): battery u16 LE {b_batt_le} / BE {b_batt_be} network {} [{}]",
                    nettype_name(b_net),
                    if b_ok { "passes sanity checks" } else { "fails sanity checks" }
                )));
                if v[3] == 0 && v[2] <= 100 {
                    l.push("    both readings agree: battery = byte 2, network = byte 4".to_string());
                }
                l.push(field(5, &[bars], format!("signal bars {bars} (documented 0-4; 5 seen in samples)")));
                if v.len() > 6 {
                    l.push(field(6, &v[6..], "extra bytes (length differs from the documented 6)".into()));
                }
            }
        }
        0x0D => l.push(field(0, &g(0, 4), "identifier derived from the iCloud DSID (rotates every 24 h, same on all devices of the account)".into())),
        0x0F => {
            l.push(field(0, &g(0, 1), format!("action flags 0x{}", b(v, 0))));
            let at = v.get(1).copied().unwrap_or(0);
            l.push(field(1, &g(1, 1), format!("action type 0x{at:02X} {}", action_name(at))));
            l.push(field(2, &g(2, 3), "auth tag".into()));
            if v.len() > 5 {
                let p = &v[5..];
                match at {
                    0x08 => {
                        for (i, n) in ["Apple ID", "phone number", "email", "SSID"].iter().enumerate() {
                            if let Some(h) = p.get(i * 3..i * 3 + 3) {
                                l.push(field(5 + i * 3, h, format!("{n} hash (first 3 bytes of SHA-256)")));
                            }
                        }
                    }
                    0x09 => {
                        let c = p.first().copied().unwrap_or(0);
                        let class = match c >> 4 {
                            0x2 => "iPhone",
                            0x4 => "iPod",
                            0x6 => "iPad",
                            0x8 => "HomePod",
                            0xA => "Mac",
                            0xC => "Apple TV",
                            0xE => "Watch",
                            _ => "unknown",
                        };
                        l.push(field(5, &[c], format!("device class {class}, model nibble 0x{:X}", c & 0x0F)));
                        if let Some(&col) = p.get(1) {
                            l.push(field(6, &[col], format!("color 0x{col:02X}")));
                        }
                        if let Some(&os) = p.get(2) {
                            l.push(field(7, &[os], format!("OS version {os}")));
                        }
                    }
                    _ => l.push(field(5, p, "action parameters".into())),
                }
            }
        }
        0x05 => {
            l.push(field(0, &g(0, 8), "zero padding".into()));
            l.push(field(8, &g(8, 1), format!("version 0x{}", b(v, 8))));
            for (i, n) in ["Apple ID", "phone", "email", "email2"].iter().enumerate() {
                l.push(field(9 + i * 2, &g(9 + i * 2, 2), format!("{n} hash (first 2 bytes of SHA-256)")));
            }
        }
        0x07 => {
            l.push(field(0, &g(0, 1), "prefix (0x01)".into()));
            let model = be16(v, 1).unwrap_or(0);
            let mname = match model {
                0x0220 => "AirPods",
                0x0320 => "Powerbeats3",
                0x0520 => "BeatsX",
                0x0620 => "Beats Solo3",
                _ => "other",
            };
            l.push(field(1, &g(1, 2), format!("device model 0x{model:04X} {mname}")));
            l.push(field(3, &g(3, 1), format!("UTP 0x{} (1 in ear, 2 in case, 3 airplane)", b(v, 3))));
            if let Some(&bt) = v.get(4) {
                l.push(field(4, &[bt], format!("battery left {}0% right {}0% (apple_bleee reading)", bt >> 4, bt & 0xF)));
            }
            l.push(field(5, &g(5, 1), "charging bits and case battery".into()));
            l.push(field(6, &g(6, 1), format!("lid open count {}", v.get(6).copied().unwrap_or(0))));
            l.push(field(7, &g(7, 1), format!("color 0x{}", b(v, 7))));
            if v.len() > 9 {
                l.push(field(9, &v[9..], "encrypted payload".into()));
            }
        }
        0x08 => {
            l.push(field(0, &g(0, 2), "perceptual hash".into()));
            l.push(field(2, &g(2, 1), format!("SNR {}", v.get(2).copied().unwrap_or(0))));
            l.push(field(3, &g(3, 1), format!("confidence {}", v.get(3).copied().unwrap_or(0))));
            let dc = be16(v, 4).unwrap_or(0);
            l.push(field(4, &g(4, 2), format!("device class 0x{dc:04X} {}", match dc {
                2 => "iPhone",
                3 => "iPad",
                9 => "MacBook",
                0x0A => "Watch",
                _ => "other",
            })));
            l.push(field(6, &g(6, 1), "random".into()));
        }
        0x09 => {
            l.push(field(0, &g(0, 1), "flags".into()));
            l.push(field(1, &g(1, 1), "config seed".into()));
            if v.len() >= 6 {
                l.push(field(2, &g(2, 4), format!("IPv4 {}.{}.{}.{}", v[2], v[3], v[4], v[5])));
            }
        }
        0x0B => {
            l.push(field(0, &g(0, 2), "data".into()));
            let c = v.get(2).copied().unwrap_or(0);
            l.push(field(2, &[c], format!("wrist confidence 0x{c:02X} {}", match c {
                0x03 => "not on wrist",
                0x1F => "wrist detection disabled",
                0x3F => "on wrist",
                _ => "other",
            })));
        }
        0x12 => {
            let st = v.first().copied().unwrap_or(0);
            let batt = match st >> 6 {
                0 => "full",
                1 => "medium",
                2 => "low",
                _ => "critical",
            };
            l.push(field(0, &[st], format!("status 0x{st:02X}, maintained {}, battery {batt} (if maintained)", st & 0x04 != 0)));
            l.push(field(1, &g(1, 22), "public key bytes 6..27".into()));
            l.push(field(23, &g(23, 1), "key bits (bits 6-7 of key byte 0)".into()));
            l.push(field(24, &g(24, 1), "hint (byte 5 of the primary key's address)".into()));
        }
        0x02 => {
            if v.len() >= 21 {
                l.push(field(0, &v[0..16], "proximity UUID".into()));
                l.push(field(16, &v[16..18], format!("major {} (big-endian)", be16(v, 16).unwrap())));
                l.push(field(18, &v[18..20], format!("minor {} (big-endian)", be16(v, 18).unwrap())));
                l.push(field(20, &v[20..21], format!("measured power {} dBm", v[20] as i8)));
            }
        }
        0x03 => {
            l.push(field(0, &g(0, 1), "address type".into()));
            l.push(field(1, &g(1, 1), "resource path type".into()));
            l.push(field(2, &g(2, 1), "security type".into()));
            l.push(field(3, &g(3, 2), format!("QID or TCP port {}", be16(v, 3).unwrap_or(0))));
            l.push(field(5, &g(5, 16), "IPv4/IPv6 address".into()));
            l.push(field(21, &g(21, 1), "measured power".into()));
        }
        0x06 => {
            l.push(field(0, &g(0, 1), "advertising interval and length".into()));
            l.push(field(1, &g(1, 1), "status flags".into()));
            l.push(field(2, &g(2, 6), "device ID".into()));
            l.push(field(8, &g(8, 2), format!("category 0x{:04X}", be16(v, 8).unwrap_or(0))));
            l.push(field(10, &g(10, 2), "global state number".into()));
            l.push(field(12, &g(12, 1), "configuration number".into()));
            l.push(field(13, &g(13, 1), "compatible version".into()));
        }
        _ => l.push("    undocumented type: raw bytes only".into()),
    }
    l
}

/// Address subtype from the top two bits (only meaningful for random addresses).
pub fn addr_subtype(addr: u64, random: bool) -> &'static str {
    if !random {
        return "public";
    }
    match (addr >> 46) & 0b11 {
        0b01 => "resolvable private (RPA)",
        0b00 => "non-resolvable private",
        0b11 => "static random",
        _ => "reserved",
    }
}

// ---------- Windows scan ----------

#[derive(Clone, Debug)]
struct Frame {
    t_ms: u64,
    pass: &'static str,
    addr: u64,
    random: bool,
    rssi: i16,
    adv_type: String,
    flags_text: String,
    tx_power: Option<i16>,
    name: String,
    uuids: Vec<String>,
    sections: Vec<(u8, Vec<u8>)>,
    apple: Vec<Vec<u8>>,
    flags_ad: Option<u8>,
}

fn scan(ctx: Ctx, pass: &'static str, secs: u64, active: bool, extended: bool, apple_filter: bool, sample_all: bool) -> Vec<Frame> {
    use windows::core::Ref;
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisementReceivedEventArgs as Args, BluetoothLEAdvertisementWatcher as Watcher, BluetoothLEAdvertisementWatcherStoppedEventArgs as Stopped,
        BluetoothLEManufacturerData, BluetoothLEScanningMode,
    };
    use windows::Foundation::TypedEventHandler;
    let req = format!(
        "BluetoothLEAdvertisementWatcher {} {}{}{}",
        if active { "Active" } else { "Passive" },
        if extended { "AllowExtendedAdvertisements " } else { "" },
        if apple_filter { "ManufacturerData filter 0x004C " } else { "unfiltered " },
        if sample_all { "SamplingInterval 0" } else { "" }
    );
    let w = match Watcher::new() {
        Ok(w) => w,
        Err(e) => {
            ctx.fail(pass, &req, &crate::util::Fail::hr(&e));
            return vec![];
        }
    };
    let _ = w.SetScanningMode(if active { BluetoothLEScanningMode::Active } else { BluetoothLEScanningMode::Passive });
    if extended {
        let present = windows::Foundation::Metadata::ApiInformation::IsPropertyPresent(
            &crate::winrt::hs("Windows.Devices.Bluetooth.Advertisement.BluetoothLEAdvertisementWatcher"),
            &crate::winrt::hs("AllowExtendedAdvertisements"),
        )
        .unwrap_or(false);
        if present {
            if let Err(e) = w.SetAllowExtendedAdvertisements(true) {
                ctx.fail(pass, "SetAllowExtendedAdvertisements(true)", &crate::util::Fail::hr(&e));
            }
        } else {
            ctx.skip(pass, "AllowExtendedAdvertisements is not present on this build (n/a)");
        }
    }
    if sample_all {
        use windows::core::Interface;
        let r = (|| -> windows_core::Result<()> {
            let f = w.SignalStrengthFilter()?;
            let v = windows::Foundation::PropertyValue::CreateTimeSpan(windows::Foundation::TimeSpan { Duration: 0 })?
                .cast::<windows::Foundation::IReference<windows::Foundation::TimeSpan>>()?;
            f.SetSamplingInterval(&v)?;
            w.SetSignalStrengthFilter(&f)
        })();
        if let Err(e) = r {
            ctx.fail(pass, "SignalStrengthFilter.SamplingInterval = 0", &crate::util::Fail::hr(&e));
        }
    }
    if apple_filter {
        let r = (|| -> windows_core::Result<()> {
            let md = BluetoothLEManufacturerData::new()?;
            md.SetCompanyId(0x004C)?;
            w.AdvertisementFilter()?.Advertisement()?.ManufacturerData()?.Append(&md)
        })();
        if let Err(e) = r {
            ctx.fail(pass, "AdvertisementFilter ManufacturerData 0x004C", &crate::util::Fail::hr(&e));
        }
    }
    let (tx, rx) = mpsc::channel::<Frame>();
    let tok = w.Received(&TypedEventHandler::<Watcher, Args>::new(move |_, a: Ref<Args>| {
        let Ok(a) = a.ok() else { return Ok(()) };
        let adv = a.Advertisement()?;
        let random = a.BluetoothAddressType().map(|t| t.0 == 1).unwrap_or(false);
        let mut sections = Vec::new();
        if let Ok(ds) = adv.DataSections() {
            for s in ds {
                sections.push((s.DataType().unwrap_or(0), s.Data().map(|b| crate::winrt::bytes(&b)).unwrap_or_default()));
            }
        }
        let mut apple = Vec::new();
        if let Ok(md) = adv.ManufacturerData() {
            for m in md {
                if m.CompanyId().unwrap_or(0) == 0x004C {
                    apple.push(m.Data().map(|b| crate::winrt::bytes(&b)).unwrap_or_default());
                }
            }
        }
        let flags_ad = sections.iter().find(|(t, _)| *t == 0x01).and_then(|(_, v)| v.first().copied());
        let f = Frame {
            t_ms: crate::util::t_ms(),
            pass,
            addr: a.BluetoothAddress().unwrap_or(0),
            random,
            rssi: a.RawSignalStrengthInDBm().unwrap_or(0),
            adv_type: format!("{:?}", a.AdvertisementType().map(|t| t.0).unwrap_or(-1)),
            flags_text: format!(
                "connectable {:?} scannable {:?} scan_response {:?} directed {:?} anonymous {:?}",
                a.IsConnectable().ok(),
                a.IsScannable().ok(),
                a.IsScanResponse().ok(),
                a.IsDirected().ok(),
                a.IsAnonymous().ok()
            ),
            tx_power: a.TransmitPowerLevelInDBm().ok().and_then(|r| r.Value().ok()),
            name: adv.LocalName().map(|n| n.to_string()).unwrap_or_default(),
            uuids: adv.ServiceUuids().map(|v| v.into_iter().map(|g| crate::winrt::guid_text(&g)).collect()).unwrap_or_default(),
            sections,
            apple,
            flags_ad,
        };
        let _ = tx.send(f);
        Ok(())
    }));
    let stop_tok = w.Stopped(&TypedEventHandler::<Watcher, Stopped>::new(move |_, a: Ref<Stopped>| {
        if let Ok(a) = a.ok() {
            ctx.ev(pass, &[], &format!("watcher Stopped, error {:?}", a.Error().ok()));
        }
        Ok(())
    }));
    if let Err(e) = w.Start() {
        ctx.fail(pass, &req, &crate::util::Fail::hr(&e));
        return vec![];
    }
    ctx.ok(pass, &req, &[], &format!("started, status {:?}; scanning {secs} s", w.Status().ok()));
    let t0 = Instant::now();
    let mut frames: Vec<Frame> = Vec::new();
    let mut next_summary = 5;
    while t0.elapsed() < Duration::from_secs(secs) {
        if let Ok(f) = rx.recv_timeout(Duration::from_millis(100)) {
            frames.push(f);
        }
        if t0.elapsed().as_secs() >= next_summary {
            next_summary += 5;
            // strongest Nearby Info sender so far: address, RSSI, activity, Wi-Fi, Handoff IV, last 0x0E
            let best = frames
                .iter()
                .filter(|f| f.apple.iter().any(|m| tlvs(m).0.iter().any(|(t, _)| *t == 0x10)))
                .max_by_key(|f| f.rssi);
            if let Some(f) = best {
                let ts: Vec<(u8, Vec<u8>)> = f.apple.iter().flat_map(|m| tlvs(m).0).collect();
                let ni = ts.iter().find(|(t, _)| *t == 0x10).map(|(_, v)| v.clone()).unwrap_or_default();
                let iv = ts.iter().find(|(t, _)| *t == 0x0C).and_then(|(_, v)| le16(v, 1));
                let hot = frames.iter().rev().flat_map(|f| f.apple.iter().flat_map(|m| tlvs(m).0)).find(|(t, _)| *t == 0x0E).map(|(_, v)| hex(&v));
                crate::log::line(&format!(
                    "              [{pass} +{} s] {} frames; strongest Nearby Info {} rssi {} activity {} Wi-Fi {} Handoff IV {:?} last 0x0E {:?}",
                    t0.elapsed().as_secs(),
                    frames.len(),
                    bluetooth::addr::format_bt_address(f.addr),
                    f.rssi,
                    ni.first().map(|b| format!("0x{:X}", b & 0xF)).unwrap_or_default(),
                    ni.get(1).map(|b| if b & 4 != 0 { "on" } else { "off" }).unwrap_or("?"),
                    iv,
                    hot
                ));
            }
        }
    }
    let _ = w.Stop();
    std::thread::sleep(Duration::from_millis(200));
    while let Ok(f) = rx.try_recv() {
        frames.push(f);
    }
    if let Ok(t) = tok {
        let _ = w.RemoveReceived(t);
    }
    if let Ok(t) = stop_tok {
        let _ = w.RemoveStopped(t);
    }
    ctx.ok(pass, "scan finished", &[], &format!("{} advertisement events, {} with Apple data", frames.len(), frames.iter().filter(|f| !f.apple.is_empty()).count()));
    frames
}

fn frame_line(f: &Frame) -> String {
    format!(
        "t={} pass={} addr={} ({}) rssi={} type={} {} tx_power={} flags_ad={} name={:?} uuids=[{}] sections=[{}]",
        f.t_ms,
        f.pass,
        bluetooth::addr::format_bt_address(f.addr),
        addr_subtype(f.addr, f.random),
        f.rssi,
        f.adv_type,
        f.flags_text,
        f.tx_power.map(|p| p.to_string()).unwrap_or_else(|| "absent".into()),
        f.flags_ad.map(|x| format!("0x{x:02X}")).unwrap_or_else(|| "absent".into()),
        f.name,
        f.uuids.join(","),
        f.sections.iter().map(|(t, v)| format!("0x{t:02X}:{}", crate::util::hex_compact(v))).collect::<Vec<_>>().join(" ")
    )
}

pub fn run(ctx: Ctx, phone: &Phone, _opts: &Opts) {
    ctx.say("Read only: scanning about 20 s (8 s passive, 8 s active with every packet sampled, 4 s active with the Apple filter and extended advertisements).");
    ctx.say("Optional while it runs: lock and unlock the phone, or toggle Wi-Fi on the phone yourself, to see the Nearby Info activity and Wi-Fi bits change.");
    let mut frames = scan(ctx, "passive", 8, false, false, false, false);
    frames.extend(scan(ctx, "active", 8, true, false, false, true));
    frames.extend(scan(ctx, "active-apple-ext", 4, true, true, true, false));

    // every frame to a file and the text log
    let all: Vec<String> = frames.iter().map(frame_line).collect();
    ctx.save("adverts_all.txt", all.join("\r\n").as_bytes());
    let per_pass: BTreeMap<&str, usize> = frames.iter().fold(BTreeMap::new(), |mut m, f| {
        *m.entry(f.pass).or_insert(0) += 1;
        m
    });
    ctx.say(&format!("Frames per pass: {per_pass:?}; scan responses: {}", frames.iter().filter(|f| f.flags_text.contains("scan_response Some(true)")).count()));

    // decode Apple frames, printing each address's content once per change
    let mut last: BTreeMap<u64, Vec<Vec<u8>>> = BTreeMap::new();
    let mut seen_types: BTreeMap<u8, usize> = BTreeMap::new();
    let mut decoded_file = String::new();
    for f in frames.iter().filter(|f| !f.apple.is_empty()) {
        let changed = last.get(&f.addr) != Some(&f.apple);
        let mut lines = Vec::new();
        for md in &f.apple {
            let (ts, tail) = tlvs(md);
            for (t, v) in &ts {
                *seen_types.entry(*t).or_insert(0) += 1;
                lines.extend(decode(*t, v));
            }
            if let Some(tail) = tail {
                lines.push(format!("  truncated: {tail}"));
            }
        }
        decoded_file.push_str(&format!("{}\n{}\n", frame_line(f), lines.join("\n")));
        if changed {
            last.insert(f.addr, f.apple.clone());
            ctx.ev(
                f.pass,
                &f.apple.concat(),
                &format!("Apple advert from {} ({}) rssi {} flags_ad {}", bluetooth::addr::format_bt_address(f.addr), addr_subtype(f.addr, f.random), f.rssi, f.flags_ad.map(|x| format!("0x{x:02X}")).unwrap_or_else(|| "absent".into())),
            );
            for l in &lines {
                crate::log::line(&format!("            {l}"));
            }
        }
    }
    ctx.save("adverts_apple_decoded.txt", decoded_file.as_bytes());
    ctx.say(&format!(
        "Apple TLV types seen: {}",
        seen_types.iter().map(|(t, n)| format!("0x{t:02X} {} x{n}", type_name(*t))).collect::<Vec<_>>().join(", ")
    ));
    if !seen_types.contains_key(&0x0E) {
        ctx.say("No 0x0E Instant Hotspot frame: expected unless a Mac or iPad on the same iCloud account has its Wi-Fi menu open nearby. Not a failure.");
    }

    // candidates: bonded identity address, then iPhone signature with strongest median RSSI
    let mut bonded: Vec<u64> = phone.le_addr().into_iter().collect();
    for di in bluetooth::devices::find_le_by_pairing(true).unwrap_or_default() {
        if let Ok(d) = di.Id().and_then(|id| bluetooth::devices::open_le(&id)) {
            if let Ok(a) = d.BluetoothAddress() {
                if !bonded.contains(&a) {
                    bonded.push(a);
                }
            }
        }
    }
    let resolved: Vec<&Frame> = frames.iter().filter(|f| bonded.contains(&f.addr)).collect();
    if resolved.is_empty() {
        ctx.say("No frame carried a bonded identity address: the controller does not resolve the phone's RPA here (strategy 1 unsupported or the phone was not advertising). Falling back to RSSI and signature.");
    } else {
        ctx.ok("identify", "frames from a bonded identity address (resolved by the controller)", &[], &format!("{} frames from {}", resolved.len(), bluetooth::addr::format_bt_address(resolved[0].addr)));
    }
    let mut by_addr: BTreeMap<u64, Vec<&Frame>> = BTreeMap::new();
    for f in frames.iter().filter(|f| f.apple.iter().any(|m| tlvs(m).0.iter().any(|(t, _)| *t == 0x10))) {
        by_addr.entry(f.addr).or_default().push(f);
    }
    let mut cands: Vec<(i32, u64, usize, bool)> = by_addr
        .iter()
        .map(|(a, fs)| {
            let mut r: Vec<i32> = fs.iter().map(|f| f.rssi as i32).collect();
            let sig = fs.iter().any(|f| f.flags_ad == Some(0x1A));
            (median(&mut r).unwrap_or(-127), *a, fs.len(), sig)
        })
        .collect();
    cands.sort_by_key(|c| std::cmp::Reverse(c.0));
    for (i, (med, a, n, sig)) in cands.iter().take(8).enumerate() {
        let fs = &by_addr[a];
        let lastf = fs.last().unwrap();
        let (ts, _) = tlvs(lastf.apple.first().map(|v| v.as_slice()).unwrap_or(&[]));
        let ni = ts.iter().find(|(t, _)| *t == 0x10).map(|(_, v)| v.clone()).unwrap_or_default();
        let ho = ts.iter().find(|(t, _)| *t == 0x0C).map(|(_, v)| v.clone());
        ctx.ok(
            "identify",
            &format!("candidate {}", i + 1),
            &ni,
            &format!(
                "{} ({}) median RSSI {med} dBm over {n} frames, iPhone signature (flags 0x1A + 0x10) {}, bonded {}, activity {}, Wi-Fi {}, Handoff IV {}{}",
                bluetooth::addr::format_bt_address(*a),
                addr_subtype(*a, lastf.random),
                if *sig { "yes" } else { "no" },
                bonded.contains(a),
                ni.first().map(|b| format!("0x{:X} {}", b & 0xF, activity_name(b & 0xF))).unwrap_or_default(),
                ni.get(1).map(|b| if b & 4 != 0 { "on" } else { "off" }).unwrap_or("?"),
                ho.as_ref().and_then(|v| le16(v, 1)).map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
                if i == 0 { " <- most likely this phone (strongest)" } else { "" }
            ),
        );
    }
    if cands.is_empty() {
        ctx.fail("identify", "find an iPhone Nearby Info advert", &crate::util::Fail::new("NO_APPLE_FRAMES", "no Apple 0x10 frames: radio duty cycle, driver filtering, or no Apple devices nearby"));
        ctx.set_status(Status::Unavailable, "no Apple Nearby Info frames received");
    } else {
        ctx.set_status(
            Status::Available,
            &format!("{} Apple frames, {} Nearby Info senders; 0x0E {}", frames.iter().filter(|f| !f.apple.is_empty()).count(), cands.len(), if seen_types.contains_key(&0x0E) { "seen" } else { "not seen (needs a same-account Mac or iPad)" }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tlv_loop_and_truncation() {
        // Nearby Info then Handoff
        let d = [0x10, 0x05, 0x0B, 0x1C, 0xAA, 0xBB, 0xCC, 0x0C, 0x0E, 0x08, 0x34, 0x12, 0x99, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let (ts, tail) = tlvs(&d);
        assert_eq!(ts.len(), 2);
        assert!(tail.is_none());
        assert_eq!(ts[0].0, 0x10);
        let (ts, tail) = tlvs(&[0x10, 0x09, 0x01]);
        assert!(ts.is_empty());
        assert!(tail.unwrap().contains("claims 9 bytes"));
    }

    #[test]
    fn nearby_info() {
        let l = decode(0x10, &[0x0B, 0x1C, 0xAA, 0xBB, 0xCC]).join("\n");
        assert!(l.contains("recent user interaction"), "{l}");
        assert!(l.contains("Wi-Fi on"));
        assert!(l.contains("auth tag (3 bytes)"));
        let l = decode(0x10, &[0x03, 0x18, 1, 2, 3, 0x80]).join("\n");
        assert!(l.contains("idle"));
        assert!(l.contains("Wi-Fi off"));
        assert!(l.contains("extra bytes"));
    }

    #[test]
    fn tethering_source_both_readings() {
        // furiousMAC example: version 01, flags 00, battery 87, network 7 (LTE), bars 5
        let l = decode(0x0E, &[0x01, 0x00, 87, 0x00, 0x07, 0x05]).join("\n");
        assert!(l.contains("reading A (furiousMAC): battery 87%"), "{l}");
        assert!(l.contains("reading B (Celosia)"));
        assert!(l.contains("LTE"));
        assert!(l.contains("both readings agree"));
        assert!(l.contains("signal bars 5"));
        assert!(decode(0x0E, &[1, 0, 50, 0, 9, 3]).join("\n").contains("possibly 5G"));
    }

    #[test]
    fn handoff_and_action() {
        let l = decode(0x0C, &[0x08, 0x34, 0x12, 0x99, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]).join("\n");
        assert!(l.contains("clipboard copied"));
        assert!(l.contains("LE 4660 BE 13330"));
        let l = decode(0x0F, &[0x40, 0x08, 1, 2, 3, 0xA1, 0xA2, 0xA3, 0xB1, 0xB2, 0xB3, 0xC1, 0xC2, 0xC3, 0xD1, 0xD2, 0xD3]).join("\n");
        assert!(l.contains("Wi-Fi Password") && l.contains("SSID hash"));
        let l = decode(0x0F, &[0x00, 0x09, 1, 2, 3, 0x21, 0x02, 0x0A]).join("\n");
        assert!(l.contains("device class iPhone") && l.contains("OS version 10"));
    }

    #[test]
    fn other_types() {
        assert!(decode(0x07, &[0x01, 0x02, 0x20, 0x01, 0x98, 0, 3, 0, 0]).join("\n").contains("AirPods"));
        assert!(decode(0x0B, &[0, 0, 0x3F]).join("\n").contains("on wrist"));
        assert!(decode(0x02, &[0; 21]).join("\n").contains("measured power"));
        assert!(decode(0x55, &[1]).join("\n").contains("undocumented"));
        assert_eq!(addr_subtype(0x4000_0000_0000, true), "resolvable private (RPA)");
        assert_eq!(addr_subtype(0xC000_0000_0000, true), "static random");
        assert_eq!(addr_subtype(1, false), "public");
        assert_eq!(phone_state_guess(0x0E), "Incoming call");
    }
}
