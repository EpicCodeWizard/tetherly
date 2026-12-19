//! Protocol 1: Apple Notification Center Service over LE GATT. Implements the research note's
//! test plan: discovery (uncached), characteristic and CCCD dump, read probes, Data Source then
//! Notification Source subscription, the PreExisting replay, full attribute dumps per UID,
//! per-attribute, order, max-length and duplicate probes, app attributes, every error-code probe,
//! a live window, a session reset and a summary. PerformNotificationAction is behind a y/N.

use crate::device::Phone;
use crate::gatt::{self, Note};
use crate::log::{Ctx, Status};
use crate::util::{hex, le16, le32, percentile, Fail};
use crate::winrt::uuid16;
use crate::{console, Opts};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Devices::Bluetooth::GenericAttributeProfile::{GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Cccd, GattWriteOption};

pub const SERVICE: u128 = 0x7905F431_B5CE_4E99_A40F_4B1E122D00D0;
pub const NOTIFICATION_SOURCE: u128 = 0x9FBF120D_6301_42D9_8C58_25E699A21DBD;
pub const CONTROL_POINT: u128 = 0x69D1D8F3_45E1_49A8_9821_9BBDFDAAD9D9;
pub const DATA_SOURCE: u128 = 0x22EAC6E9_24D6_4BB5_BE44_B36ACE7C7BFB;

// ---------- pure protocol ----------

pub fn event_name(e: u8) -> String {
    match e {
        0 => "Added".into(),
        1 => "Modified".into(),
        2 => "Removed".into(),
        x => format!("Reserved({x})"),
    }
}

pub const FLAGS: &[(u32, &str)] = &[(0, "Silent"), (1, "Important"), (2, "PreExisting"), (3, "PositiveAction"), (4, "NegativeAction")];

pub fn category_name(c: u8) -> String {
    match c {
        0 => "Other".into(),
        1 => "IncomingCall".into(),
        2 => "MissedCall".into(),
        3 => "Voicemail".into(),
        4 => "Social".into(),
        5 => "Schedule".into(),
        6 => "Email".into(),
        7 => "News".into(),
        8 => "HealthAndFitness".into(),
        9 => "BusinessAndFinance".into(),
        10 => "Location".into(),
        11 => "Entertainment".into(),
        x => format!("Reserved({x})"),
    }
}

pub fn attr_name(id: u8) -> String {
    match id {
        0 => "AppIdentifier".into(),
        1 => "Title".into(),
        2 => "Subtitle".into(),
        3 => "Message".into(),
        4 => "MessageSize".into(),
        5 => "Date".into(),
        6 => "PositiveActionLabel".into(),
        7 => "NegativeActionLabel".into(),
        x => format!("Reserved({x})"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NsEvent {
    pub event: u8,
    pub flags: u8,
    pub category: u8,
    pub count: u8,
    pub uid: u32,
    pub extra: Vec<u8>,
}

/// Notification Source packet; `Err` for packets shorter than 8 bytes.
pub fn parse_ns(b: &[u8]) -> Result<NsEvent, String> {
    if b.len() < 8 {
        return Err(format!("MALFORMED len={}", b.len()));
    }
    Ok(NsEvent { event: b[0], flags: b[1], category: b[2], count: b[3], uid: le32(b, 4).unwrap(), extra: b[8..].to_vec() })
}

pub fn ns_text(e: &NsEvent) -> String {
    format!(
        "event {} flags 0x{:02X} [{}] category {} ({}) count {} uid {}{}",
        event_name(e.event),
        e.flags,
        crate::util::bit_names(e.flags as u64, FLAGS),
        e.category,
        category_name(e.category),
        e.count,
        e.uid,
        if e.extra.is_empty() { String::new() } else { format!(" EXTRA {} bytes: {}", e.extra.len(), hex(&e.extra)) }
    )
}

/// GetNotificationAttributes: `00 uid` then each id, with a u16 LE max length where given.
pub fn enc_notif(uid: u32, attrs: &[(u8, Option<u16>)]) -> Vec<u8> {
    let mut v = vec![0u8];
    v.extend(uid.to_le_bytes());
    for (id, max) in attrs {
        v.push(*id);
        if let Some(m) = max {
            v.extend(m.to_le_bytes());
        }
    }
    v
}

/// GetAppAttributes: `01 appid NUL` then ids.
pub fn enc_app(app: &str, attrs: &[(u8, Option<u16>)]) -> Vec<u8> {
    let mut v = vec![1u8];
    v.extend(app.as_bytes());
    v.push(0);
    for (id, max) in attrs {
        v.push(*id);
        if let Some(m) = max {
            v.extend(m.to_le_bytes());
        }
    }
    v
}

pub fn enc_action(uid: u32, action: u8) -> Vec<u8> {
    let mut v = vec![2u8];
    v.extend(uid.to_le_bytes());
    v.push(action);
    v
}

/// All eight attributes with the given max for Title, Subtitle and Message.
pub fn all_attrs(max: u16) -> Vec<(u8, Option<u16>)> {
    vec![(0, None), (1, Some(max)), (2, Some(max)), (3, Some(max)), (4, None), (5, None), (6, None), (7, None)]
}

/// What a Data Source response should hold, positionally.
#[derive(Clone, Debug)]
pub struct Expect {
    pub cmd: u8,
    pub ids: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ds {
    /// Header (uid or app id), tuples in arrival order, bytes used.
    Complete { header: String, tuples: Vec<(u8, Vec<u8>)>, used: usize },
    Incomplete { tuples: usize },
    Bad(String),
}

/// Positional Data Source reassembly: one tuple per requested id, in request order.
pub fn parse_ds(b: &[u8], e: &Expect) -> Ds {
    if b.is_empty() {
        return Ds::Incomplete { tuples: 0 };
    }
    if b[0] != e.cmd {
        return Ds::Bad(format!("command byte 0x{:02X}, expected 0x{:02X}", b[0], e.cmd));
    }
    let (header, mut i) = match e.cmd {
        0 => {
            if b.len() < 5 {
                return Ds::Incomplete { tuples: 0 };
            }
            (format!("uid {}", le32(b, 1).unwrap()), 5)
        }
        1 => match b[1..].iter().position(|&c| c == 0) {
            Some(p) => (format!("app {:?}", String::from_utf8_lossy(&b[1..1 + p])), 2 + p),
            None => return Ds::Incomplete { tuples: 0 },
        },
        x => return Ds::Bad(format!("command 0x{x:02X} never produces Data Source data")),
    };
    let mut tuples = Vec::new();
    for _ in &e.ids {
        if i + 3 > b.len() {
            return Ds::Incomplete { tuples: tuples.len() };
        }
        let id = b[i];
        let len = le16(b, i + 1).unwrap() as usize;
        if i + 3 + len > b.len() {
            return Ds::Incomplete { tuples: tuples.len() };
        }
        tuples.push((id, b[i + 3..i + 3 + len].to_vec()));
        i += 3 + len;
    }
    Ds::Complete { header, tuples, used: i }
}

/// `yyyyMMdd'T'HHmmSS` (the spec's typo for ss), parsed leniently.
pub fn parse_date(s: &str) -> Option<String> {
    let s = s.trim();
    if s.len() < 15 || s.as_bytes()[8] != b'T' {
        return None;
    }
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<u32>().ok();
    let (y, mo, d, h, mi, se) = (n(0, 4)?, n(4, 6)?, n(6, 8)?, n(9, 11)?, n(11, 13)?, n(13, 15)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{se:02} local (no zone){}", if s.len() > 15 { format!(" +{:?}", &s[15..]) } else { String::new() }))
}

/// One tuple as text: name, length, UTF-8 value and derived checks.
pub fn tuple_text(id: u8, v: &[u8], message_len: Option<usize>) -> String {
    let utf8 = std::str::from_utf8(v);
    let s = String::from_utf8_lossy(v);
    let mut t = format!("{}({id}) len {} {:?}{}", attr_name(id), v.len(), s, if utf8.is_err() { " [invalid UTF-8: cut inside a character]" } else { "" });
    if s.ends_with('\u{2026}') {
        t.push_str(" [ends with an ellipsis]");
    }
    match id {
        5 => t.push_str(&format!(" -> {}", parse_date(&s).unwrap_or_else(|| "unparsed date".into()))),
        4 => {
            let n = s.trim().parse::<usize>().ok();
            t.push_str(&format!(
                " -> {} {}",
                n.map(|x| x.to_string()).unwrap_or_else(|| "not a number".into()),
                match (n, message_len) {
                    (Some(n), Some(m)) if n > m => format!("(message truncated: {m} of {n} bytes received)"),
                    (Some(_), Some(_)) => "(message complete)".into(),
                    _ => String::new(),
                }
            ));
        }
        _ => {}
    }
    t
}

// ---------- Windows ----------

struct Client {
    ctx: Ctx,
    cp: Option<GattCharacteristic>,
    rx: mpsc::Receiver<Note>,
    pending_ns: Vec<(Instant, Vec<u8>)>,
    rtts: Vec<u64>,
    commands: u32,
    probes: Vec<(String, String)>,
    longest_message: usize,
    pdu: u16,
}

#[derive(Debug)]
enum CmdResult {
    Data { header: String, tuples: Vec<(u8, Vec<u8>)>, frags: Vec<usize>, rtt_ms: u64 },
    NoData,
    Partial { bytes: Vec<u8> },
    Error(Fail),
}

impl Client {
    /// Writes one Control Point command (with response) and collects its Data Source reply.
    /// `expect` None means no DS data is expected (actions, error probes): waits `quiet`.
    fn command(&mut self, step: &str, what: &str, cmd: &[u8], expect: Option<&Expect>, quiet: Duration) -> CmdResult {
        let Some(cp) = self.cp.clone() else {
            return CmdResult::Error(Fail::new("NO_CONTROL_POINT", "the phone has no ANCS Control Point"));
        };
        self.commands += 1;
        // arm: anything left in the queue belongs to an earlier command
        while let Ok(n) = self.rx.try_recv() {
            self.route(n, None);
        }
        let t0 = Instant::now();
        let w = gatt::write(self.ctx, step, "Control Point", &cp, cmd, GattWriteOption::WriteWithResponse, what);
        if let Err(f) = w {
            // an error means no Data Source data follows; confirm briefly
            let mut stray = Vec::new();
            let tq = Instant::now();
            while tq.elapsed() < Duration::from_millis(if expect.is_some() { 500 } else { 2000 }) {
                if let Ok(n) = self.rx.recv_timeout(Duration::from_millis(100)) {
                    if n.tag == "DS" {
                        stray.extend(n.data.clone());
                    }
                    self.route(n, None);
                }
            }
            if !stray.is_empty() {
                self.ctx.ev(step, &stray, "unexpected Data Source data after an error");
            }
            return CmdResult::Error(f);
        }
        let mut buf = Vec::new();
        let mut frags = Vec::new();
        let deadline = t0 + if expect.is_some() { Duration::from_secs(10) } else { quiet };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let Ok(n) = self.rx.recv_timeout(left.min(Duration::from_millis(200))) else { continue };
            if n.tag != "DS" {
                self.route(n, None);
                continue;
            }
            frags.push(n.data.len());
            self.ctx.ev(step, &n.data, &format!("Data Source fragment {} ({} B)", frags.len(), n.data.len()));
            buf.extend(n.data);
            if let Some(e) = expect {
                match parse_ds(&buf, e) {
                    Ds::Complete { header, tuples, used } => {
                        let rtt = t0.elapsed().as_millis() as u64;
                        self.rtts.push(rtt);
                        if used < buf.len() {
                            self.ctx.ev(step, &buf[used..], "trailing Data Source bytes after the response");
                        }
                        return CmdResult::Data { header, tuples, frags, rtt_ms: rtt };
                    }
                    Ds::Bad(b) => {
                        self.ctx.fail_raw(step, what, &Fail::new("DS_BAD", b), &buf);
                        return CmdResult::Partial { bytes: buf };
                    }
                    Ds::Incomplete { .. } => {}
                }
            }
        }
        match expect {
            None if buf.is_empty() => CmdResult::NoData,
            None => CmdResult::Partial { bytes: buf },
            Some(e) => {
                let tuples = match parse_ds(&buf, e) {
                    Ds::Incomplete { tuples } => tuples,
                    _ => 0,
                };
                self.ctx.fail_raw(step, what, &Fail::new("TIMEOUT", format!("Data Source incomplete after 10 s: {tuples} of {} tuples", e.ids.len())), &buf);
                CmdResult::Partial { bytes: buf }
            }
        }
    }

    fn route(&mut self, n: Note, _: Option<()>) {
        if n.tag == "NS" {
            self.pending_ns.push((n.at, n.data));
        } else {
            self.ctx.ev("stray", &n.data, &format!("{} notification outside a command", n.tag));
        }
    }

    /// GetNotificationAttributes with printing of every tuple.
    fn notif_attrs(&mut self, step: &str, uid: u32, attrs: &[(u8, Option<u16>)], label: &str) -> Option<Vec<(u8, Vec<u8>)>> {
        let cmd = enc_notif(uid, attrs);
        let e = Expect { cmd: 0, ids: attrs.iter().map(|a| a.0).collect() };
        match self.command(step, &format!("GetNotificationAttributes {label}"), &cmd, Some(&e), Duration::ZERO) {
            CmdResult::Data { header, tuples, frags, rtt_ms } => {
                let msg_len = tuples.iter().find(|t| t.0 == 3).map(|t| t.1.len());
                if let Some(m) = msg_len {
                    self.longest_message = self.longest_message.max(m);
                }
                let order_ok = tuples.iter().map(|t| t.0).collect::<Vec<_>>() == e.ids;
                self.ctx.ok(
                    step,
                    &format!("GetNotificationAttributes {label} uid {uid}"),
                    &[],
                    &format!("{header}: {} tuples in {} fragments {:?}, {rtt_ms} ms, order {}", tuples.len(), frags.len(), frags, if order_ok { "matches request" } else { "DIFFERS from request" }),
                );
                for (id, v) in &tuples {
                    crate::log::line(&format!("              {}", tuple_text(*id, v, msg_len)));
                }
                Some(tuples)
            }
            CmdResult::Error(f) => {
                self.probes.push((format!("GetNotificationAttributes {label}"), f.code.clone()));
                None
            }
            _ => None,
        }
    }

    /// An error-code probe: the write result, and no Data Source data within 2 s.
    fn probe(&mut self, step: &str, what: &str, cmd: &[u8], expected: &str) {
        let r = self.command(step, &format!("{what} (expect {expected})"), cmd, None, Duration::from_secs(2));
        let got = match &r {
            CmdResult::Error(f) => f.code.clone(),
            CmdResult::NoData => "Success, no Data Source data".into(),
            CmdResult::Partial { bytes, .. } => format!("Success with {} B of Data Source data", bytes.len()),
            CmdResult::Data { .. } => "Success with data".into(),
        };
        self.ctx.say(&format!("Probe {what}: expected {expected}; got {got}"));
        self.probes.push((what.to_string(), got));
    }

    fn take_ns(&mut self) -> Vec<(Instant, Vec<u8>)> {
        while let Ok(n) = self.rx.try_recv() {
            self.route(n, None);
        }
        std::mem::take(&mut self.pending_ns)
    }
}

struct Track {
    live: BTreeMap<u32, NsEvent>,
    removed: BTreeSet<u32>,
    hist: BTreeMap<u8, u32>,
    unknown_bits: u8,
    t0: Instant,
}

impl Track {
    /// Logs Notification Source events and updates the live set; returns the Added ones.
    fn process(&mut self, cl: &mut Client, evs: Vec<(Instant, Vec<u8>)>) -> Vec<NsEvent> {
        let mut added = Vec::new();
        for (at, b) in evs {
            match parse_ns(&b) {
                Ok(e) => {
                    cl.ctx.ev("ns", &b, &format!("{} (+{} ms)", ns_text(&e), at.saturating_duration_since(self.t0).as_millis()));
                    *self.hist.entry(e.category).or_insert(0) += 1;
                    self.unknown_bits |= e.flags & 0xE0;
                    match e.event {
                        2 => {
                            self.live.remove(&e.uid);
                            self.removed.insert(e.uid);
                        }
                        0 => {
                            self.live.insert(e.uid, e.clone());
                            added.push(e);
                        }
                        _ => {
                            self.live.insert(e.uid, e.clone());
                        }
                    }
                }
                Err(m) => cl.ctx.ev("ns", &b, &m),
            }
        }
        added
    }
}

fn g(u: u128) -> GUID {
    GUID::from_u128(u)
}

pub fn run(ctx: Ctx, phone: &Phone, opts: &Opts) {
    // phase 0
    crate::device::print_adapter(ctx);
    for paired in [true, false] {
        for di in bluetooth::devices::find_le_by_pairing(paired).unwrap_or_default() {
            let name = di.Name().map(|n| n.to_string()).unwrap_or_default();
            let p = di.Pairing().ok();
            crate::log::text_only(&format!(
                "    LE device {name:?} id {:?} IsPaired {:?} ProtectionLevel {:?} CanPair {:?}",
                di.Id().map(|i| i.to_string()).unwrap_or_default(),
                p.as_ref().and_then(|p| p.IsPaired().ok()),
                p.as_ref().and_then(|p| p.ProtectionLevel().ok()),
                p.as_ref().and_then(|p| p.CanPair().ok())
            ));
        }
    }
    let Some(dev) = phone.le.clone() else {
        ctx.fail("device", "LE device", &Fail::new("NOT_FOUND", "no LE record; pair the iPhone from iPhone Settings > Bluetooth and allow Share System Notifications"));
        ctx.set_status(Status::Unavailable, "no LE device");
        return;
    };
    console::stall("On the iPhone: Settings > Bluetooth > (i) next to this PC > turn on Share System Notifications (allow notifications). Keep the phone unlocked.");
    let actions = console::confirm(
        "ANCS can act on notifications on the phone: PerformNotificationAction positive or negative (on a call, negative declines it and positive answers it), plus action probes with a reserved action and a missing action. Allow these phone-changing actions?",
    );

    // phase 1
    ctx.ok(
        "connect",
        "BluetoothLEDevice",
        &[],
        &format!(
            "address {} ConnectionStatus {} access {:?}",
            dev.BluetoothAddress().map(bluetooth::addr::format_bt_address).unwrap_or_default(),
            crate::device::status_text(dev.ConnectionStatus()),
            dev.DeviceAccessInformation().and_then(|a| a.CurrentStatus()).ok()
        ),
    );
    let session = gatt::session(ctx, &dev);
    let pdu = session.as_ref().and_then(|s| s.MaxPduSize().ok()).unwrap_or(0);
    gatt::wait_connected(&dev, 10);
    let ctx2 = ctx;
    let sc = dev.GattServicesChanged(&windows::Foundation::TypedEventHandler::<windows::Devices::Bluetooth::BluetoothLEDevice, windows_core::IInspectable>::new(move |_, _| {
        ctx2.ev("service-changed", &[], "GattServicesChanged");
        Ok(())
    }));
    gatt::services(ctx, "discover", &dev, windows::Devices::Bluetooth::BluetoothCacheMode::Uncached);
    let mut svc = gatt::service(ctx, "discover", &dev, g(SERVICE), 5);
    if svc.is_none()
        && !bluetooth::bond::is_bonded(&dev)
        && console::confirm("ANCS is missing and Windows has no LE bond with the phone. Pair over LE from this PC now (a PC change: adds a bond; the iPhone shows a pairing request)?")
    {
        match bluetooth::bond::pair_le(&dev, &bluetooth::bond::no_notes()) {
            Ok(()) => {
                ctx.ok("pair", "bluetooth::bond::pair_le", &[], "paired");
                svc = gatt::service(ctx, "discover", &dev, g(SERVICE), 10);
            }
            Err(e) => ctx.fail("pair", "bluetooth::bond::pair_le", &Fail::new("PAIR_FAILED", e)),
        }
    }
    let Some(svc) = svc else {
        ctx.say("ANCS not found: not published, Share System Notifications off, or no LE bond. Pair from the iPhone's Bluetooth settings and allow notifications.");
        ctx.set_status(Status::Unavailable, "ANCS service not found");
        return;
    };
    let chars = gatt::chars(ctx, "discover", &svc);
    let ns = gatt::find_char(&chars, g(NOTIFICATION_SOURCE));
    let cp = gatt::find_char(&chars, g(CONTROL_POINT));
    let ds = gatt::find_char(&chars, g(DATA_SOURCE));
    for (c, n) in [(&ns, "Notification Source"), (&cp, "Control Point"), (&ds, "Data Source")] {
        match c {
            Some(c) => {
                gatt::describe(ctx, "discover", c, n);
                if n != "Control Point" {
                    let _ = gatt::cccd_read(ctx, "discover", n, c);
                }
            }
            None => ctx.fail("discover", n, &Fail::new("ABSENT", "characteristic not present (CP and DS are optional)")),
        }
    }
    let Some(ns) = ns else {
        ctx.set_status(Status::Unavailable, "no Notification Source");
        return;
    };

    // step 20 read probes before subscribing
    for (c, n) in [(Some(ns.clone()), "Notification Source"), (cp.clone(), "Control Point"), (ds.clone(), "Data Source")] {
        if let Some(c) = c {
            let r = gatt::read(ctx, "probe-read", &format!("{n} (expect ATT 0x02 Read Not Permitted)"), &c, hex);
            ctx.say(&format!("Read probe on {n}: {}", r.map(|_| "Success".to_string()).unwrap_or_else(|f| f.code)));
        }
    }
    if let Some(cp) = &cp {
        let _ = gatt::write(ctx, "probe-write", "Control Point (expect a local refusal or silent drop)", cp, &[0x03], GattWriteOption::WriteWithoutResponse, "reserved command 03 as write without response");
    }

    // phase 2: subscribe DS then NS
    let (tx, rx) = mpsc::channel::<Note>();
    let mut tokens = Vec::new();
    if let Some(ds) = &ds {
        if let Ok(t) = gatt::on_value(ds, "DS", tx.clone()) {
            tokens.push((ds.clone(), t));
        }
        let _ = gatt::cccd(ctx, "subscribe", "Data Source", ds, Cccd::Notify);
    }
    if let Ok(t) = gatt::on_value(&ns, "NS", tx.clone()) {
        tokens.push((ns.clone(), t));
    }
    let sub = gatt::cccd(ctx, "subscribe", "Notification Source (session starts)", &ns, Cccd::Notify);
    if let Err(f) = &sub {
        ctx.say(&format!("Subscription failed ({}): not bonded or consent declined. Pair from the iPhone's Bluetooth settings and allow Share System Notifications.", f.code));
    }
    let mut cl = Client { ctx, cp: cp.clone(), rx, pending_ns: vec![], rtts: vec![], commands: 0, probes: vec![], longest_message: 0, pdu };
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        if let Ok(n) = cl.rx.recv_timeout(Duration::from_millis(100)) {
            cl.route(n, None);
        }
    }
    let mut st = Track { live: BTreeMap::new(), removed: BTreeSet::new(), hist: BTreeMap::new(), unknown_bits: 0, t0 };
    let first = cl.take_ns();
    let replay = first.iter().filter(|(_, b)| b.get(1).map(|f| f & 0x04 != 0).unwrap_or(false)).count();
    st.process(&mut cl, first);
    ctx.say(&format!("Session start: {} notifications known, {replay} with PreExisting (the replay burst)", st.live.len()));

    // phase 3: dumps
    let uids: Vec<u32> = st.live.keys().copied().take(200).collect();
    let mut apps: BTreeSet<String> = BTreeSet::new();
    let mut sample: Option<(u32, String, String)> = None;
    if cp.is_some() && ds.is_some() {
        for uid in &uids {
            if let Some(t) = cl.notif_attrs("dump", *uid, &all_attrs(0xFFFF), "all 8 (max 65535)") {
                let app = t.iter().find(|x| x.0 == 0).map(|x| String::from_utf8_lossy(&x.1).to_string()).unwrap_or_default();
                let title = t.iter().find(|x| x.0 == 1).map(|x| String::from_utf8_lossy(&x.1).to_string()).unwrap_or_default();
                let msg = t.iter().find(|x| x.0 == 3).map(|x| String::from_utf8_lossy(&x.1).to_string()).unwrap_or_default();
                if !app.is_empty() {
                    apps.insert(app);
                }
                if sample.is_none() || (!msg.is_empty() && sample.as_ref().map(|s| s.2.is_empty()).unwrap_or(false)) {
                    sample = Some((*uid, title, msg));
                }
            }
        }
        if let Some((uid, title, msg)) = sample.clone() {
            // 11: singles and reverse order
            for (id, max) in all_attrs(0xFFFF) {
                cl.notif_attrs("single", uid, &[(id, max)], &format!("single {}", attr_name(id)));
            }
            cl.notif_attrs("order", uid, &[(7, None), (6, None), (5, None), (4, None), (3, Some(0xFFFF)), (2, Some(0xFFFF)), (1, Some(0xFFFF)), (0, None)], "reverse order");
            // 12: max-length probes
            for id in [1u8, 3] {
                for m in [0u16, 1, 2, 3] {
                    cl.notif_attrs("maxlen", uid, &[(id, Some(m))], &format!("{} max {m}", attr_name(id)));
                }
            }
            for (id, text) in [(1u8, &title), (3u8, &msg)] {
                if let Some((pos, ch)) = text.char_indices().find(|(_, c)| c.len_utf8() > 1) {
                    let cut = (pos + 1) as u16;
                    cl.notif_attrs("maxlen", uid, &[(id, Some(cut))], &format!("{} max {cut} (cuts the multi-byte character {ch:?})", attr_name(id)));
                }
            }
            // 13: duplicate id
            cl.notif_attrs("duplicate", uid, &[(1, Some(10)), (1, Some(0xFFFF))], "duplicate Title (10 then 65535)");
        } else {
            ctx.skip("single", "no notification on the phone to probe; send yourself a message and rerun for these probes");
        }
        // 14: app attributes
        for app in apps.iter().chain(std::iter::once(&"com.invalid.none".to_string())) {
            let e = Expect { cmd: 1, ids: vec![0] };
            match cl.command("app", &format!("GetAppAttributes {app:?} DisplayName"), &enc_app(app, &[(0, None)]), Some(&e), Duration::ZERO) {
                CmdResult::Data { header, tuples, rtt_ms, .. } => ctx.ok(
                    "app",
                    &format!("GetAppAttributes {app}"),
                    &[],
                    &format!("{header}: {} ({rtt_ms} ms)", tuples.iter().map(|(i, v)| format!("{} {:?}", attr_name(*i), String::from_utf8_lossy(v))).collect::<Vec<_>>().join(", ")),
                ),
                CmdResult::Error(f) => cl.probes.push((format!("GetAppAttributes {app}"), f.code)),
                _ => {}
            }
        }

        // phase 4: error probes
        let uid = uids.first().copied().unwrap_or(1);
        let app = apps.iter().next().cloned().unwrap_or_else(|| "com.apple.MobileSMS".into());
        cl.probe("errors", "reserved CommandID 03", &[0x03], "0xA0 Unknown command");
        cl.probe("errors", "reserved CommandID FF", &[0xFF], "0xA0 Unknown command");
        cl.probe("errors", "truncated 00", &[0x00], "0xA1 Invalid command");
        let mut no_len = vec![0u8];
        no_len.extend(uid.to_le_bytes());
        no_len.push(1);
        cl.probe("errors", "Title without max length", &no_len, "0xA1");
        let mut no_nul = vec![1u8];
        no_nul.extend(b"com.apple.MobileSMS");
        cl.probe("errors", "GetAppAttributes without NUL", &no_nul, "0xA1");
        let mut no_action = vec![2u8];
        no_action.extend(uid.to_le_bytes());
        cl.probe("errors", "PerformNotificationAction without ActionID", &no_action, "0xA1");
        cl.probe("errors", "reserved attribute 8", &enc_notif(uid, &[(8, None)]), "0xA1 or 0xA2");
        cl.probe("errors", "reserved AppAttributeID 1", &enc_app(&app, &[(1, None)]), "0xA1 or 0xA2");
        cl.probe("errors", "non-existent UID FFFFFFFF", &enc_notif(0xFFFF_FFFF, &[(0, None)]), "0xA2 Invalid parameter");
        if let Some(r) = st.removed.iter().next() {
            cl.probe("errors", &format!("removed UID {r}"), &enc_notif(*r, &[(0, None)]), "0xA2");
        }
        if actions {
            cl.probe("errors", "reserved ActionID 02", &enc_action(uid, 2), "0xA1 or 0xA2");
            if let Some((u, _)) = st.live.iter().find(|(_, e)| e.flags & 0x08 == 0) {
                cl.probe("errors", &format!("Positive action on uid {u} without PositiveAction"), &enc_action(*u, 0), "0xA3 Action failed (or 0xA2)");
            }
        } else {
            ctx.skip("errors", "action probes (reserved ActionID, missing action) need the actions permission");
        }
    } else {
        ctx.skip("dump", "no Control Point or Data Source: attribute dumps and probes skipped (both are optional in the spec)");
    }

    // phase 5: live window
    let prompts = vec![
        (0, "Send yourself an iMessage or SMS from another device (expect Added, Social 4)".to_string()),
        (10, "Mark that message read on the phone (expect Modified or Removed)".to_string()),
        (18, format!("Call this iPhone from another phone (expect IncomingCall 1 with Important and action flags){}", if actions { "; the tool declines the first call and answers the second" } else { "" })),
        (32, "Trigger a calendar alert, an email and a Clock alarm if you can (Schedule 5, Email 6)".to_string()),
        (42, "Lock the phone and send another message; then try a Focus mode (check Silent and redaction)".to_string()),
        (52, "Optional: toggle Share System Notifications off and on, or Bluetooth on the phone (you, not the tool)".to_string()),
    ];
    let mut win = console::Window::new(opts.window, "ANCS events", prompts);
    let mut calls_seen = 0;
    while win.tick() {
        if let Ok(n) = cl.rx.recv_timeout(Duration::from_millis(100)) {
            cl.route(n, None);
        }
        let evs = std::mem::take(&mut cl.pending_ns);
        if evs.is_empty() {
            continue;
        }
        for e in st.process(&mut cl, evs) {
            if cp.is_some() && ds.is_some() {
                cl.notif_attrs("live", e.uid, &all_attrs(0xFFFF), "all 8 for the new notification");
            }
            if e.category == 1 && actions && cp.is_some() {
                calls_seen += 1;
                let (a, n) = if calls_seen == 1 { (1u8, "Negative (decline)") } else { (0u8, "Positive (answer)") };
                let r = cl.command("action", &format!("PerformNotificationAction {n}"), &enc_action(e.uid, a), None, Duration::from_secs(2));
                ctx.say(&format!("PerformNotificationAction {n} on uid {}: {:?}", e.uid, match r {
                    CmdResult::Error(f) => f.code,
                    CmdResult::NoData => "Success, no Data Source data (as the spec says)".into(),
                    other => format!("{other:?}"),
                }));
            }
        }
    }
    let all_cats: Vec<String> = (0..12u8).map(|c| format!("{} {}", category_name(c), st.hist.get(&c).copied().unwrap_or(0))).collect();
    ctx.say(&format!("Category histogram (never-seen categories show 0): {}", all_cats.join(", ")));
    for (c, n) in st.hist.iter().filter(|(c, _)| **c > 11) {
        ctx.say(&format!("Reserved category {c} seen {n} times"));
    }

    // phase 6: session reset
    let before: BTreeSet<u32> = st.live.keys().copied().collect();
    let old_uid = before.iter().next().copied();
    let _ = gatt::cccd(ctx, "reset", "Notification Source (session end)", &ns, Cccd::None);
    std::thread::sleep(Duration::from_secs(2));
    let _ = cl.take_ns();
    st.live.clear();
    let _ = gatt::cccd(ctx, "reset", "Notification Source (new session)", &ns, Cccd::Notify);
    let t1 = Instant::now();
    while t1.elapsed() < Duration::from_secs(3) {
        if let Ok(n) = cl.rx.recv_timeout(Duration::from_millis(100)) {
            cl.route(n, None);
        }
    }
    let evs = cl.take_ns();
    let replay2 = evs.len();
    st.process(&mut cl, evs);
    let after: BTreeSet<u32> = st.live.keys().copied().collect();
    ctx.say(&format!(
        "Session reset: {replay2} replayed events; UIDs before {} after {}; kept {}, new {}, gone {}",
        before.len(),
        after.len(),
        before.intersection(&after).count(),
        after.difference(&before).count(),
        before.difference(&after).count()
    ));
    if let (Some(u), true) = (old_uid, cp.is_some()) {
        if !after.contains(&u) {
            cl.probe("reset", &format!("old UID {u} from the previous session"), &enc_notif(u, &[(0, None)]), "0xA2 (UIDs renumbered)");
        }
    }

    // teardown
    if let Some(ds) = &ds {
        let _ = gatt::cccd(ctx, "teardown", "Data Source", ds, Cccd::None);
    }
    let _ = gatt::cccd(ctx, "teardown", "Notification Source", &ns, Cccd::None);
    for (c, t) in tokens {
        let _ = c.RemoveValueChanged(t);
    }
    if let Ok(t) = sc {
        let _ = dev.RemoveGattServicesChanged(t);
    }

    // summary
    let avg = if cl.rtts.is_empty() { 0 } else { cl.rtts.iter().sum::<u64>() / cl.rtts.len() as u64 };
    ctx.say(&format!(
        "ANCS summary: MaxPduSize {} (payload {}), commands {}, round trips avg {avg} ms p95 {} ms, longest Message {} B, unknown flag bits 0x{:02X}",
        cl.pdu,
        cl.pdu.saturating_sub(3),
        cl.commands,
        percentile(&cl.rtts, 95.0).unwrap_or(0),
        cl.longest_message,
        st.unknown_bits
    ));
    for (p, r) in &cl.probes {
        crate::log::line(&format!("              probe {p}: {r}"));
    }
    drop(session);
    match (sub.is_ok(), cl.rtts.is_empty()) {
        (true, false) => ctx.set_status(Status::Available, "subscribed and attributes fetched"),
        (true, true) => ctx.set_status(Status::Partial, "subscribed; no attribute data (no notifications or no CP/DS)"),
        (false, _) => ctx.set_status(Status::Unavailable, "Notification Source subscription refused"),
    }
    let _ = uuid16(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nordic_ns_example() {
        // 00 18 06 02 01 02 03 04: Added, Positive+Negative, Email, count 2, uid 0x04030201
        let e = parse_ns(&[0x00, 0x18, 0x06, 0x02, 0x01, 0x02, 0x03, 0x04]).unwrap();
        assert_eq!(e, NsEvent { event: 0, flags: 0x18, category: 6, count: 2, uid: 0x04030201, extra: vec![] });
        let t = ns_text(&e);
        assert!(t.contains("Added") && t.contains("PositiveAction, NegativeAction") && t.contains("Email"), "{t}");
        assert!(parse_ns(&[0; 7]).unwrap_err().contains("MALFORMED len=7"));
        let x = parse_ns(&[2, 0x24, 12, 0, 1, 0, 0, 0, 0xAA]).unwrap();
        assert!(ns_text(&x).contains("Removed") && ns_text(&x).contains("Reserved(12)") && ns_text(&x).contains("EXTRA 1 bytes"));
    }

    #[test]
    fn apple_uid42_example() {
        // Apple's request: 00 2A000000 00 01 FF00 02 FF00 03 0010 04 05 06 07
        let v = enc_notif(42, &[(0, None), (1, Some(255)), (2, Some(255)), (3, Some(4096)), (4, None), (5, None), (6, None), (7, None)]);
        assert_eq!(v, crate::util::parse_hex("00 2A000000 00 01 FF00 02 FF00 03 0010 04 05 06 07").unwrap());
        assert_eq!(enc_action(0x04030201, 0), vec![0x02, 0x01, 0x02, 0x03, 0x04, 0x00]);
        assert_eq!(enc_action(0x04030201, 1), vec![0x02, 0x01, 0x02, 0x03, 0x04, 0x01]);
        assert_eq!(enc_app("a", &[(0, None)]), vec![1, b'a', 0, 0]);
    }

    #[test]
    fn data_source_positional() {
        let e = Expect { cmd: 0, ids: vec![0, 1, 5] };
        let mut b = vec![0u8, 42, 0, 0, 0];
        b.extend([0, 5, 0]);
        b.extend(b"a.b.c");
        b.extend([1, 2, 0]);
        b.extend(b"Hi");
        assert_eq!(parse_ds(&b, &e), Ds::Incomplete { tuples: 2 });
        b.extend([5, 15, 0]);
        b.extend(b"20261213T143005");
        match parse_ds(&b, &e) {
            Ds::Complete { header, tuples, used } => {
                assert_eq!(header, "uid 42");
                assert_eq!(tuples.len(), 3);
                assert_eq!(used, b.len());
                assert!(tuple_text(5, &tuples[2].1, None).contains("2026-12-13 14:30:05"));
            }
            other => panic!("{other:?}"),
        }
        // duplicate ids count by position
        let e2 = Expect { cmd: 0, ids: vec![1, 1] };
        let b2 = [0u8, 1, 0, 0, 0, 1, 1, 0, b'x'];
        assert_eq!(parse_ds(&b2, &e2), Ds::Incomplete { tuples: 1 });
        assert!(matches!(parse_ds(&[1, b'a', 0, 0, 2, 0, b'O', b'K'], &Expect { cmd: 1, ids: vec![0] }), Ds::Complete { .. }));
        assert!(matches!(parse_ds(&[2], &e), Ds::Bad(_)));
    }

    #[test]
    fn attribute_text() {
        assert!(tuple_text(4, b"5000", Some(4096)).contains("message truncated: 4096 of 5000"));
        assert!(tuple_text(3, &[0xF0, 0x9F], None).contains("invalid UTF-8"));
        assert!(tuple_text(3, "abc\u{2026}".as_bytes(), None).contains("ellipsis"));
        assert_eq!(parse_date("2026121"), None);
        assert!(parse_date("20261213T143005").unwrap().starts_with("2026-12-13 14:30:05"));
        assert_eq!(all_attrs(0xFFFF).len(), 8);
    }
}
