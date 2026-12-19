//! Protocol 6: Hands-Free Profile as HF to the iPhone's Audio Gateway over a raw AF_BTH RFCOMM
//! socket, with Apple's AT extensions. Freeing the channel from Windows' own hands-free driver is
//! a PC change behind a y/N (needs admin) and is always restored (normal end, error, Ctrl+C).
//! Call-control commands that change the phone are behind a second y/N.

use crate::at::{self, At};
use crate::console::{self, Guard};
use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::sock::BtSock;
use crate::util::{bit_names, Fail};
use crate::{sdp, sdpdump, sysinfo, Opts};
use std::time::{Duration, Instant};

const HFP_AG: u128 = 0x0000111F_0000_1000_8000_00805F9B34FB;
const T: Duration = Duration::from_secs(3);

fn connect(ctx: Ctx, phone: &Phone) -> Option<BtSock> {
    for attempt in 1..=2 {
        let t0 = Instant::now();
        match BtSock::connect(phone.addr, Some(HFP_AG), 0, Duration::from_secs(15), false) {
            Ok(s) => {
                ctx.ok("connect", "socket(AF_BTH, RFCOMM) + connect(serviceClassId 0x111F, port 0)", &[], &format!("connected in {} ms (attempt {attempt})", t0.elapsed().as_millis()));
                return Some(s);
            }
            Err(f) => {
                ctx.fail("connect", &format!("RFCOMM connect to the HFP AG (attempt {attempt})"), &f);
                if attempt == 2 {
                    break;
                }
                if f.code.contains("10061") {
                    ctx.say("Refused: Windows' own hands-free driver probably still holds the channel. Retrying in 3 s.");
                    std::thread::sleep(Duration::from_secs(3));
                } else if f.code.contains("10060") || f.code == "TIMEOUT" {
                    ctx.say("Timed out: unlock the iPhone and keep it near the PC. Retrying.");
                } else {
                    break;
                }
            }
        }
    }
    None
}

pub fn run(ctx: Ctx, phone: &Phone, opts: &Opts) {
    if phone.addr == 0 || phone.classic.is_none() {
        ctx.fail("preflight", "paired iPhone (classic)", &Fail::new("NOT_FOUND", "iPhone not paired over classic Bluetooth"));
        ctx.set_status(Status::Unavailable, "no classic device");
        return;
    }
    ctx.say(&sysinfo::phone_link_text());
    // phase 0
    let nodes = sysinfo::find_ids("BTHENUM", &["{0000111F-", &phone.addr_hex()]);
    let mut node_before = None;
    for n in &nodes {
        let st = sysinfo::devnode_status(n);
        ctx.ok("preflight", &format!("Windows hands-free device node {n}"), &[], &st.as_ref().map(|(s, p)| format!("status 0x{s:X} problem {p}")).unwrap_or_else(|f| f.to_string()));
        for (k, v) in sysinfo::node_props(n).into_iter().filter(|(k, _)| ["FriendlyName", "Service", "DriverVersion", "HardwareIds"].contains(&k.as_str())) {
            crate::log::line(&format!("              {k} = {v}"));
        }
        node_before = Some(st.is_ok());
    }
    if nodes.is_empty() {
        ctx.say("No BTHENUM 0x111F node for this iPhone: Windows is not holding its HFP channel (or the phone was never connected for calls).");
    }
    let admin = sysinfo::is_admin();
    ctx.say(&format!("Running as administrator: {admin}"));
    let live = sdpdump::live(ctx, "sdp", phone, 0x111F);
    if let Some((s, _)) = live.first() {
        ctx.say(&format!("AG record: RFCOMM {:?}, features {}", s.rfcomm, s.features16.map(|f| bit_names(f as u64, sdp::HFP_AG_FEATURES)).unwrap_or_else(|| "absent".into())));
    }
    sdpdump::rfcomm(ctx, "winrt", phone, Some(0x111F));

    console::stall("HFP test: keep the iPhone unlocked and near the PC, close Phone Link, and have a second phone ready to call this iPhone.");
    let mut guard: Option<Guard> = None;
    if node_before == Some(true) {
        if console::confirm(
            "Free the HFP channel: disable Windows' own hands-free service for this iPhone (BluetoothSetServiceState 0x111F disable). This is a PC change that needs admin; it is re-enabled at the end, on error and on Ctrl+C. Allow?",
        ) {
            if !admin {
                ctx.fail("free", "BluetoothSetServiceState(0x111F, disable)", &Fail::new("NOT_ADMIN", "not running as administrator; trying to connect anyway"));
            } else {
                match sysinfo::set_service(phone.addr, HFP_AG, false) {
                    Ok(rc) => {
                        let name = sysinfo::win32_code_name(rc);
                        if rc == 0 || rc == 0x80070057 {
                            ctx.ok("free", "BluetoothSetServiceState(0x111F, BLUETOOTH_SERVICE_DISABLE)", &[], &format!("{rc} {name}"));
                            if rc == 0 {
                                let addr = phone.addr;
                                let id = console::on_cleanup("re-enable Windows hands-free service for the iPhone (BluetoothSetServiceState 0x111F enable)", move || {
                                    match sysinfo::set_service(addr, HFP_AG, true) {
                                        Ok(rc) => crate::log::line(&format!("    BluetoothSetServiceState enable: {rc} {}", sysinfo::win32_code_name(rc))),
                                        Err(f) => crate::log::line(&format!("    BluetoothSetServiceState enable failed: {f}")),
                                    }
                                });
                                guard = Some(Guard(id));
                            }
                            std::thread::sleep(Duration::from_millis(1500));
                        } else {
                            ctx.fail("free", "BluetoothSetServiceState(0x111F, BLUETOOTH_SERVICE_DISABLE)", &Fail::new(format!("WIN32 {rc} {name}"), "service not freed; trying to connect anyway"));
                        }
                    }
                    Err(f) => ctx.fail("free", "BluetoothSetServiceState", &f),
                }
            }
        } else {
            ctx.skip("free", "user said no; connecting while Windows may hold the channel");
        }
    }
    let destructive = console::confirm(
        "HFP call control changes the phone: ATA (answer), AT+CHUP (hang up), AT+BLDN (redial the last number), ATD<number> (place a call), AT+CHLD=0..4 (hold and multiparty), AT+VTS=1 (DTMF) and AT+BVRA=1 (start Siri). Allow these?",
    );
    let dial = if destructive { console::ask("Number to dial with ATD (empty to skip ATD):") } else { String::new() };

    // phase 2
    let Some(sock) = connect(ctx, phone) else {
        drop(guard);
        ctx.set_status(Status::Unavailable, "RFCOMM connect to the AG failed");
        return;
    };
    let mut a = At::new(sock, ctx);
    let mut results: Vec<(String, String)> = Vec::new();
    let mut note = |r: &at::Reply, c: &str| results.push((c.to_string(), r.fail().map(|f| f.code).unwrap_or_else(|| "OK".into())));

    // phase 3: SLC
    let mut r = a.run("slc", "AT+BRSF=4095", T);
    note(&r, "AT+BRSF=4095");
    if !r.ok() {
        r = a.run("slc", "AT+BRSF=1023", T);
        note(&r, "AT+BRSF=1023");
    }
    ctx.say(&format!("HF features sent: {}", bit_names(4095, at::HF_FEATURES)));
    let ag = r.line("+BRSF").map(|l| at::parse_ints(l, "+BRSF").first().copied().unwrap_or(0)).unwrap_or(0) as u64;
    ctx.say(&format!("AG features {ag}: {}", bit_names(ag, at::AG_FEATURES)));
    if !r.ok() && a.closed {
        ctx.set_status(Status::Partial, "connected but the AG closed the channel at BRSF");
        drop(guard);
        return;
    }
    if ag & (1 << 9) != 0 {
        let r = a.run("slc", "AT+BAC=1,2,3", T);
        note(&r, "AT+BAC=1,2,3");
        if !r.ok() {
            let r = a.run("slc", "AT+BAC=1,2", T);
            note(&r, "AT+BAC=1,2");
        }
    } else {
        ctx.skip("slc", "AT+BAC: AG has no codec negotiation");
    }
    let r = a.run("slc", "AT+CIND=?", T);
    note(&r, "AT+CIND=?");
    if let Some(l) = r.line("+CIND") {
        a.cind = at::parse_cind_test(l).into_iter().map(|x| x.0).collect();
    }
    ctx.say(&format!("Indicator map: {}", a.cind.iter().enumerate().map(|(i, n)| format!("{}={n}", i + 1)).collect::<Vec<_>>().join(" ")));
    let r = a.run("slc", "AT+CIND?", T);
    note(&r, "AT+CIND?");
    let r = a.run("slc", "AT+CMER=3,0,0,1", T);
    note(&r, "AT+CMER=3,0,0,1");
    let mut chld = Vec::new();
    if ag & 1 != 0 {
        let r = a.run("slc", "AT+CHLD=?", T);
        note(&r, "AT+CHLD=?");
        chld = r.line("+CHLD").map(|l| at::parse_chld(l)).unwrap_or_default();
    }
    let mut bind = Vec::new();
    if ag & (1 << 10) != 0 {
        for c in ["AT+BIND=1,2", "AT+BIND=?", "AT+BIND?"] {
            let r = a.run("slc", c, T);
            note(&r, c);
            bind.extend(r.lines.iter().filter(|l| l.starts_with("+BIND")).cloned());
        }
    } else {
        ctx.skip("slc", "AT+BIND: AG has no HF indicators");
    }

    // phase 4: Apple
    let mut r = a.run("apple", "AT+XAPL=05AC-1234-0100,30", T);
    note(&r, "AT+XAPL=05AC-1234-0100,30");
    if !r.ok() {
        r = a.run("apple", "AT+XAPL=05AC-1234-0100,10", T);
        note(&r, "AT+XAPL=05AC-1234-0100,10");
    }
    let xapl = r.line("+XAPL").and_then(|l| at::parse_xapl(l));
    let r = a.run("apple", "AT+APLSIRI?", T);
    note(&r, "AT+APLSIRI?");
    let siri = r.line("+APLSIRI").map(|l| at::parse_ints(l, "+APLSIRI").first().copied().unwrap_or(-1));
    for c in ["AT+IPHONEACCEV=2,1,7,2,0", "AT+APLEFM=0", "AT+APLNRSTAT?"] {
        let r = a.run("apple", c, T);
        note(&r, c);
    }
    ctx.say("After AT+IPHONEACCEV the iPhone battery widget may show this PC at about 80%.");

    // phase 5: queries and settings
    for c in [
        "AT+CMEE=1",
        "AT+CLIP=1",
        "AT+CCWA=1",
        "AT+NREC=0",
        "AT+VGS=10",
        "AT+VGM=10",
        "AT+COPS=3,0",
        "AT+COPS?",
        "AT+CNUM",
        "AT+CLCC",
        "AT+BTRH?",
        "AT+BIA=1,1,1,1,1,1,1",
        "AT+BIEV=2,80",
        "AT+BINP=1",
        "AT+CSCS=?",
        "AT+CSCS?",
        "AT+CGMI",
        "AT+CGMM",
        "AT+CGMR",
        "AT+CGSN",
        "AT+CPBS=?",
        "AT+CPBR=?",
    ] {
        let r = a.run("query", c, T);
        note(&r, c);
        if a.closed {
            break;
        }
    }
    if ag & (1 << 9) != 0 && !a.closed {
        let r = a.run("query", "AT+BCC", T);
        note(&r, "AT+BCC");
        // the AG answers +BCS shortly after; reply so iOS does not tear down
        if let Ok(lines) = a.poll("query", Duration::from_secs(2)) {
            for l in lines.iter().filter(|l| l.starts_with("+BCS")) {
                let n = at::parse_ints(l, "+BCS").first().copied().unwrap_or(1);
                let c = format!("AT+BCS={n}");
                let r = a.run("query", &c, T);
                note(&r, &c);
            }
        }
        ctx.say("SCO audio is not reachable from Windows user mode; call audio stays on the phone.");
    }

    // phase 6: live window
    let prompts = vec![
        (0, "During a call or Siri, move the iPhone volume slider (expect +VGS)".to_string()),
        (8, "Call this iPhone from another phone; wait 5 s, then decline on the iPhone (expect +CIEV callsetup, RING, +CLIP)".to_string()),
        (25, "Place an outgoing call from the iPhone and hang up after it rings (expect callsetup 2, 3, 0)".to_string()),
        (38, "Toggle Siri off and on in Settings (expect +APLSIRI)".to_string()),
        (46, "Hold the side button to start Siri, then let it finish (expect +BVRA:1 then +BVRA:0)".to_string()),
        (54, "Wait: signal and battery changes arrive as +CIEV".to_string()),
    ];
    let mut win = console::Window::new(opts.window, "HFP unsolicited results", prompts);
    let mut unsolicited = 0;
    while win.tick() && !a.closed {
        match a.poll("live", Duration::from_millis(200)) {
            Ok(lines) => {
                for l in lines {
                    unsolicited += 1;
                    if l.starts_with("+CIEV") {
                        let r = a.run("live", "AT+CLCC", T);
                        note(&r, "AT+CLCC (after +CIEV)");
                    } else if l.starts_with("+BCS") {
                        let n = at::parse_ints(&l, "+BCS").first().copied().unwrap_or(1);
                        let c = format!("AT+BCS={n}");
                        let r = a.run("live", &c, T);
                        note(&r, &c);
                    }
                }
            }
            Err(f) => {
                ctx.fail("live", "read", &f);
                break;
            }
        }
    }

    // destructive set
    if destructive && !a.closed {
        let wait_lines = |a: &mut At, s: u64| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(s) && !a.closed {
                let _ = a.poll("call-control", Duration::from_millis(200));
            }
        };
        if siri == Some(1) || ag & (1 << 2) != 0 {
            let r = a.run("call-control", "AT+BVRA=1", T);
            note(&r, "AT+BVRA=1");
            wait_lines(&mut a, 4);
            let r = a.run("call-control", "AT+BVRA=0", T);
            note(&r, "AT+BVRA=0");
        }
        let r = a.run("call-control", "AT+BLDN", Duration::from_secs(10));
        note(&r, "AT+BLDN");
        wait_lines(&mut a, 5);
        let r = a.run("call-control", "AT+VTS=1", T);
        note(&r, "AT+VTS=1");
        for c in ["AT+CHLD=0", "AT+CHLD=1", "AT+CHLD=2", "AT+CHLD=3", "AT+CHLD=4"] {
            let r = a.run("call-control", c, T);
            note(&r, c);
        }
        let r = a.run("call-control", "AT+CHUP", T);
        note(&r, "AT+CHUP");
        if !dial.is_empty() {
            let c = format!("ATD{};", dial.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect::<String>());
            let r = a.run("call-control", &c, Duration::from_secs(10));
            note(&r, &c);
            wait_lines(&mut a, 5);
            let r = a.run("call-control", "AT+CHUP", T);
            note(&r, "AT+CHUP");
        }
        let mut w2 = console::Window::new(20.min(opts.window), "answer test", vec![(0, "Call this iPhone again: the tool answers with ATA, then hangs up with AT+CHUP after 3 s".into())]);
        while w2.tick() && !a.closed {
            if let Ok(lines) = a.poll("call-control", Duration::from_millis(200)) {
                if lines.iter().any(|l| l == "RING") {
                    let r = a.run("call-control", "ATA", T);
                    note(&r, "ATA");
                    wait_lines(&mut a, 3);
                    let r = a.run("call-control", "AT+CHUP", T);
                    note(&r, "AT+CHUP");
                    break;
                }
            }
        }
    } else if !destructive {
        ctx.skip("call-control", "ATA, AT+CHUP, AT+BLDN, ATD, AT+CHLD, AT+VTS and AT+BVRA need the call-control permission");
    }

    // phase 7: teardown and restore
    a.sock.close();
    std::thread::sleep(Duration::from_millis(500));
    drop(guard);
    for n in &nodes {
        let st = sysinfo::devnode_status(n).map(|(s, p)| format!("status 0x{s:X} problem {p}")).unwrap_or_else(|f| f.to_string());
        ctx.ok("restore", &format!("device node after restore {n}"), &[], &st);
    }
    ctx.say(&format!(
        "HFP summary: AG features {ag} [{}]; indicators [{}]; CHLD [{}]; BIND [{}]; XAPL {:?}; APLSIRI {:?}; unsolicited lines in the window {unsolicited}",
        bit_names(ag, at::AG_FEATURES),
        a.cind.join(", "),
        chld.join(" "),
        bind.join(" "),
        xapl,
        siri
    ));
    for (c, r) in &results {
        crate::log::line(&format!("              {c:<28} {r}"));
    }
    if ag != 0 {
        ctx.set_status(Status::Available, "SLC established and commands answered");
    } else {
        ctx.set_status(Status::Partial, "RFCOMM connected but no BRSF answer");
    }
}
