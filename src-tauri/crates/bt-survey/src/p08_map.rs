//! Protocol 8: Message Access (MAP 1.4) as MCE over OBEX on RFCOMM. SDP, an optional MNS
//! listener (a new RFCOMM listener with an SDP record, behind a y/N, default No), MAS CONNECT,
//! the folder walk, listings with every filter variant, GetMessage for every handle with each
//! parameter variant, notification registration, a live window, the probes for the 1.3/1.4
//! functions, write operations behind a y/N, and teardown.

use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::obex::{self, app, name, typ, Client, GetResult, Hdr};
use crate::sock::BtSock;
use crate::textfmt::{attr, parse_bmsg, xml_elements};
use crate::util::{bit_names, Fail};
use crate::winrt::{buffer, hs, w, wait, StreamLink};
use crate::{console, sdp, sdpdump, sysinfo, Opts};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAS: u128 = 0x00001132_0000_1000_8000_00805F9B34FB;
type Tlv = (u8, Vec<u8>);
const PP: Duration = Duration::from_secs(30);
const BIG: Duration = Duration::from_secs(120);

pub fn tag_name(t: u8) -> &'static str {
    match t {
        0x01 => "MaxListCount",
        0x02 => "ListStartOffset",
        0x03 => "FilterMessageType",
        0x04 => "FilterPeriodBegin",
        0x05 => "FilterPeriodEnd",
        0x06 => "FilterReadStatus",
        0x07 => "FilterRecipient",
        0x08 => "FilterOriginator",
        0x09 => "FilterPriority",
        0x0A => "Attachment",
        0x0B => "Transparent",
        0x0C => "Retry",
        0x0D => "NewMessage",
        0x0E => "NotificationStatus",
        0x0F => "MASInstanceID",
        0x10 => "ParameterMask",
        0x11 => "FolderListingSize",
        0x12 => "ListingSize",
        0x13 => "SubjectLength",
        0x14 => "Charset",
        0x15 => "FractionRequest",
        0x16 => "FractionDeliver",
        0x17 => "StatusIndicator",
        0x18 => "StatusValue",
        0x19 => "MSETime",
        0x1A => "DatabaseIdentifier",
        0x1B => "ConversationListingVersionCounter",
        0x1C => "PresenceAvailability",
        0x1D => "PresenceText",
        0x1E => "LastActivity",
        0x1F => "FilterLastActivityBegin",
        0x20 => "FilterLastActivityEnd",
        0x21 => "ChatState",
        0x22 => "ConversationID",
        0x23 => "FolderVersionCounter",
        0x24 => "FilterMessageHandle",
        0x25 => "NotificationFilterMask",
        0x26 => "ConvParameterMask",
        0x27 => "OwnerUCI",
        0x28 => "ExtendedData",
        0x29 => "MapSupportedFeatures",
        0x2A => "MessageHandle",
        0x2B => "ModifyText",
        _ => "unknown",
    }
}

/// A message handle as the 16-hex-digit Name the MSE expects.
pub fn handle_name(h: &str) -> String {
    let h = h.trim();
    if h.len() >= 16 {
        h.to_string()
    } else {
        format!("{h:0>16}")
    }
}

/// `YYYYMMDDT000000` for `days` before today (UTC).
pub fn date_days_ago(days: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (y, m, d) = sysinfo::civil_from_days(now.div_euclid(86_400) - days);
    format!("{y:04}{m:02}{d:02}T000000")
}

fn code(r: &Result<GetResult, Fail>) -> String {
    match r {
        Ok(g) => obex::code_text(g.code),
        Err(f) => f.code.clone(),
    }
}

fn get(c: &mut Client, step: &str, what: &str, hs: Vec<Hdr>, total: Duration) -> Result<GetResult, Fail> {
    let r = c.get(step, hs, PP, total);
    match &r {
        Ok(g) if g.code == 0xA0 => c.ctx.ok(step, what, &[], &format!("{} body {} B in {} packets, {} ms {}", obex::code_text(g.code), g.body.len(), g.packets, g.ms, obex::app_text(&g.app_params, tag_name))),
        Ok(g) => c.ctx.fail(step, what, &Fail::new(obex::code_text(g.code), obex::code_name(g.code))),
        Err(f) => c.ctx.fail(step, what, f),
    }
    r
}

fn put(c: &mut Client, step: &str, what: &str, hs: Vec<Hdr>, body: &[u8]) -> String {
    match c.put(step, hs, body, PP) {
        Ok(r) if r.ok() => {
            c.ctx.ok(step, what, &r.raw, &format!("{}{}", obex::code_text(r.code), r.name().map(|n| format!(" Name (new handle) {n:?}")).unwrap_or_default()));
            obex::code_text(r.code)
        }
        Ok(r) => {
            c.ctx.fail(step, what, &obex::fail_code(&r, what));
            obex::code_text(r.code)
        }
        Err(f) => {
            c.ctx.fail(step, what, &f);
            f.code
        }
    }
}

fn setpath(c: &mut Client, step: &str, flags: u8, n: Option<&str>) -> bool {
    let what = format!("SETPATH flags 0x{flags:02X} {n:?}");
    match c.setpath(step, flags, n, PP) {
        Ok(r) if r.ok() => {
            c.ctx.ok(step, &what, &[], &obex::code_text(r.code));
            true
        }
        Ok(r) => {
            c.ctx.fail(step, &what, &obex::fail_code(&r, "SETPATH"));
            false
        }
        Err(f) => {
            c.ctx.fail(step, &what, &f);
            false
        }
    }
}

/// Events from the MNS server thread.
enum Mns {
    Connected,
    Event(String),
    Disconnected,
}

/// Serves one MNS OBEX session on an accepted socket until DISCONNECT or close.
fn serve_mns(ctx: Ctx, sock: windows::Networking::Sockets::StreamSocket, tx: mpsc::Sender<Mns>) {
    use crate::obex::Link;
    let mut link = StreamLink::new(sock);
    let mut body = Vec::new();
    loop {
        let raw = match obex::read_packet(&mut link, Instant::now() + Duration::from_secs(3600)) {
            Ok(r) => r,
            Err(f) => {
                ctx.ev("mns", &[], &format!("MNS session ended: {f}"));
                let _ = tx.send(Mns::Disconnected);
                return;
            }
        };
        let is_connect = raw.first() == Some(&0x80);
        let p = obex::parse_packet(&raw, is_connect);
        ctx.ev("mns", &raw, &format!("MNS << {}", p.as_ref().map(|p| format!("opcode 0x{:02X} {}", p.code, obex::headers_text(&p.headers, tag_name))).unwrap_or_else(|e| e.clone())));
        let reply = match raw.first().copied().unwrap_or(0) {
            0x80 => {
                let target_ok = p.as_ref().ok().and_then(|p| p.hdr(obex::hi::TARGET).and_then(|h| h.bytes()).map(|b| b == obex::MNS_TARGET)).unwrap_or(false);
                let _ = tx.send(Mns::Connected);
                ctx.say(&format!("MNS CONNECT from the phone (Target is MNS: {target_ok})"));
                obex::packet(0xA0, &[0x10, 0x00, 0x20, 0x00], &[obex::conn_id(1), Hdr::Bytes(obex::hi::WHO, obex::MNS_TARGET.to_vec())])
            }
            op @ (0x02 | 0x82) => {
                if let Ok(p) = &p {
                    body.extend(p.body());
                }
                if op == 0x82 {
                    let xml = String::from_utf8_lossy(&body).to_string();
                    crate::log::save_file(&format!("p08_mns_event_{}.xml", crate::util::t_ms()), &body);
                    let _ = tx.send(Mns::Event(xml));
                    body.clear();
                    obex::packet(0xA0, &[], &[])
                } else {
                    obex::packet(0x90, &[], &[])
                }
            }
            0x81 => obex::packet(0xA0, &[], &[]),
            _ => obex::packet(0xD1, &[], &[]),
        };
        ctx.tx("mns", &reply, "MNS >> reply");
        if link.send(&reply).is_err() || raw.first() == Some(&0x81) {
            let _ = tx.send(Mns::Disconnected);
            return;
        }
    }
}

/// Starts the MNS listener with its SDP record; returns the cleanup id.
fn start_mns(ctx: Ctx, tx: mpsc::Sender<Mns>) -> Option<u64> {
    use windows::Devices::Bluetooth::Rfcomm::{RfcommServiceId, RfcommServiceProvider};
    use windows::Networking::Sockets::{SocketProtectionLevel, StreamSocketListener, StreamSocketListenerConnectionReceivedEventArgs as Recv};
    let t = Duration::from_secs(15);
    let r = (|| -> Result<(RfcommServiceProvider, StreamSocketListener), Fail> {
        let sid = w("RfcommServiceId::FromShortId(0x1133)", RfcommServiceId::FromShortId(0x1133))?;
        let provider = wait(w("RfcommServiceProvider::CreateAsync", RfcommServiceProvider::CreateAsync(&sid))?, t, "RfcommServiceProvider::CreateAsync")?;
        let listener = w("StreamSocketListener::new", StreamSocketListener::new())?;
        let ctx2 = ctx;
        w(
            "ConnectionReceived",
            listener.ConnectionReceived(&windows::Foundation::TypedEventHandler::<StreamSocketListener, Recv>::new(move |_, a: windows::core::Ref<Recv>| {
                if let Ok(a) = a.ok() {
                    if let Ok(sock) = a.Socket() {
                        ctx2.ev("mns", &[], &format!("MNS connection from {:?}", sock.Information().and_then(|i| i.RemoteHostName()).and_then(|h| h.RawName()).map(|h| h.to_string()).ok()));
                        let tx = tx.clone();
                        let agile = windows::core::AgileReference::new(&sock);
                        std::thread::spawn(move || {
                            bluetooth::com::ensure_mta();
                            if let Ok(a) = agile {
                                if let Ok(s) = a.resolve() {
                                    serve_mns(ctx2, s, tx);
                                }
                            }
                        });
                    }
                }
                Ok(())
            })),
        )?;
        let name = w("ServiceId.AsString", provider.ServiceId().and_then(|s| s.AsString()))?;
        crate::winrt::wait_action(
            w("BindServiceNameWithProtectionLevelAsync", listener.BindServiceNameWithProtectionLevelAsync(&name, SocketProtectionLevel::BluetoothEncryptionAllowNullAuthentication))?,
            t,
            "BindServiceNameWithProtectionLevelAsync",
        )?;
        let attrs = w("SdpRawAttributes", provider.SdpRawAttributes())?;
        let mut svc_name = vec![0x25, 17];
        svc_name.extend(b"MAP MNS bt-survey");
        w("insert 0x0100", attrs.Insert(0x0100, &buffer(&svc_name)?))?;
        w("insert 0x0009", attrs.Insert(0x0009, &buffer(&[0x35, 0x08, 0x35, 0x06, 0x19, 0x11, 0x34, 0x09, 0x01, 0x04])?))?;
        w("insert 0x0317", attrs.Insert(0x0317, &buffer(&[0x0A, 0x00, 0x00, 0x00, 0x4F])?))?;
        w("StartAdvertising", provider.StartAdvertisingWithRadioDiscoverability(&listener, false))?;
        Ok((provider, listener))
    })();
    match r {
        Ok((provider, listener)) => {
            ctx.ok("mns", "RfcommServiceProvider 0x1133 + StreamSocketListener + SDP 0x0100/0x0009/0x0317 + StartAdvertising", &[], "MNS listener advertised (no 0x0200 PSM: user mode cannot host L2CAP)");
            let p = windows::core::AgileReference::new(&provider).ok();
            let l = windows::core::AgileReference::new(&listener).ok();
            Some(console::on_cleanup("stop the MNS listener and remove its SDP record", move || {
                if let Some(p) = p.and_then(|p| p.resolve().ok()) {
                    let _ = p.StopAdvertising();
                }
                if let Some(l) = l.and_then(|l| l.resolve().ok()) {
                    let _ = l.Close();
                }
            }))
        }
        Err(f) => {
            ctx.fail("mns", "start the MNS listener", &f);
            None
        }
    }
}

fn list_folder(c: &mut Client, step: &str, folder: &str, extra: &[(u8, Vec<u8>)], label: &str, save: bool) -> (String, Vec<Vec<(String, String)>>) {
    let mut params = vec![(0x01, vec![0x04, 0x00]), (0x02, vec![0, 0]), (0x13, vec![0xFF]), (0x10, vec![0x00, 0x1F, 0xFF, 0xFF]), (0x03, vec![0]), (0x06, vec![0]), (0x09, vec![0])];
    for (t, v) in extra {
        params.retain(|(x, _)| x != t);
        params.push((*t, v.clone()));
    }
    let mut r = get(c, step, &format!("GetMessagesListing {folder} {label}"), vec![name(folder), typ("x-bt/MAP-msg-listing"), app(&params)], BIG);
    if matches!(&r, Ok(g) if g.code == 0xC0) {
        params.retain(|(x, _)| *x != 0x10);
        params.push((0x10, vec![0x00, 0x00, 0xFF, 0xFF]));
        r = get(c, step, &format!("GetMessagesListing {folder} {label} (ParameterMask 0x0000FFFF after 0xC0)"), vec![name(folder), typ("x-bt/MAP-msg-listing"), app(&params)], BIG);
    }
    let mut msgs = Vec::new();
    if let Ok(g) = &r {
        if !g.body.is_empty() {
            let xml = String::from_utf8_lossy(&g.body).to_string();
            if save {
                c.ctx.save(&format!("listing_{}_{}.xml", crate::util::file_safe(folder), crate::util::file_safe(label)), &g.body);
            }
            msgs = xml_elements(&xml, "msg");
            for m in msgs.iter().take(20) {
                crate::log::line(&format!("              msg {}", m.iter().map(|(k, v)| format!("{k}={v:?}")).collect::<Vec<_>>().join(" ")));
            }
        }
    }
    (code(&r), msgs)
}

fn get_message(c: &mut Client, step: &str, handle: &str, params: &[(u8, Vec<u8>)], label: &str) -> Option<String> {
    let mut r = get(c, step, &format!("GetMessage {handle} {label}"), vec![name(&handle_name(handle)), typ("x-bt/message"), app(params)], BIG);
    if matches!(&r, Ok(g) if g.code == 0xC0) {
        r = get(c, step, &format!("GetMessage {handle} (Android defaults after 0xC0)"), vec![name(&handle_name(handle)), typ("x-bt/message"), app(&[(0x0A, vec![0]), (0x14, vec![1])])], BIG);
    }
    let g = r.ok()?;
    if g.body.is_empty() {
        return None;
    }
    c.ctx.save(&format!("bmsg_{}_{}.txt", crate::util::file_safe(handle), crate::util::file_safe(label)), &g.body);
    let s = String::from_utf8_lossy(&g.body).to_string();
    let m = parse_bmsg(&s);
    c.ctx.say(&format!(
        "bMessage {handle}: version {} status {} type {} folder {} from {:?} to {:?} charset {} length {:?} body {:?}{}",
        m.version,
        m.status,
        m.typ,
        m.folder,
        m.originators,
        m.recipients,
        m.charset,
        m.length,
        crate::util::clip(&m.body, 200),
        obex::app_decode(&g.app_params).iter().find(|t| t.0 == 0x16).map(|t| format!(" FractionDeliver {:?}", t.1)).unwrap_or_default()
    ));
    Some(s)
}

pub fn run(ctx: Ctx, phone: &Phone, opts: &Opts) {
    if phone.classic.is_none() || phone.addr == 0 {
        ctx.fail("preflight", "paired iPhone (classic)", &Fail::new("NOT_FOUND", "not paired"));
        ctx.set_status(Status::Unavailable, "no classic device");
        return;
    }
    ctx.say(&sysinfo::phone_link_text());
    console::stall("On the iPhone: Settings > Bluetooth > (i) next to this PC > turn on Show Notifications. Close Phone Link. Keep the phone unlocked.");
    let mns_ok = console::confirm(
        "MAP notifications need a Message Notification Server on this PC: a new RFCOMM listener with an SDP record (0x1133) that the iPhone connects to. It is removed at the end. Open it?",
    );
    let writes = console::confirm(
        "MAP writes change the phone: SetMessageStatus (mark read, then unread again; delete a message you send yourself during the window), UpdateInbox, SetOwnerStatus and PushMessage (sends a real text). Allow these?",
    );
    let (push_to, push_text) = if writes {
        let n = console::ask("Number to send a test text to with PushMessage (empty to skip):");
        let t = if n.is_empty() { String::new() } else { console::ask("Text to send (empty for \"bt-survey test\"):") };
        (n, if t.is_empty() { "bt-survey test".to_string() } else { t })
    } else {
        (String::new(), String::new())
    };

    // step 0: SDP
    let svcs = sdpdump::rfcomm(ctx, "sdp", phone, Some(0x1132));
    let live = sdpdump::live(ctx, "sdp", phone, 0x1132);
    for s in [0x1133u16, 0x1134] {
        let r = sdpdump::live(ctx, "sdp", phone, s);
        ctx.say(&format!("Phone records for 0x{s:04X}: {} (expected none)", r.len()));
    }
    let rec = svcs.first().map(|(_, r)| r.clone()).or_else(|| live.first().map(|(_, r)| r.clone())).unwrap_or_default();
    let summ = sdp::summarize(&rec);
    let feats = summ.features32.unwrap_or(0x1F);
    let inst = rec.iter().find(|(i, _)| *i == 0x0315).and_then(|(_, v)| v.uint()).unwrap_or(0) as u8;
    ctx.say(&format!(
        "MAS: instances {}, RFCOMM {:?}, GOEP PSM {:?}, instance id {inst}, message types {}, features {}",
        svcs.len().max(live.len()),
        summ.rfcomm,
        summ.goep_psm,
        rec.iter().find(|(i, _)| *i == 0x0316).and_then(|(_, v)| v.uint()).map(|x| bit_names(x as u64, sdp::MAP_MSG_TYPES)).unwrap_or_else(|| "absent".into()),
        summ.features32.map(|f| bit_names(f as u64, sdp::MAP_FEATURES)).unwrap_or_else(|| "absent (assume 0x1F)".into())
    ));
    ctx.unreachable("goep", "MAS over GOEP L2CAP PSM with SRM", "no user-mode L2CAP on Windows; RFCOMM is used");

    // step 1: MNS
    let (mtx, mrx) = mpsc::channel::<Mns>();
    let mns_guard = if mns_ok { start_mns(ctx, mtx).map(console::Guard) } else {
        ctx.skip("mns", "MNS listener not opened (user said no); MAS requests still run, events will not arrive");
        None
    };

    // step 2: MAS connect
    let mut sock = None;
    for secure in [true, false] {
        match BtSock::connect(phone.addr, Some(MAS), 0, Duration::from_secs(20), secure) {
            Ok(s) => {
                ctx.ok("connect", &format!("RFCOMM connect to MAS 0x1132 (secure options {secure})"), &[], "connected");
                sock = Some(s);
                break;
            }
            Err(f) => {
                ctx.fail("connect", &format!("RFCOMM connect to MAS 0x1132 (secure options {secure})"), &f);
                if f.code.contains("10061") {
                    ctx.say("Refused: another host (Phone Link) probably holds the MAP session.");
                }
            }
        }
    }
    let Some(sock) = sock else {
        drop(mns_guard);
        ctx.set_status(Status::Unavailable, "RFCOMM connect to MAS failed");
        return;
    };
    let mut c = Client::new(Box::new(sock), ctx, 0x2000, tag_name);
    let mut r = c.connect("connect", vec![Hdr::Bytes(obex::hi::TARGET, obex::MAS_TARGET.to_vec()), app(&[(0x29, vec![0, 0, 0, 0x4F])])], Duration::from_secs(20));
    if !matches!(&r, Ok(x) if x.ok()) {
        ctx.say("Retrying CONNECT without MapSupportedFeatures");
        r = c.connect("connect", vec![Hdr::Bytes(obex::hi::TARGET, obex::MAS_TARGET.to_vec())], Duration::from_secs(20));
    }
    match &r {
        Ok(x) if x.ok() => ctx.ok("connect", "OBEX CONNECT (MAS target)", &x.raw, &format!("Connection ID {:?}, peer max {}", c.conn_id, c.peer_max)),
        Ok(x) => {
            ctx.fail("connect", "OBEX CONNECT (MAS target)", &obex::fail_code(x, "CONNECT"));
            if x.code == 0xC3 {
                ctx.say("Forbidden: Show Notifications is off for this PC, or the phone has not granted permission yet.");
            }
            c.close();
            drop(mns_guard);
            ctx.set_status(Status::Unavailable, &format!("CONNECT answered {}", obex::code_text(x.code)));
            return;
        }
        Err(f) => {
            ctx.fail("connect", "OBEX CONNECT", f);
            drop(mns_guard);
            ctx.set_status(Status::Unavailable, "no CONNECT response (phone locked?)");
            return;
        }
    }

    // step 3
    setpath(&mut c, "folders", 0x02, Some(""));
    let in_msg = setpath(&mut c, "folders", 0x02, Some("telecom")) && setpath(&mut c, "folders", 0x02, Some("msg"));

    // step 4
    let fl = get(&mut c, "folders", "GetFolderListing telecom/msg", vec![typ("x-obex/folder-listing"), app(&[(0x01, vec![0x04, 0x00]), (0x02, vec![0, 0])])], BIG);
    let mut folders: Vec<String> = vec![];
    if let Ok(g) = &fl {
        if !g.body.is_empty() {
            ctx.save("folder_listing.xml", &g.body);
            folders = xml_elements(&String::from_utf8_lossy(&g.body), "folder").iter().filter_map(|f| attr(f, "name").map(|s| s.to_string())).collect();
        }
    }
    let _ = get(&mut c, "folders", "GetFolderListing MaxListCount 0 (size only)", vec![typ("x-obex/folder-listing"), app(&[(0x01, vec![0, 0])])], PP);
    ctx.say(&format!("Folders under telecom/msg: {folders:?}"));
    if folders.is_empty() {
        folders = ["inbox", "sent", "outbox", "deleted", "draft"].iter().map(|s| s.to_string()).collect();
    }

    // step 5: listings
    let mut handles: Vec<(String, String)> = Vec::new();
    for f in &folders {
        let r = get(&mut c, "listing", &format!("GetMessagesListing {f} (counts only)"), vec![name(f), typ("x-bt/MAP-msg-listing"), app(&[(0x01, vec![0, 0]), (0x13, vec![0xFF])])], PP);
        let total = r.as_ref().ok().and_then(|g| obex::app_decode(&g.app_params).into_iter().find(|t| t.0 == 0x12).and_then(|t| crate::util::be16(&t.1, 0))).unwrap_or(1024);
        let mut offset = 0u16;
        loop {
            let (code, msgs) = list_folder(&mut c, "listing", f, &[(0x02, offset.to_be_bytes().to_vec())], &format!("offset {offset}"), true);
            ctx.say(&format!("{f}: {code}, {} messages at offset {offset} (ListingSize {total}); types {:?}", msgs.len(), msgs.iter().filter_map(|m| attr(m, "type").map(|s| s.to_string())).collect::<std::collections::BTreeSet<_>>()));
            for m in &msgs {
                if let Some(h) = attr(m, "handle") {
                    handles.push((f.clone(), h.to_string()));
                }
            }
            if msgs.len() < 1024 || offset as usize + msgs.len() >= total as usize {
                break;
            }
            offset += msgs.len() as u16;
        }
    }
    if folders.iter().any(|f| f == "inbox") {
        let variants: Vec<(&str, Vec<Tlv>)> = vec![
            ("unread only", vec![(0x06, vec![1])]),
            ("read only", vec![(0x06, vec![2])]),
            ("FilterPeriodBegin 14 days ago", vec![(0x04, date_days_ago(14).into_bytes())]),
            ("FilterOriginator *", vec![(0x08, b"*".to_vec())]),
            ("FilterMessageType 0x1C (SMS only)", vec![(0x03, vec![0x1C])]),
        ];
        for (label, v) in variants {
            let (code, msgs) = list_folder(&mut c, "filters", "inbox", &v, label, false);
            ctx.say(&format!("inbox {label}: {code}, {} messages", msgs.len()));
        }
    }

    // step 6: GetMessage for every handle (inbox first), capped
    handles.sort_by_key(|(f, _)| if f == "inbox" { 0 } else { 1 });
    let cap = 100;
    if handles.len() > cap {
        ctx.say(&format!("{} handles; fetching the first {cap}", handles.len()));
    }
    for (i, (f, h)) in handles.iter().take(cap).enumerate() {
        if f != "inbox" && !in_msg {
            continue;
        }
        get_message(&mut c, "message", h, &[(0x0A, vec![1]), (0x14, vec![1])], &format!("{f} attachment on, UTF-8"));
        if i == 0 {
            get_message(&mut c, "message", h, &[(0x0A, vec![0]), (0x14, vec![0])], "attachment off, native charset");
            get_message(&mut c, "message", h, &[(0x0A, vec![0]), (0x14, vec![1]), (0x15, vec![0])], "FractionRequest first");
        }
    }
    if !handles.is_empty() {
        let (_, after) = list_folder(&mut c, "message", "inbox", &[], "re-list after GetMessage (read attribute changes?)", false);
        ctx.say(&format!("Read flags after GetMessage: {:?}", after.iter().take(10).map(|m| attr(m, "read").unwrap_or("?").to_string()).collect::<Vec<_>>()));
    }

    // step 7: registration
    let reg_code = put(&mut c, "register", "SetNotificationRegistration ON", vec![typ("x-bt/MAP-NotificationRegistration"), app(&[(0x0E, vec![1])])], &[0x30]);
    let mut mns_connected = false;
    if mns_guard.is_some() {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            if let Ok(Mns::Connected) = mrx.recv_timeout(Duration::from_millis(200)) {
                mns_connected = true;
                ctx.ok("register", "MNS connection after registration", &[], &format!("{} ms", t0.elapsed().as_millis()));
                break;
            }
        }
    }

    // step 8: window
    let prompts = vec![
        (0, "From another phone, send an SMS to this iPhone (expect NewMessage, SMS_GSM, inbox)".to_string()),
        (10, "Send an iMessage to this iPhone from another Apple device (expect NewMessage reported as SMS_GSM)".to_string()),
        (20, "Open that message on the iPhone (expect ReadStatusChanged, may not arrive)".to_string()),
        (30, "Delete one message on the iPhone (expect MessageDeleted or MessageShift)".to_string()),
        (40, "Send a text from the iPhone (expect no event)".to_string()),
        (50, "Send a message in a group chat to this iPhone (expect one sender, no participants)".to_string()),
    ];
    let mut win = console::Window::new(opts.window, "MAP events (MNS)", prompts);
    let mut new_handles: Vec<String> = Vec::new();
    let mut events = 0;
    while win.tick() {
        match mrx.recv_timeout(Duration::from_millis(200)) {
            Ok(Mns::Event(xml)) => {
                events += 1;
                for e in xml_elements(&xml, "event") {
                    ctx.ev("event", xml.as_bytes(), &format!("MNS event {}", e.iter().map(|(k, v)| format!("{k}={v:?}")).collect::<Vec<_>>().join(" ")));
                    if let Some(h) = attr(&e, "handle") {
                        if attr(&e, "type") == Some("NewMessage") {
                            new_handles.push(h.to_string());
                        }
                        get_message(&mut c, "event", h, &[(0x0A, vec![1]), (0x14, vec![1])], "after event");
                    }
                }
                list_folder(&mut c, "event", "inbox", &[], "re-list after event", false);
            }
            Ok(Mns::Connected) => {
                mns_connected = true;
                ctx.say("MNS connected");
            }
            Ok(Mns::Disconnected) => ctx.say("MNS disconnected"),
            Err(_) => {}
        }
    }
    if mns_guard.is_some() && !mns_connected {
        ctx.fail("register", "MNS connection from the phone", &Fail::new("NO_MNS_CONNECT", format!("registration answered {reg_code} but the phone never connected to the MNS record")));
    }

    // step 9: probes and writes
    let _ = get(&mut c, "probes", "GetMASInstanceInformation", vec![typ("x-bt/MASInstanceInformation"), app(&[(0x0F, vec![inst])])], PP);
    let _ = get(&mut c, "probes", "GetConversationListing", vec![typ("x-bt/MAP-convo-listing"), app(&[(0x01, vec![0x00, 0x0A]), (0x26, vec![0x00, 0x00, 0x7F, 0xFF])])], PP);
    let _ = get(&mut c, "probes", "GetOwnerStatus", vec![typ("x-bt/ownerStatus")], PP);
    put(&mut c, "probes", "SetNotificationFilter all", vec![typ("x-bt/MAP-notification-filter"), app(&[(0x25, vec![0xFF, 0xFF, 0xFF, 0xFF])])], &[0x30]);
    if writes {
        if let Some((_, h)) = handles.iter().find(|(f, _)| f == "inbox") {
            let hn = handle_name(h);
            put(&mut c, "write", &format!("SetMessageStatus {h} read=1"), vec![name(&hn), typ("x-bt/messageStatus"), app(&[(0x17, vec![0]), (0x18, vec![1])])], &[0x30]);
            put(&mut c, "write", &format!("SetMessageStatus {h} read=0 (restore)"), vec![name(&hn), typ("x-bt/messageStatus"), app(&[(0x17, vec![0]), (0x18, vec![0])])], &[0x30]);
        }
        if let Some(h) = new_handles.last() {
            put(&mut c, "write", &format!("SetMessageStatus {h} deleted=1 (message received during the window)"), vec![name(&handle_name(h)), typ("x-bt/messageStatus"), app(&[(0x17, vec![1]), (0x18, vec![1])])], &[0x30]);
        } else {
            ctx.skip("write", "SetMessageStatus deleted: no message arrived during the window to use as a throwaway");
        }
        put(&mut c, "write", "UpdateInbox", vec![typ("x-bt/MAP-messageUpdate")], &[0x30]);
        put(&mut c, "write", "SetOwnerStatus (available, \"bt-survey\")", vec![typ("x-bt/ownerStatus"), app(&[(0x1C, vec![1]), (0x1D, b"bt-survey".to_vec())])], &[0x30]);
        if !push_to.is_empty() && in_msg {
            let b = crate::textfmt::build_bmsg(&push_to, &push_text);
            put(&mut c, "write", &format!("PushMessage to outbox ({push_to})"), vec![name("outbox"), typ("x-bt/message"), app(&[(0x14, vec![1])])], b.as_bytes());
        }
    } else {
        ctx.skip("write", "SetMessageStatus, UpdateInbox, SetOwnerStatus and PushMessage need the write permission");
    }

    // step 10
    put(&mut c, "teardown", "SetNotificationRegistration OFF", vec![typ("x-bt/MAP-NotificationRegistration"), app(&[(0x0E, vec![0])])], &[0x30]);
    if mns_connected {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            if let Ok(Mns::Disconnected) = mrx.recv_timeout(Duration::from_millis(200)) {
                ctx.ok("teardown", "MNS disconnect after registration OFF", &[], "the phone closed the MNS session");
                break;
            }
        }
    }
    match c.disconnect("teardown") {
        Ok(r) => ctx.ok("teardown", "OBEX DISCONNECT", &r.raw, &obex::code_text(r.code)),
        Err(f) => ctx.fail("teardown", "OBEX DISCONNECT", &f),
    }
    c.close();
    drop(mns_guard);
    ctx.say(&format!("MAP summary: folders {folders:?}, {} handles, {events} MNS events, MNS connected {mns_connected}, features 0x{feats:X}", handles.len()));
    ctx.set_status(
        if in_msg { Status::Available } else { Status::Partial },
        &format!("MAS connected; telecom/msg {}; MNS {}", if in_msg { "reached" } else { "not reached" }, if mns_connected { "connected" } else { "not connected" }),
    );
    let _ = hs("");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_and_tags() {
        assert_eq!(handle_name("20000100001"), "0000020000100001");
        assert_eq!(handle_name("0123456789ABCDEF"), "0123456789ABCDEF");
        assert_eq!(tag_name(0x29), "MapSupportedFeatures");
        assert_eq!(date_days_ago(0).len(), 15);
    }

    #[test]
    fn registration_packet_matches_note() {
        // 82 00 3A CB cc cc cc cc 42 00 25 "x-bt/MAP-NotificationRegistration\0" 4C 00 05 0E 01 01 49 00 04 30
        let p = obex::packet(
            0x82,
            &[],
            &[obex::conn_id(1), typ("x-bt/MAP-NotificationRegistration"), app(&[(0x0E, vec![1])]), Hdr::Bytes(obex::hi::END_OF_BODY, vec![0x30])],
        );
        // the note says 0x3A, but its own headers add up to 3+5+37+6+4 = 55 = 0x37
        assert_eq!(&p[..3], &[0x82, 0x00, 0x37]);
        assert_eq!(&p[8..11], &[0x42, 0x00, 0x25]);
        assert_eq!(&p[p.len() - 4..], &[0x49, 0x00, 0x04, 0x30]);
    }

    #[test]
    fn mns_connect_reply_matches_note() {
        // A0 00 1F 10 00 20 00 CB 00 00 00 01 4A 00 13 <MNS UUID>
        let p = obex::packet(0xA0, &[0x10, 0x00, 0x20, 0x00], &[obex::conn_id(1), Hdr::Bytes(obex::hi::WHO, obex::MNS_TARGET.to_vec())]);
        assert_eq!(p.len(), 0x1F);
        assert_eq!(&p[..12], &[0xA0, 0x00, 0x1F, 0x10, 0x00, 0x20, 0x00, 0xCB, 0, 0, 0, 1]);
    }
}
