//! Protocol 7: Phone Book Access (PBAP 1.2) as PCE over OBEX on RFCOMM. SDP, connect (secure
//! then plain), OBEX CONNECT with features, GetPhonebookSize for every repository object, full
//! pulls in vCard 3.0, 2.1 and filtered, browsing with listings and app parameter probes, entries,
//! missed calls (the reset is behind a y/N), version counters and DISCONNECT. PSM and SRM
//! (GOEP over L2CAP) are not reachable from Windows user mode.

use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::obex::{self, app, conn_id, name, typ, Client, GetResult, Hdr};
use crate::sock::BtSock;
use crate::textfmt::{attr, vcard_stats, xml_elements};
use crate::util::{be16, bit_names, hex, Fail};
use crate::{console, sdp, sdpdump, sysinfo, Opts};
use std::time::Duration;

const PSE: u128 = 0x0000112F_0000_1000_8000_00805F9B34FB;
type Tlv = (u8, Vec<u8>);
const PP: Duration = Duration::from_secs(30);
const PULL: Duration = Duration::from_secs(120);

pub fn tag_name(t: u8) -> &'static str {
    match t {
        0x01 => "Order",
        0x02 => "SearchValue",
        0x03 => "SearchProperty",
        0x04 => "MaxListCount",
        0x05 => "ListStartOffset",
        0x06 => "PropertySelector",
        0x07 => "Format",
        0x08 => "PhonebookSize",
        0x09 => "NewMissedCalls",
        0x0A => "PrimaryFolderVersion",
        0x0B => "SecondaryFolderVersion",
        0x0C => "vCardSelector",
        0x0D => "DatabaseIdentifier",
        0x0E => "vCardSelectorOperator",
        0x0F => "ResetNewMissedCalls",
        0x10 => "PbapSupportedFeatures",
        _ => "unknown",
    }
}

/// Size, new missed calls, primary and secondary counters, database id.
pub type SizeFields = (Option<u16>, Option<u8>, Option<String>, Option<String>, Option<String>);

/// The response app params as a table.
pub fn size_fields(ap: &[u8]) -> SizeFields {
    let mut out = (None, None, None, None, None);
    for (t, v) in obex::app_decode(ap) {
        match t {
            0x08 => out.0 = be16(&v, 0),
            0x09 => out.1 = v.first().copied(),
            0x0A => out.2 = Some(hex(&v)),
            0x0B => out.3 = Some(hex(&v)),
            0x0D => out.4 = Some(hex(&v)),
            _ => {}
        }
    }
    out
}

/// PropertySelector bits 0..31 and 39.
pub const PROPERTY_BITS: &[(u32, &str)] = &[
    (0, "VERSION"),
    (1, "FN"),
    (2, "N"),
    (3, "PHOTO"),
    (4, "BDAY"),
    (5, "ADR"),
    (6, "LABEL"),
    (7, "TEL"),
    (8, "EMAIL"),
    (9, "MAILER"),
    (10, "TZ"),
    (11, "GEO"),
    (12, "TITLE"),
    (13, "ROLE"),
    (14, "LOGO"),
    (15, "AGENT"),
    (16, "ORG"),
    (17, "NOTE"),
    (18, "REV"),
    (19, "SOUND"),
    (20, "URL"),
    (21, "UID"),
    (22, "KEY"),
    (23, "NICKNAME"),
    (24, "CATEGORIES"),
    (25, "PRODID"),
    (26, "CLASS"),
    (27, "SORT-STRING"),
    (28, "X-IRMC-CALL-DATETIME"),
    (29, "X-BT-SPEEDDIALKEY"),
    (30, "X-BT-UCI"),
    (31, "X-BT-UID"),
    (39, "PROPRIETARY_FILTER"),
];

fn code(r: &Result<GetResult, Fail>) -> String {
    match r {
        Ok(g) => obex::code_text(g.code),
        Err(f) => f.code.clone(),
    }
}

fn log_get(ctx: Ctx, step: &str, what: &str, r: &Result<GetResult, Fail>) {
    match r {
        Ok(g) if g.code == 0xA0 => ctx.ok(
            step,
            what,
            &[],
            &format!(
                "{} body {} B in {} packets, {} ms ({:.1} KB/s){} {}",
                obex::code_text(g.code),
                g.body.len(),
                g.packets,
                g.ms,
                if g.ms > 0 { g.body.len() as f64 / g.ms as f64 } else { 0.0 },
                if g.aborted { " ABORTED" } else { "" },
                obex::app_text(&g.app_params, tag_name)
            ),
        ),
        Ok(g) => ctx.fail(step, what, &Fail::new(obex::code_text(g.code), format!("{} (response app params: {})", obex::code_name(g.code), obex::app_text(&g.app_params, tag_name)))),
        Err(f) => ctx.fail(step, what, f),
    }
}

fn get(c: &mut Client, step: &str, what: &str, hs: Vec<Hdr>, total: Duration) -> Result<GetResult, Fail> {
    let r = c.get(step, hs, PP, total);
    log_get(c.ctx, step, what, &r);
    r
}

fn setpath(c: &mut Client, step: &str, flags: u8, n: Option<&str>) -> bool {
    let what = format!("SETPATH flags 0x{flags:02X} {:?}", n);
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

fn open(ctx: Ctx, phone: &Phone) -> Option<BtSock> {
    for secure in [true, false] {
        let what = format!("RFCOMM connect to PBAP PSE 0x112F ({})", if secure { "SO_BTH_AUTHENTICATE + SO_BTH_ENCRYPT" } else { "no socket security options" });
        let t0 = std::time::Instant::now();
        match BtSock::connect(phone.addr, Some(PSE), 0, Duration::from_secs(20), secure) {
            Ok(s) => {
                ctx.ok("connect", &what, &[], &format!("{} ms", t0.elapsed().as_millis()));
                return Some(s);
            }
            Err(f) => ctx.fail("connect", &what, &f),
        }
    }
    None
}

pub fn run(ctx: Ctx, phone: &Phone, _opts: &Opts) {
    // step 0
    ctx.say(&format!(
        "Address {} paired {:?}. {}",
        phone.addr_text(),
        phone.classic.as_ref().and_then(|d| d.DeviceInformation().and_then(|i| i.Pairing()).and_then(|p| p.IsPaired()).ok()),
        sysinfo::phone_link_text()
    ));
    if phone.classic.is_none() || phone.addr == 0 {
        ctx.fail("preflight", "paired iPhone (classic)", &Fail::new("NOT_FOUND", "not paired"));
        ctx.set_status(Status::Unavailable, "no classic device");
        return;
    }
    console::stall("On the iPhone: Settings > Bluetooth > (i) next to this PC > turn on Sync Contacts. Close Phone Link.");
    let reset_ok = console::confirm("PBAP can reset the phone's new-missed-calls counter (ResetNewMissedCalls), which clears the missed-call badge state. Allow?");

    // step 1: SDP
    let svcs = sdpdump::rfcomm(ctx, "sdp", phone, Some(0x112F));
    let live = sdpdump::live(ctx, "sdp", phone, 0x112F);
    let rec = svcs.first().map(|(_, r)| r.clone()).or_else(|| live.first().map(|(_, r)| r.clone())).unwrap_or_default();
    let summ = sdp::summarize(&rec);
    let feats = summ.features32;
    let repos = rec.iter().find(|(id, _)| *id == 0x0314).and_then(|(_, v)| v.uint()).map(|x| x as u64);
    ctx.say(&format!(
        "PSE: version {:?}, RFCOMM {:?}, GOEP PSM {:?} (not usable from user mode), repositories {}, features {}",
        summ.profiles.iter().map(|p| format!("0x{:04X}", p.1)).collect::<Vec<_>>(),
        summ.rfcomm,
        summ.goep_psm,
        repos.map(|r| bit_names(r, sdp::PBAP_REPOS)).unwrap_or_else(|| "absent".into()),
        feats.map(|f| bit_names(f as u64, sdp::PBAP_FEATURES)).unwrap_or_else(|| "absent (BlueZ assumes 0x3: download and browse)".into())
    ));
    if rec.is_empty() {
        ctx.say("No PSE record: Sync Contacts may be off, or the iPhone does not publish it yet.");
    }
    ctx.unreachable("goep", "GOEP 2.0 over L2CAP (GoepL2capPsm) with SRM 0x97", "Windows user mode has no L2CAP sockets; RFCOMM stop-and-wait is used instead");

    // step 2
    let Some(sock) = open(ctx, phone) else {
        ctx.set_status(Status::Unavailable, "RFCOMM connect to the PSE failed");
        return;
    };
    let mut c = Client::new(Box::new(sock), ctx, 0xFFFF, tag_name);

    // step 3
    let mut hs = vec![Hdr::Bytes(obex::hi::TARGET, obex::PBAP_TARGET.to_vec())];
    if feats.is_some() {
        hs.push(app(&[(0x10, 0x0000_03FFu32.to_be_bytes().to_vec())]));
    }
    let mut r = c.connect("connect", hs, Duration::from_secs(20));
    if matches!(&r, Ok(x) if x.code == 0xC0) && feats.is_some() {
        ctx.say("0xC0 Bad Request: retrying CONNECT without the features parameter");
        r = c.connect("connect", vec![Hdr::Bytes(obex::hi::TARGET, obex::PBAP_TARGET.to_vec())], Duration::from_secs(20));
    }
    match &r {
        Ok(x) if x.ok() => {
            let who = x.hdr(obex::hi::WHO).and_then(|h| h.bytes()).map(|b| b == obex::PBAP_TARGET).unwrap_or(false);
            ctx.ok("connect", "OBEX CONNECT (PBAP target)", &x.raw, &format!("peer max packet {}, Who equals Target {who}, Connection ID {:?}", c.peer_max, c.conn_id));
            if c.conn_id.is_none() {
                ctx.say("Spec violation: no Connection ID. Continuing without one.");
            }
        }
        Ok(x) => {
            let f = obex::fail_code(x, "CONNECT");
            ctx.fail("connect", "OBEX CONNECT (PBAP target)", &f);
            if x.code == 0xC1 {
                ctx.say(&format!("Authentication challenge: {}", obex::headers_text(&x.headers, obex::no_names)));
            }
            ctx.say(match x.code {
                0xC3 => "Forbidden: Sync Contacts is probably off.",
                0xD3 => "Service Unavailable: busy, or another PCE (Phone Link) is connected. Not retrying.",
                _ => "CONNECT refused.",
            });
            c.close();
            ctx.set_status(Status::Unavailable, &format!("CONNECT answered {}", obex::code_text(x.code)));
            return;
        }
        Err(f) => {
            ctx.fail("connect", "OBEX CONNECT", f);
            ctx.set_status(Status::Unavailable, "no CONNECT response");
            return;
        }
    }

    // step 4: sizes
    let objects = [
        "telecom/pb.vcf",
        "telecom/ich.vcf",
        "telecom/och.vcf",
        "telecom/mch.vcf",
        "telecom/cch.vcf",
        "telecom/spd.vcf",
        "telecom/fav.vcf",
        "SIM1/telecom/pb.vcf",
        "SIM1/telecom/ich.vcf",
        "SIM1/telecom/och.vcf",
        "SIM1/telecom/mch.vcf",
        "SIM1/telecom/cch.vcf",
    ];
    let mut sizes: Vec<(String, String, Option<u16>)> = Vec::new();
    let size_of = |c: &mut Client, step: &str, o: &str| -> (Result<GetResult, Fail>, Option<u16>) {
        let r = get(c, step, &format!("GetPhonebookSize {o}"), vec![name(o), typ("x-bt/phonebook"), app(&[(0x04, vec![0, 0]), (0x05, vec![0, 0])])], PP);
        let s = r.as_ref().ok().and_then(|g| size_fields(&g.app_params).0);
        (r, s)
    };
    let mut pb_fields = None;
    for o in objects {
        let (r, s) = size_of(&mut c, "size", o);
        if let Ok(g) = &r {
            let f = size_fields(&g.app_params);
            crate::log::line(&format!(
                "              {o:<22} {:<28} size {:?} new missed {:?} primary {:?} secondary {:?} database {:?}",
                obex::code_text(g.code),
                f.0,
                f.1,
                f.2,
                f.3,
                f.4
            ));
            if o == "telecom/pb.vcf" {
                pb_fields = Some(f);
            }
        }
        sizes.push((o.to_string(), code(&r), s));
    }
    if sizes.first().and_then(|s| s.2) == Some(0) {
        ctx.say("pb has 0 entries with OK: probably a permission state (Sync Contacts off, or off by default after re-pairing), not an empty phonebook.");
    }

    // step 5: full pulls
    ctx.say(&format!("Pulls use PropertySelector all 64 bits, then 0x87 = {}", bit_names(0x87, PROPERTY_BITS)));
    let mut inventory = std::collections::BTreeMap::new();
    for (o, codetext, s) in sizes.clone() {
        if s == Some(0) || (!codetext.contains("0xA0") && s.is_none()) {
            continue;
        }
        let short = o.replace('/', "_");
        for (label, fmt, filt, file) in [
            ("vCard 3.0, all properties", 1u8, [0xFFu8; 8], format!("{short}.v30.vcf")),
            ("vCard 2.1, all properties", 0u8, [0xFFu8; 8], format!("{short}.v21.vcf")),
            ("vCard 3.0, filtered to VERSION FN N TEL (PropertySelector 0x87)", 1u8, [0, 0, 0, 0, 0, 0, 0, 0x87], format!("{short}.filtered.vcf")),
        ] {
            let r = get(
                &mut c,
                "pull",
                &format!("PullPhoneBook {o} ({label})"),
                vec![name(&o), typ("x-bt/phonebook"), app(&[(0x06, filt.to_vec()), (0x07, vec![fmt]), (0x04, vec![0xFF, 0xFF]), (0x05, vec![0, 0])])],
                PULL,
            );
            if let Ok(g) = &r {
                if !g.body.is_empty() {
                    ctx.save(&file, &g.body);
                    let text = String::from_utf8_lossy(&g.body).to_string();
                    let st = vcard_stats(&text);
                    let owner_first = text.find("BEGIN:VCARD").is_some() && o.ends_with("pb.vcf");
                    ctx.say(&format!(
                        "{o} {label}: {} vCards, {} photos ({} B), first FN {:?}{}, call times {:?}",
                        st.cards,
                        st.photos,
                        st.photo_bytes,
                        st.first_fn,
                        if owner_first { " (0.vcf, the owner card, comes first)" } else { "" },
                        st.call_datetimes
                    ));
                    crate::log::line(&format!(
                        "              properties: {}",
                        st.props.iter().map(|(k, n)| format!("{k} x{n}")).collect::<Vec<_>>().join(", ")
                    ));
                    if fmt == 1 && filt[0] == 0xFF {
                        for (k, n) in st.props {
                            *inventory.entry(k).or_insert(0) += n;
                        }
                    }
                }
            }
        }
    }

    // step 6: browse
    let browse = feats.map(|f| f & 2 != 0).unwrap_or(true);
    let mut listing_names: Vec<String> = Vec::new();
    let mut tels: Vec<String> = Vec::new();
    if let Ok(t) = std::fs::read_to_string(crate::log::out_dir().unwrap_or_default().join("p07_telecom_pb.vcf.v30.vcf")) {
        tels = vcard_stats(&t).tels;
    }
    if browse {
        setpath(&mut c, "browse", 0x02, Some(""));
        if setpath(&mut c, "browse", 0x02, Some("telecom")) {
            let mut handles: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
            for f in ["pb", "ich", "och", "mch", "cch", "spd", "fav"] {
                let r = get(&mut c, "browse", &format!("PullvCardListing {f}"), vec![name(f), typ("x-bt/vcard-listing"), app(&[(0x01, vec![0]), (0x04, vec![0xFF, 0xFF]), (0x05, vec![0, 0])])], PULL);
                if let Ok(g) = &r {
                    if !g.body.is_empty() {
                        ctx.save(&format!("listing_{f}.xml"), &g.body);
                        let cards = xml_elements(&String::from_utf8_lossy(&g.body), "card");
                        ctx.say(&format!(
                            "{f} listing: {} cards; first: {}",
                            cards.len(),
                            cards.iter().take(5).map(|c| format!("{}={:?}", attr(c, "handle").unwrap_or(""), attr(c, "name").unwrap_or(""))).collect::<Vec<_>>().join(", ")
                        ));
                        handles.insert(f.to_string(), cards.iter().filter_map(|c| attr(c, "handle").map(|s| s.to_string())).collect());
                        if f == "pb" {
                            listing_names = cards.iter().filter_map(|c| attr(c, "name").map(|s| s.to_string())).collect();
                        }
                    }
                }
            }
            // ordering and search probes against the indexed baseline
            let base: Vec<String> = handles.get("pb").cloned().unwrap_or_default();
            let name_sub: String = listing_names.iter().find(|n| n.chars().filter(|c| c.is_alphabetic()).count() >= 3).map(|n| n.chars().filter(|c| c.is_alphabetic()).take(3).collect()).unwrap_or_else(|| "a".into());
            let num_sub: String = tels.first().map(|t| t.chars().filter(|c| c.is_ascii_digit()).rev().take(4).collect::<String>().chars().rev().collect()).unwrap_or_else(|| "1".into());
            let probes: Vec<(String, Vec<Tlv>)> = vec![
                ("Order alphabetical".into(), vec![(0x01, vec![1]), (0x04, vec![0xFF, 0xFF])]),
                ("Order phonetic".into(), vec![(0x01, vec![2]), (0x04, vec![0xFF, 0xFF])]),
                (format!("Search name {name_sub:?}"), vec![(0x03, vec![0]), (0x02, name_sub.as_bytes().to_vec()), (0x04, vec![0xFF, 0xFF])]),
                (format!("Search number {num_sub:?}"), vec![(0x03, vec![1]), (0x02, num_sub.as_bytes().to_vec()), (0x04, vec![0xFF, 0xFF])]),
                ("vCardSelector PHOTO, operator AND".into(), vec![(0x0C, vec![0, 0, 0, 0, 0, 0, 0, 0x08]), (0x0E, vec![1]), (0x04, vec![0xFF, 0xFF])]),
            ];
            for (label, params) in probes {
                let r = get(&mut c, "probe", &format!("PullvCardListing pb, {label}"), vec![name("pb"), typ("x-bt/vcard-listing"), app(&params)], PULL);
                let verdict = match &r {
                    Ok(g) if g.code == 0xA0 => {
                        let hs: Vec<String> = xml_elements(&String::from_utf8_lossy(&g.body), "card").iter().filter_map(|c| attr(c, "handle").map(|s| s.to_string())).collect();
                        if hs == base {
                            format!("ignored (same {} handles as the baseline)", hs.len())
                        } else {
                            format!("honored ({} handles vs {} in the baseline)", hs.len(), base.len())
                        }
                    }
                    other => format!("error {}", code(other)),
                };
                ctx.say(&format!("Probe {label}: {verdict}"));
            }
            // entries
            for f in ["pb", "ich", "och", "mch"] {
                if !setpath(&mut c, "entries", 0x02, Some(f)) {
                    continue;
                }
                let hs = handles.get(f).cloned().unwrap_or_default();
                let mut pick: Vec<String> = vec!["0.vcf".into(), "1.vcf".into()];
                if let Some(l) = hs.last() {
                    pick.push(l.clone());
                }
                pick.dedup();
                let mut uid = None;
                for h in pick {
                    let r = get(&mut c, "entries", &format!("PullvCardEntry {f}/{h}"), vec![name(&h), typ("x-bt/vcard"), app(&[(0x06, vec![0xFF; 8]), (0x07, vec![1])])], PULL);
                    if let Ok(g) = &r {
                        if !g.body.is_empty() {
                            ctx.save(&format!("entry_{f}_{}", crate::util::file_safe(&h)), &g.body);
                            uid = uid.or_else(|| vcard_stats(&String::from_utf8_lossy(&g.body)).uids.first().cloned());
                        }
                    }
                }
                if let Some(u) = uid {
                    let n = format!("X-BT-UID:{u}");
                    let _ = get(&mut c, "entries", &format!("PullvCardEntry {f}/{n}"), vec![name(&n), typ("x-bt/vcard"), app(&[(0x07, vec![1])])], PULL);
                }
                setpath(&mut c, "entries", 0x03, None);
            }
        }
    } else {
        ctx.skip("browse", "PbapSupportedFeatures has no browsing bit: download-only PSE");
    }

    // step 7: missed calls
    let (r, _) = size_of(&mut c, "missed", "telecom/mch.vcf");
    let nm0 = r.as_ref().ok().and_then(|g| size_fields(&g.app_params).1);
    ctx.say(&format!("NewMissedCalls before: {nm0:?}"));
    let enhanced = feats.map(|f| f & (1 << 5) != 0).unwrap_or(false);
    if reset_ok && enhanced {
        let _ = get(&mut c, "missed", "PullPhoneBook mch with ResetNewMissedCalls", vec![name("telecom/mch.vcf"), typ("x-bt/phonebook"), app(&[(0x04, vec![0, 0]), (0x0F, vec![1])])], PP);
        let (r, _) = size_of(&mut c, "missed", "telecom/mch.vcf");
        ctx.say(&format!("NewMissedCalls after reset: {:?}", r.as_ref().ok().and_then(|g| size_fields(&g.app_params).1)));
    } else if !reset_ok {
        ctx.skip("missed", "ResetNewMissedCalls needs the permission");
    } else {
        ctx.skip("missed", "ResetNewMissedCalls needs feature bit 5 (enhanced missed calls), which the PSE does not set");
    }

    // step 8: version counters
    let (r, _) = size_of(&mut c, "counters", "telecom/pb.vcf");
    let again = r.as_ref().ok().map(|g| size_fields(&g.app_params));
    ctx.say(&format!("Version counters and database id, first vs second read: {:?} vs {:?} ({})", pb_fields, again, if pb_fields == again { "stable" } else { "changed" }));

    // step 9
    match c.disconnect("disconnect") {
        Ok(r) => ctx.ok("disconnect", "OBEX DISCONNECT", &r.raw, &obex::code_text(r.code)),
        Err(f) => ctx.fail("disconnect", "OBEX DISCONNECT", &f),
    }
    c.close();
    ctx.say(&format!(
        "PBAP summary: sizes {}; vCard property inventory: {}",
        sizes.iter().map(|(o, c, s)| format!("{o}={c}/{s:?}")).collect::<Vec<_>>().join(", "),
        inventory.iter().map(|(k, n)| format!("{k} x{n}")).collect::<Vec<_>>().join(", ")
    ));
    let pb_ok = sizes.first().map(|s| s.1.contains("0xA0")).unwrap_or(false);
    ctx.set_status(if pb_ok { Status::Available } else { Status::Partial }, if pb_ok { "CONNECT and phonebook requests answered" } else { "connected; phonebook requests refused" });
    let _ = conn_id(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_response_fields() {
        let ap = obex::app_encode(&[(0x08, vec![0x05, 0xA1]), (0x09, vec![3]), (0x0D, vec![0xAB; 16])]);
        let f = size_fields(&ap);
        assert_eq!(f.0, Some(1441));
        assert_eq!(f.1, Some(3));
        assert!(f.4.unwrap().starts_with("AB AB"));
        assert_eq!(tag_name(0x0F), "ResetNewMissedCalls");
        assert_eq!(bit_names(0x87, PROPERTY_BITS), "VERSION, FN, N, TEL");
    }

    #[test]
    fn pull_request_matches_note() {
        // the expected PullPhoneBook AppParams block: 4C 00 18, 06 08 FF*8, 07 01 01, 04 02 FF FF, 05 02 00 00
        let a = app(&[(0x06, vec![0xFF; 8]), (0x07, vec![1]), (0x04, vec![0xFF, 0xFF]), (0x05, vec![0, 0])]);
        let mut v = Vec::new();
        a.encode(&mut v);
        assert_eq!(&v[..3], &[0x4C, 0x00, 0x18]);
        assert_eq!(v.len(), 0x18);
    }
}
