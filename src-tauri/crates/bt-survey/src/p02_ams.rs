//! Protocol 2: Apple Media Service over LE GATT. Implements the research note's phases:
//! environment, discovery, negative tests before subscribing, subscribe, ordered registration,
//! Entity Attribute read-back of all 11 pairs, malformed frames, the command sweep (behind one
//! prompt), timing and truncation in a live window, re-registration semantics and teardown.

use crate::device::Phone;
use crate::gatt::{self, Note};
use crate::log::{Ctx, Status};
use crate::util::{hex, Fail};
use crate::{console, Opts};
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Devices::Bluetooth::GenericAttributeProfile::{GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Cccd, GattWriteOption};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};

pub const SERVICE: u128 = 0x89D3502B_0F36_433A_8EF4_C502AD55F8DC;
pub const REMOTE_COMMAND: u128 = 0x9B3C81D8_57B1_4A8A_B8DF_0E56F7CA51C2;
pub const ENTITY_UPDATE: u128 = 0x2F7CABCE_808D_411F_9A0C_BB92BA96C102;
pub const ENTITY_ATTRIBUTE: u128 = 0xC6B2F38C_23AB_46D8_A6AB_A3A870BBD5D7;

// ---------- pure protocol ----------

pub fn command_name(c: u8) -> String {
    match c {
        0 => "Play".into(),
        1 => "Pause".into(),
        2 => "TogglePlayPause".into(),
        3 => "NextTrack".into(),
        4 => "PreviousTrack".into(),
        5 => "VolumeUp".into(),
        6 => "VolumeDown".into(),
        7 => "AdvanceRepeatMode".into(),
        8 => "AdvanceShuffleMode".into(),
        9 => "SkipForward".into(),
        10 => "SkipBackward".into(),
        11 => "LikeTrack".into(),
        12 => "DislikeTrack".into(),
        13 => "BookmarkTrack".into(),
        x => format!("unknown_{x}"),
    }
}

pub fn entity_name(e: u8) -> String {
    match e {
        0 => "Player".into(),
        1 => "Queue".into(),
        2 => "Track".into(),
        x => format!("Entity{x}"),
    }
}

pub fn attr_name(e: u8, a: u8) -> String {
    let n = match (e, a) {
        (0, 0) => "Name",
        (0, 1) => "PlaybackInfo",
        (0, 2) => "Volume",
        (1, 0) => "Index",
        (1, 1) => "Count",
        (1, 2) => "ShuffleMode",
        (1, 3) => "RepeatMode",
        (2, 0) => "Artist",
        (2, 1) => "Album",
        (2, 2) => "Title",
        (2, 3) => "Duration",
        _ => return format!("Attr{a}"),
    };
    n.into()
}

pub const PAIRS: &[(u8, u8)] = &[(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (1, 3), (2, 0), (2, 1), (2, 2), (2, 3)];

pub fn rc_list_text(b: &[u8]) -> String {
    if b.is_empty() {
        return "empty supported list".into();
    }
    b.iter().map(|c| command_name(*c)).collect::<Vec<_>>().join(", ")
}

/// Decoded meaning of an attribute value.
pub fn value_text(e: u8, a: u8, v: &[u8]) -> String {
    let s = String::from_utf8_lossy(v).to_string();
    match (e, a) {
        (0, 1) => {
            let p: Vec<&str> = s.split(',').collect();
            let state = match p.first().and_then(|x| x.trim().parse::<u32>().ok()) {
                Some(0) => "Paused",
                Some(1) => "Playing",
                Some(2) => "Rewinding",
                Some(3) => "FastForwarding",
                _ => "unknown",
            };
            format!("state {} ({state}) rate {} elapsed {} s", p.first().unwrap_or(&""), p.get(1).unwrap_or(&""), p.get(2).unwrap_or(&""))
        }
        (0, 2) => format!("volume {s} (0 to 1)"),
        (1, 2) | (1, 3) => format!(
            "{s} ({})",
            match (a, s.trim().parse::<u32>().ok()) {
                (_, Some(0)) => "Off",
                (2, Some(1)) | (3, Some(1)) => "One",
                (_, Some(2)) => "All",
                _ => "unknown",
            }
        ),
        (2, 3) => match s.trim().parse::<f64>() {
            Ok(d) => format!("{s} s ({}:{:02})", (d / 60.0) as u64, (d % 60.0) as u64),
            Err(_) => format!("{s:?} (not a number; live stream?)"),
        },
        _ => format!("{s:?}"),
    }
}

/// Entity Update notification: entity, attribute, flags, value.
pub fn parse_eu(b: &[u8]) -> Option<(u8, u8, u8, Vec<u8>)> {
    if b.len() < 3 {
        return None;
    }
    Some((b[0], b[1], b[2], b[3..].to_vec()))
}

pub fn eu_text(b: &[u8]) -> String {
    match parse_eu(b) {
        Some((e, a, f, v)) => format!(
            "E={} A={} flags=0x{f:02X}{}{} len={} value={}",
            entity_name(e),
            attr_name(e, a),
            if f & 1 != 0 { " [TRUNC]" } else { "" },
            if f & 0xFE != 0 { " [reserved flag bits set]" } else { "" },
            v.len(),
            value_text(e, a, &v)
        ),
        None => format!("MALFORMED Entity Update ({} bytes)", b.len()),
    }
}

/// Extrapolated elapsed: elapsed + (now - received) * rate.
pub fn extrapolate(pinfo: &str, secs_since: f64) -> Option<f64> {
    let p: Vec<&str> = pinfo.split(',').collect();
    let rate: f64 = p.get(1)?.trim().parse().ok()?;
    let el: f64 = p.get(2)?.trim().parse().ok()?;
    Some(el + secs_since * rate)
}

// ---------- Windows ----------

#[derive(Default, Clone, Debug)]
struct PairState {
    last: Option<Vec<u8>>,
    truncated: bool,
    count: u32,
    ea: Option<Vec<u8>>,
    err: Option<String>,
}

struct Ams {
    ctx: Ctx,
    rc: Option<GattCharacteristic>,
    eu: Option<GattCharacteristic>,
    ea: Option<GattCharacteristic>,
    rx: mpsc::Receiver<Note>,
    pairs: BTreeMap<(u8, u8), PairState>,
    supported: Vec<u8>,
    pinfo: Option<(Instant, String)>,
    pinfo_intervals: Vec<f64>,
    players: BTreeMap<String, Vec<u8>>,
    pdu: u16,
    auto_readback: bool,
}

impl Ams {
    /// Handles notifications for `d`; returns what arrived.
    fn pump(&mut self, step: &str, d: Duration) -> Vec<Note> {
        let t0 = Instant::now();
        let mut got = Vec::new();
        while t0.elapsed() < d {
            if let Ok(n) = self.rx.recv_timeout(d.saturating_sub(t0.elapsed()).min(Duration::from_millis(100))) {
                self.handle(step, &n);
                got.push(n);
            }
        }
        got
    }

    fn handle(&mut self, step: &str, n: &Note) {
        if n.tag == "RC" {
            self.supported = n.data.clone();
            self.ctx.ev(step, &n.data, &format!("RC supported commands: {}", rc_list_text(&n.data)));
            let player = self.pairs.get(&(0, 0)).and_then(|p| p.last.clone()).map(|v| String::from_utf8_lossy(&v).to_string()).unwrap_or_default();
            self.players.insert(player, n.data.clone());
            return;
        }
        self.ctx.ev(step, &n.data, &format!("EU {}", eu_text(&n.data)));
        if let Some((e, a, f, v)) = parse_eu(&n.data) {
            if (e, a) == (0, 1) {
                let s = String::from_utf8_lossy(&v).to_string();
                if let Some((at, _)) = &self.pinfo {
                    self.pinfo_intervals.push(n.at.duration_since(*at).as_secs_f64());
                }
                self.pinfo = Some((n.at, s));
            }
            if (e, a) == (0, 0) {
                self.players.entry(String::from_utf8_lossy(&v).to_string()).or_insert_with(|| self.supported.clone());
            }
            let p = self.pairs.entry((e, a)).or_default();
            p.count += 1;
            p.truncated = f & 1 != 0;
            p.last = Some(v);
            if f & 1 != 0 && self.auto_readback {
                self.ctx.say(&format!("Truncated value for {}/{}: reading it back in full", entity_name(e), attr_name(e, a)));
                self.readback(step, e, a);
            }
        }
    }

    fn write(&self, step: &str, which: &str, data: &[u8], opt: GattWriteOption, meaning: &str) -> Result<(), Fail> {
        let c = match which {
            "RC" => self.rc.as_ref(),
            "EU" => self.eu.as_ref(),
            _ => self.ea.as_ref(),
        };
        let Some(c) = c else { return Err(Fail::new("ABSENT", format!("{which} characteristic not present"))) };
        gatt::write(self.ctx, step, which, c, data, opt, meaning)
    }

    fn read_ea(&self, step: &str, label: &str) -> Result<Vec<u8>, Fail> {
        let Some(c) = &self.ea else { return Err(Fail::new("ABSENT", "Entity Attribute not present")) };
        gatt::read(self.ctx, step, label, c, |v| format!("{:?}", String::from_utf8_lossy(v)))
    }

    fn readback(&mut self, step: &str, e: u8, a: u8) {
        let label = format!("{}/{}", entity_name(e), attr_name(e, a));
        let w = self.write(step, "EA", &[e, a], GattWriteOption::WriteWithResponse, &format!("select {label}"));
        let r = match w {
            Ok(()) => self.read_ea(step, &format!("Entity Attribute {label}")),
            Err(f) => Err(f),
        };
        let mtu1 = self.pdu.saturating_sub(1) as usize;
        let p = self.pairs.entry((e, a)).or_default();
        match r {
            Ok(v) => {
                let first = &v[..v.len().min(16)];
                let last = &v[v.len().saturating_sub(16)..];
                let cmp = match &p.last {
                    Some(n) if n == &v => "equals the notified value".to_string(),
                    Some(n) if v.starts_with(n) => "notified value is a byte prefix (truncated)".to_string(),
                    Some(_) => "DIFFERS from the notified value".to_string(),
                    None => "no notified value to compare".to_string(),
                };
                self.ctx.say(&format!(
                    "  {label}: {} B, first {} last {}, {cmp}{}",
                    v.len(),
                    hex(first),
                    hex(last),
                    if v.len() > mtu1 && mtu1 > 0 { format!("; longer than MTU-1 ({mtu1}): long read OK") } else { String::new() }
                ));
                p.ea = Some(v);
                p.err = None;
            }
            Err(f) => p.err = Some(f.code),
        }
    }

    fn register_all(&mut self, step: &str) {
        for reg in [vec![0u8, 0, 1, 2], vec![1, 0, 1, 2, 3], vec![2, 0, 1, 2, 3]] {
            let _ = self.write(step, "EU", &reg, GattWriteOption::WriteWithResponse, &format!("register {}", entity_name(reg[0])));
            self.pump(step, Duration::from_millis(500));
        }
    }
}

fn g(u: u128) -> GUID {
    GUID::from_u128(u)
}

pub fn run(ctx: Ctx, phone: &Phone, opts: &Opts) {
    // phase 0
    ctx.say(&format!("Windows {}", crate::sysinfo::windows_version()));
    crate::device::print_adapter(ctx);
    let Some(dev) = phone.le.clone() else {
        ctx.fail("device", "LE device", &Fail::new("NOT_FOUND", "no LE record for the phone"));
        ctx.set_status(Status::Unavailable, "no LE device");
        return;
    };
    console::stall("Play something on the iPhone (Apple Music is best) and keep it unlocked.");
    let mode = console::ask(
        "AMS remote commands change playback on the phone. Type n for none (default), p for playback commands (play, pause, next, previous, volume, repeat, shuffle, skip), or a for those plus Like, Dislike and Bookmark (these change your music library).",
    )
    .to_ascii_lowercase();
    let playback = mode == "p" || mode == "a";
    let library = mode == "a";
    ctx.say(&format!("Commands allowed: playback {playback}, library {library}"));

    let session = gatt::session(ctx, &dev);
    let pdu = session.as_ref().and_then(|s| s.MaxPduSize().ok()).unwrap_or(0);
    gatt::wait_connected(&dev, 10);
    let ctx2 = ctx;
    let conn_tok = dev.ConnectionStatusChanged(&windows::Foundation::TypedEventHandler::<BluetoothLEDevice, windows_core::IInspectable>::new(move |d: windows::core::Ref<BluetoothLEDevice>, _| {
        if let Ok(d) = d.ok() {
            ctx2.ev("connection", &[], &format!("ConnectionStatusChanged: {}", crate::device::status_text(d.ConnectionStatus())));
        }
        Ok(())
    }));
    let sc_tok = dev.GattServicesChanged(&windows::Foundation::TypedEventHandler::<BluetoothLEDevice, windows_core::IInspectable>::new(move |_, _| {
        ctx2.ev("service-changed", &[], "GattServicesChanged");
        Ok(())
    }));

    // phase 1
    let all = gatt::services(ctx, "discover", &dev, BluetoothCacheMode::Uncached);
    let has_1801 = all.iter().any(|s| crate::winrt::short_of(&s.Uuid().unwrap_or_default()) == Some(0x1801));
    ctx.say(&format!("Generic Attribute 0x1801 (Service Changed) listed: {has_1801}"));
    let Some(svc) = gatt::service(ctx, "discover", &dev, g(SERVICE), 3) else {
        ctx.say("No AMS: not published (no player yet, or not bonded). The spec allows AMS to be absent.");
        ctx.set_status(Status::Unavailable, "AMS service not found");
        return;
    };
    let chars = gatt::chars(ctx, "discover", &svc);
    let rc = gatt::find_char(&chars, g(REMOTE_COMMAND));
    let eu = gatt::find_char(&chars, g(ENTITY_UPDATE));
    let ea = gatt::find_char(&chars, g(ENTITY_ATTRIBUTE));
    let mut cccd_on = Vec::new();
    for (c, n, expect) in [(&rc, "Remote Command", "Write and/or WriteWithoutResponse + Notify"), (&eu, "Entity Update", "Write + Notify"), (&ea, "Entity Attribute", "Read + Write")] {
        match c {
            Some(c) => {
                gatt::describe(ctx, "discover", c, n);
                ctx.say(&format!("{n}: expected {expect}; got {}", gatt::props_text(c.CharacteristicProperties().map(|p| p.0).unwrap_or(0))));
                if n != "Entity Attribute" {
                    if let Ok(v) = gatt::cccd_read(ctx, "discover", n, c) {
                        if v != 0 {
                            cccd_on.push(c.clone());
                        }
                    }
                }
            }
            None => ctx.fail("discover", n, &Fail::new("ABSENT", "characteristic not present (any subset is allowed)")),
        }
    }

    // phase 2: hooks first, then clean state, then negative tests
    let (tx, rx) = mpsc::channel::<Note>();
    let mut tokens = Vec::new();
    if let Some(c) = &rc {
        if let Ok(t) = gatt::on_value(c, "RC", tx.clone()) {
            tokens.push((c.clone(), t));
        }
    }
    if let Some(c) = &eu {
        if let Ok(t) = gatt::on_value(c, "EU", tx.clone()) {
            tokens.push((c.clone(), t));
        }
    }
    for c in &cccd_on {
        let _ = gatt::cccd(ctx, "clean", &gatt::cuuid(c), c, Cccd::None);
    }
    let mut a = Ams { ctx, rc: rc.clone(), eu: eu.clone(), ea: ea.clone(), rx, pairs: BTreeMap::new(), supported: vec![], pinfo: None, pinfo_intervals: vec![], players: BTreeMap::new(), pdu, auto_readback: false };
    let mut expectations: Vec<(String, String, String)> = Vec::new();
    let mut expect = |name: &str, want: &str, got: String| {
        expectations.push((name.to_string(), want.to_string(), got));
    };
    let code = |r: Result<(), Fail>| r.map(|_| "Success".to_string()).unwrap_or_else(|f| f.code);
    expect("N1 EU write 00 00 before subscribing", "ATT 0xA0 (spec)", code(a.write("negative", "EU", &[0, 0], GattWriteOption::WriteWithResponse, "register Player Name, not subscribed")));
    expect("N2 EA write 00 00 before subscribing", "ATT 0xA0 (spec)", code(a.write("negative", "EA", &[0, 0], GattWriteOption::WriteWithResponse, "select Player Name, not subscribed")));
    expect("N3 EA read with nothing selected", "0xA0 (expected?)", a.read_ea("negative", "Entity Attribute, nothing selected").map(|v| format!("Success {}", hex(&v))).unwrap_or_else(|f| f.code));
    if let Some(c) = &rc {
        expect("N4 RC read", "local refusal or ATT 0x02", gatt::read(ctx, "negative", "Remote Command", c, hex).map(|_| "Success".into()).unwrap_or_else(|f| f.code));
    }
    if let Some(c) = &eu {
        expect("N5 EU read", "local refusal or ATT 0x02", gatt::read(ctx, "negative", "Entity Update", c, hex).map(|_| "Success".into()).unwrap_or_else(|f| f.code));
    }
    if playback {
        expect("N6 RC write 01 Pause before subscribing", "spec silent", code(a.write("negative", "RC", &[1], GattWriteOption::WriteWithResponse, "Pause before subscribing")));
    } else {
        ctx.skip("negative", "N6 (Pause before subscribing) needs the playback permission");
    }
    a.pump("negative", Duration::from_millis(500));

    // phase 3: subscribe
    if let Some(c) = &rc {
        let t = Instant::now();
        let _ = gatt::cccd(ctx, "subscribe", "Remote Command", c, Cccd::Notify);
        let got = a.pump("subscribe", Duration::from_secs(2));
        match got.iter().find(|n| n.tag == "RC") {
            Some(n) => ctx.say(&format!("Supported list arrived {} ms after the CCCD write", n.at.duration_since(t).as_millis())),
            None => ctx.say("No supported-list notification on subscribe"),
        }
    }
    let eu_sub = match &eu {
        Some(c) => gatt::cccd(ctx, "subscribe", "Entity Update", c, Cccd::Notify).is_ok(),
        None => false,
    };
    let early = a.pump("subscribe", Duration::from_millis(500));
    expect("EU notifications before registering", "none (spec)", format!("{}", early.iter().filter(|n| n.tag == "EU").count()));

    // phase 4: registration
    a.register_all("register");
    let missing: Vec<String> = PAIRS.iter().filter(|p| !a.pairs.contains_key(p)).map(|(e, t)| format!("{}/{}", entity_name(*e), attr_name(*e, *t))).collect();
    expect("one notification per registered pair", "11 (spec)", format!("{} of 11; missing [{}]", 11 - missing.len(), missing.join(", ")));

    // phase 5: read-back of all 11
    ctx.say(&format!("MaxPduSize {pdu}: MTU-1 = {}, value room per notification MTU-6 = {}", pdu.saturating_sub(1), pdu.saturating_sub(6)));
    for (e, t) in PAIRS {
        a.readback("readback", *e, *t);
    }

    // phase 6: malformed frames
    let wr = |a: &Ams, which: &str, d: &[u8], m: &str, opt: GattWriteOption| code(a.write("malformed", which, d, opt, m));
    let mut mal = vec![
        ("M1", wr(&a, "EU", &[], "empty", GattWriteOption::WriteWithResponse), "0xA1 or local refusal"),
        ("M2", wr(&a, "EU", &[0], "entity without attributes", GattWriteOption::WriteWithResponse), "0xA1 (expected?)"),
        ("M3", wr(&a, "EU", &[3, 0], "reserved entity", GattWriteOption::WriteWithResponse), "0xA1 (expected?)"),
        ("M4", wr(&a, "EU", &[0, 3], "reserved Player attribute", GattWriteOption::WriteWithResponse), "0xA1 or success"),
        ("M5a", wr(&a, "EU", &[1, 4], "reserved Queue attribute", GattWriteOption::WriteWithResponse), "0xA1 or success"),
        ("M5b", wr(&a, "EU", &[2, 4], "reserved Track attribute", GattWriteOption::WriteWithResponse), "0xA1 or success"),
        ("M5c", wr(&a, "EU", &[0, 0xFF], "reserved attribute FF", GattWriteOption::WriteWithResponse), "0xA1 or success"),
        ("M6", wr(&a, "EU", &[2, 2, 2], "duplicate attribute", GattWriteOption::WriteWithResponse), "success with one notification, or 0xA1"),
    ];
    let m6 = a.pump("malformed", Duration::from_millis(800));
    ctx.say(&format!("Notifications after M2 to M6: {}", m6.len()));
    mal.push(("M7", wr(&a, "EA", &[0], "1 byte", GattWriteOption::WriteWithResponse), "0xA1"));
    mal.push(("M8", wr(&a, "EA", &[0, 0, 0], "3 bytes", GattWriteOption::WriteWithResponse), "0xA1"));
    mal.push(("M9", wr(&a, "EA", &[3, 0], "reserved entity", GattWriteOption::WriteWithResponse), "0xA1"));
    mal.push(("M10", wr(&a, "EA", &[0, 3], "reserved attribute", GattWriteOption::WriteWithResponse), "0xA1 or 0xA2"));
    let m11 = a.read_ea("malformed", "Entity Attribute after M7 to M10").map(|v| format!("Success {:?}", String::from_utf8_lossy(&v))).unwrap_or_else(|f| f.code);
    mal.push(("M11", m11, "last valid value or an error"));
    mal.push(("M12", wr(&a, "RC", &[], "empty", GattWriteOption::WriteWithResponse), "0xA1"));
    if playback {
        mal.push(("M13", wr(&a, "RC", &[0, 1], "2 bytes (could be read as Play)", GattWriteOption::WriteWithResponse), "0xA1"));
    } else {
        ctx.skip("malformed", "M13 (RC 00 01 might act as Play) needs the playback permission");
    }
    mal.push(("M14a", wr(&a, "RC", &[0x0E], "reserved command 0E", GattWriteOption::WriteWithResponse), "0xA1 (expected?) or no effect"));
    mal.push(("M14b", wr(&a, "RC", &[0xFF], "reserved command FF", GattWriteOption::WriteWithResponse), "0xA1 (expected?) or no effect"));
    mal.push(("M15", wr(&a, "EA", &[0, 0], "write without response", GattWriteOption::WriteWithoutResponse), "local refusal"));
    mal.push(("M16", wr(&a, "EU", &[0, 0], "write without response", GattWriteOption::WriteWithoutResponse), "local refusal or ignored"));
    for (n, got, want) in &mal {
        expect(&format!("{n} malformed"), want, got.clone());
    }
    a.pump("malformed", Duration::from_millis(500));
    a.register_all("re-register");

    // phase 7: command sweep
    if playback && a.rc.is_some() {
        let rcc = a.rc.clone().unwrap();
        let opt = if gatt::has(&rcc, 3) { GattWriteOption::WriteWithResponse } else { GattWriteOption::WriteWithoutResponse };
        let send = |a: &mut Ams, c: u8| {
            let before: BTreeMap<(u8, u8), Option<Vec<u8>>> = a.pairs.iter().map(|(k, v)| (*k, v.last.clone())).collect();
            let t = Instant::now();
            let r = a.write("commands", "RC", &[c], opt, &command_name(c));
            let got = a.pump("commands", Duration::from_millis(1500));
            let first = got.iter().find(|n| n.tag == "EU").map(|n| n.at.duration_since(t).as_millis());
            let deltas: Vec<String> = a
                .pairs
                .iter()
                .filter(|(k, v)| before.get(*k).cloned().flatten() != v.last)
                .map(|((e, t), v)| format!("{}/{} -> {}", entity_name(*e), attr_name(*e, *t), v.last.as_ref().map(|x| value_text(*e, *t, x)).unwrap_or_default()))
                .collect();
            a.ctx.say(&format!(
                "{}: write {}, first related notification {}, changes: {}",
                command_name(c),
                r.map(|_| "ok".to_string()).unwrap_or_else(|f| f.code),
                first.map(|m| format!("{m} ms")).unwrap_or_else(|| "none".into()),
                if deltas.is_empty() { "none".into() } else { deltas.join("; ") }
            ));
            a.pairs.get(&(1, 3)).and_then(|p| p.last.clone())
        };
        send(&mut a, 1);
        send(&mut a, 0);
        send(&mut a, 2);
        send(&mut a, 2);
        send(&mut a, 5);
        send(&mut a, 6);
        let orig_repeat = a.pairs.get(&(1, 3)).and_then(|p| p.last.clone());
        let mut seq = Vec::new();
        for _ in 0..3 {
            seq.push(send(&mut a, 7).map(|v| String::from_utf8_lossy(&v).to_string()).unwrap_or_default());
        }
        ctx.say(&format!("Repeat sequence: {seq:?}"));
        for _ in 0..3 {
            if a.pairs.get(&(1, 3)).and_then(|p| p.last.clone()) == orig_repeat {
                break;
            }
            send(&mut a, 7);
        }
        let orig_shuffle = a.pairs.get(&(1, 2)).and_then(|p| p.last.clone());
        let mut sseq = Vec::new();
        for _ in 0..3 {
            send(&mut a, 8);
            sseq.push(a.pairs.get(&(1, 2)).and_then(|p| p.last.clone()).map(|v| String::from_utf8_lossy(&v).to_string()).unwrap_or_default());
            if a.pairs.get(&(1, 2)).and_then(|p| p.last.clone()) == orig_shuffle {
                break;
            }
        }
        ctx.say(&format!("Shuffle sequence: {sseq:?}"));
        send(&mut a, 3);
        send(&mut a, 4);
        send(&mut a, 4);
        send(&mut a, 9);
        send(&mut a, 10);
        if library {
            for c in [11u8, 12, 13] {
                send(&mut a, c);
            }
        } else {
            ctx.skip("commands", "LikeTrack, DislikeTrack, BookmarkTrack need the library permission");
        }
        let absent: Vec<u8> = (0..=10u8).filter(|c| !a.supported.contains(c)).collect();
        ctx.say(&format!("Valid commands absent from the supported list, sent anyway: {}", rc_list_text(&absent)));
        for c in absent {
            send(&mut a, c);
        }
    } else {
        ctx.skip("commands", "command sweep needs the playback permission (answer p or a)");
    }

    // phases 8, 9 and 11: live window with timing, truncation read-back and the app matrix
    a.auto_readback = true;
    let prompts = vec![
        (0, "Let a track play; watch whether PlaybackInfo repeats on its own".to_string()),
        (8, "Scrub to another position on the phone".to_string()),
        (14, "Pause on the phone, then play again".to_string()),
        (20, "In Podcasts, change the playback speed (if you can)".to_string()),
        (26, format!("Play a track whose title or artist is longer than {} bytes (non-ASCII or emoji helps)", pdu.saturating_sub(6))),
        (34, "Switch to Spotify or Podcasts and play".to_string()),
        (42, "Play a radio station or a live stream in Apple Music".to_string()),
        (48, "Play a YouTube or Safari video".to_string()),
        (54, "Force-quit all players (no media app), or take a call or start Siri mid-play".to_string()),
    ];
    let mut win = console::Window::new(opts.window, "AMS events", prompts);
    let mut last_s = 0u64;
    while win.tick() {
        a.pump("live", Duration::from_millis(100));
        if win.second_passed(&mut last_s) {
            if let Some((at, s)) = &a.pinfo {
                if let Some(est) = extrapolate(s, at.elapsed().as_secs_f64()) {
                    crate::log::line(&format!("              est elapsed {est:.1} s (last PlaybackInfo {s:?}, {:.1} s ago)", at.elapsed().as_secs_f64()));
                }
            }
        }
    }
    a.auto_readback = false;
    ctx.say(&format!("PlaybackInfo intervals (s): {:?}", a.pinfo_intervals.iter().map(|x| (x * 10.0).round() / 10.0).collect::<Vec<_>>()));

    // phase 10: re-registration semantics
    if eu_sub {
        let _ = a.write("rereg", "EU", &[2, 2], GattWriteOption::WriteWithResponse, "register Track Title only");
        let mut w2 = console::Window::new(15.min(opts.window), "re-registration: skip to the next track on the phone now", vec![(0, "Skip to the next track on the phone".into())]);
        let mut seen: BTreeMap<u8, u32> = BTreeMap::new();
        while w2.tick() {
            for n in a.pump("rereg", Duration::from_millis(100)) {
                if let Some((2, t, _, _)) = parse_eu(&n.data) {
                    *seen.entry(t).or_insert(0) += 1;
                }
            }
        }
        expect(
            "re-registration 02 02 replaces or merges",
            "unknown (decides replace vs merge)",
            format!("Track attributes notified: {}", seen.iter().map(|(t, n)| format!("{} x{n}", attr_name(2, *t))).collect::<Vec<_>>().join(", ")),
        );
        let _ = a.write("rereg", "EU", &[0, 0, 1, 2], GattWriteOption::WriteWithResponse, "re-register Player");
        let got = a.pump("rereg", Duration::from_millis(1500));
        expect("re-register Player resends current values", "yes per Fred913, no per LOCAL", format!("{} Player notifications", got.iter().filter(|n| n.data.first() == Some(&0)).count()));
        a.register_all("restore");
    }

    // phase 12: teardown and state errors
    if let Some(c) = a.eu.clone() {
        let _ = gatt::cccd(ctx, "teardown", "Entity Update", &c, Cccd::None);
        expect("EA write after EU unsubscribe", "ATT 0xA0 (spec)", code(a.write("teardown", "EA", &[0, 0], GattWriteOption::WriteWithResponse, "after unsubscribe")));
        expect("EU registration after unsubscribe", "ATT 0xA0 (spec)", code(a.write("teardown", "EU", &[0, 0], GattWriteOption::WriteWithResponse, "after unsubscribe")));
        let _ = gatt::cccd(ctx, "teardown", "Entity Update", &c, Cccd::Notify);
        a.register_all("teardown");
    }
    if let Some(s) = &session {
        let _ = s.SetMaintainConnection(false);
        std::thread::sleep(Duration::from_secs(3));
        let _ = s.SetMaintainConnection(true);
        let up = gatt::wait_connected(&dev, 10);
        ctx.ok("reconnect", "drop and retake the maintained session", &[], &format!("connected again: {up}"));
        for (c, n) in [(&a.rc, "Remote Command"), (&a.eu, "Entity Update")] {
            if let Some(c) = c {
                let _ = gatt::cccd_read(ctx, "reconnect", &format!("{n} (persisted for the bond?)"), c);
            }
        }
        let got = a.pump("reconnect", Duration::from_secs(3));
        expect("notifications after reconnect without re-registering", "none by default (spec)", format!("{}", got.len()));
    }
    for (c, n) in [(a.rc.clone(), "Remote Command"), (a.eu.clone(), "Entity Update")] {
        if let Some(c) = c {
            let _ = gatt::cccd(ctx, "teardown", n, &c, Cccd::None);
        }
    }
    for (c, t) in tokens {
        let _ = c.RemoveValueChanged(t);
    }
    if let Ok(t) = conn_tok {
        let _ = dev.RemoveConnectionStatusChanged(t);
    }
    if let Ok(t) = sc_tok {
        let _ = dev.RemoveGattServicesChanged(t);
    }

    // summary
    crate::log::line("              entity/attribute       | last notified | trunc | EA length | EA value / error | notifications");
    for (e, t) in PAIRS {
        let p = a.pairs.get(&(*e, *t)).cloned().unwrap_or_default();
        crate::log::line(&format!(
            "              {:<22} | {:?} | {} | {} | {} | {}",
            format!("{}/{}", entity_name(*e), attr_name(*e, *t)),
            p.last.as_ref().map(|v| crate::util::clip(&String::from_utf8_lossy(v), 30)).unwrap_or_default(),
            p.truncated,
            p.ea.as_ref().map(|v| v.len().to_string()).unwrap_or_else(|| "-".into()),
            p.ea.as_ref().map(|v| crate::util::clip(&String::from_utf8_lossy(v), 30)).or(p.err.clone()).unwrap_or_default(),
            p.count
        ));
    }
    ctx.say(&format!("Supported commands (last list): {}", rc_list_text(&a.supported)));
    for (p, l) in &a.players {
        crate::log::line(&format!("              app matrix: player {p:?} supports {}", rc_list_text(l)));
    }
    for (n, want, got) in &expectations {
        crate::log::line(&format!("              expectation {n}: want {want}; got {got}"));
    }
    drop(session);
    let notified = a.pairs.values().filter(|p| p.count > 0).count();
    if eu_sub && notified > 0 {
        ctx.set_status(Status::Available, &format!("{notified} of 11 pairs notified"));
    } else if eu_sub || a.rc.is_some() {
        ctx.set_status(Status::Partial, "AMS found but no entity values (no player, or subscription refused)");
    } else {
        ctx.set_status(Status::Unavailable, "AMS characteristics unusable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nordic_samples() {
        // Track Duration "120.000", flags 00
        let b = [0x02, 0x03, 0x00, b'1', b'2', b'0', b'.', b'0', b'0', b'0'];
        let t = eu_text(&b);
        assert!(t.contains("E=Track A=Duration") && t.contains("2:00"), "{t}");
        assert!(value_text(0, 1, b"1,1.0,0.014").contains("Playing"));
        assert!(value_text(0, 1, b"0,0.0,0.000").contains("Paused"));
        assert!(eu_text(&[0, 0, 0x01, b'M']).contains("[TRUNC]"));
        assert!(eu_text(&[0, 0, 0x02]).contains("reserved flag bits"));
        assert!(eu_text(&[0, 0]).starts_with("MALFORMED"));
    }

    #[test]
    fn command_list() {
        assert_eq!(rc_list_text(&[0, 1, 2, 0x0C]), "Play, Pause, TogglePlayPause, DislikeTrack");
        assert_eq!(rc_list_text(&[0x0E]), "unknown_14");
        assert_eq!(value_text(1, 2, b"2"), "2 (All)");
        assert_eq!(value_text(1, 3, b"1"), "1 (One)");
    }

    #[test]
    fn extrapolation() {
        assert_eq!(extrapolate("1,1.0,10.0", 2.5), Some(12.5));
        assert_eq!(extrapolate("0,0.0,10.0", 5.0), Some(10.0));
        assert_eq!(extrapolate("garbage", 1.0), None);
    }
}
