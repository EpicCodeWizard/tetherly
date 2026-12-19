//! Logged SDP reads shared by the identity, PBAP, MAP, HFP and AVRCP tests: cached records,
//! live queries, and WinRT RFCOMM services with their raw attributes.

use crate::device::Phone;
use crate::log::Ctx;
use crate::sdp::{self, De, Summary};
use crate::util::{hex, Fail};
use crate::winrt::{bytes, guid_text, wait, w};
use std::time::Duration;
use windows::Devices::Bluetooth::Rfcomm::{RfcommDeviceService, RfcommServiceId};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothError};

/// Parses and prints one raw record; saves it; returns its summary.
pub fn dump_record(ctx: Ctx, step: &str, label: &str, blob: &[u8]) -> Option<(Summary, Vec<(u16, De)>)> {
    match sdp::parse_record(blob) {
        Ok(rec) => {
            let s = sdp::summarize(&rec);
            ctx.ok(step, &format!("SDP record {label}"), blob, &sdp::summary_line(&s));
            for l in sdp::describe_record(&rec) {
                crate::log::line(&format!("            {l}"));
            }
            Some((s, rec))
        }
        Err(e) => {
            ctx.fail_raw(step, &format!("parse SDP record {label}"), &Fail::new("SDP_PARSE", e), blob);
            None
        }
    }
}

/// `BluetoothDevice.SdpRecords`: what Windows cached at pairing or connection time.
pub fn cached(ctx: Ctx, step: &str, phone: &Phone) -> Vec<(Summary, Vec<(u16, De)>)> {
    let Some(d) = &phone.classic else {
        ctx.skip(step, "no classic BluetoothDevice for the phone");
        return vec![];
    };
    let recs = match d.SdpRecords() {
        Ok(v) => v.into_iter().map(|b| bytes(&b)).collect::<Vec<_>>(),
        Err(e) => {
            ctx.fail(step, "BluetoothDevice.SdpRecords", &Fail::hr(&e));
            return vec![];
        }
    };
    ctx.ok(step, "BluetoothDevice.SdpRecords (cached)", &[], &format!("{} records", recs.len()));
    if recs.is_empty() {
        ctx.say("No cached records: bthport never cached them. The live query below is the fallback.");
    }
    let mut out = Vec::new();
    let mut all = Vec::new();
    for (i, b) in recs.iter().enumerate() {
        all.extend_from_slice(format!("record {i} ({} B): {}\r\n", b.len(), hex(b)).as_bytes());
        if let Some(x) = dump_record(ctx, step, &format!("cached #{i}"), b) {
            out.push(x);
        }
    }
    if !recs.is_empty() {
        ctx.save("sdp_cached.txt", &all);
    }
    out
}

/// Live `WSALookupServiceBegin(LUP_FLUSHCACHE)` for one service class (0x0100 = all records).
pub fn live(ctx: Ctx, step: &str, phone: &Phone, class16: u16) -> Vec<(Summary, Vec<(u16, De)>)> {
    if phone.addr == 0 {
        ctx.skip(step, "no phone address");
        return vec![];
    }
    let req = format!("WSALookupServiceBegin(NS_BTH, {}, LUP_FLUSHCACHE|LUP_RETURN_BLOB)", sdp::uuid_name(sdp::uuid_from16(class16)));
    let t0 = std::time::Instant::now();
    match sdp::wsa_query(phone.addr, sdp::uuid_from16(class16), true) {
        Ok(recs) => {
            ctx.ok(step, &req, &[], &format!("{} records in {} ms", recs.len(), t0.elapsed().as_millis()));
            let mut out = Vec::new();
            let mut all = Vec::new();
            for (i, r) in recs.iter().enumerate() {
                all.extend_from_slice(format!("record {i} name {:?} ({} B): {}\r\n", r.name, r.blob.len(), hex(&r.blob)).as_bytes());
                if let Ok(n) = sdp::win_enum_count(&r.blob) {
                    crate::log::text_only(&format!("            BluetoothSdpEnumAttributes walks {n} attributes"));
                }
                if let Some(x) = dump_record(ctx, step, &format!("live {:04X} #{i} {:?}", class16, r.name), &r.blob) {
                    out.push(x);
                }
            }
            if !recs.is_empty() {
                ctx.save(&format!("sdp_live_{class16:04X}.txt"), &all);
            }
            out
        }
        Err(f) => {
            ctx.fail(step, &req, &f);
            vec![]
        }
    }
}

pub fn bt_error_name(e: BluetoothError) -> &'static str {
    match e {
        BluetoothError::Success => "Success",
        BluetoothError::RadioNotAvailable => "RadioNotAvailable",
        BluetoothError::ResourceInUse => "ResourceInUse",
        BluetoothError::DeviceNotConnected => "DeviceNotConnected",
        BluetoothError::OtherError => "OtherError",
        BluetoothError::DisabledByPolicy => "DisabledByPolicy",
        BluetoothError::NotSupported => "NotSupported",
        BluetoothError::DisabledByUser => "DisabledByUser",
        BluetoothError::ConsentRequired => "ConsentRequired",
        BluetoothError::TransportNotSupported => "TransportNotSupported",
        _ => "unknown",
    }
}

/// WinRT RFCOMM services (all, or one short UUID), uncached, each with its raw SDP attributes.
pub fn rfcomm(ctx: Ctx, step: &str, phone: &Phone, id: Option<u16>) -> Vec<(RfcommDeviceService, Vec<(u16, De)>)> {
    let Some(d) = &phone.classic else {
        ctx.skip(step, "no classic BluetoothDevice for the phone");
        return vec![];
    };
    let req = match id {
        Some(s) => format!("GetRfcommServicesForIdWithCacheModeAsync(FromShortId(0x{s:04X}), Uncached)"),
        None => "GetRfcommServicesWithCacheModeAsync(Uncached)".to_string(),
    };
    let op = match id {
        Some(s) => RfcommServiceId::FromShortId(s as u32).and_then(|sid| d.GetRfcommServicesForIdWithCacheModeAsync(&sid, BluetoothCacheMode::Uncached)),
        None => d.GetRfcommServicesWithCacheModeAsync(BluetoothCacheMode::Uncached),
    };
    let r = match w(&req, op).and_then(|op| wait(op, Duration::from_secs(30), &req)) {
        Ok(r) => r,
        Err(f) => {
            ctx.fail(step, &req, &f);
            return vec![];
        }
    };
    let err = r.Error().unwrap_or(BluetoothError::OtherError);
    let svcs: Vec<RfcommDeviceService> = r.Services().map(|s| s.into_iter().collect()).unwrap_or_default();
    if err != BluetoothError::Success {
        ctx.fail(step, &req, &Fail::new(format!("BluetoothError::{}", bt_error_name(err)), format!("{} services", svcs.len())));
    } else {
        ctx.ok(step, &req, &[], &format!("BluetoothError::Success, {} services", svcs.len()));
    }
    let mut out = Vec::new();
    for s in svcs {
        let sid = s.ServiceId().and_then(|i| i.Uuid()).map(|g| guid_text(&g)).unwrap_or_default();
        let host = s.ConnectionHostName().and_then(|h| h.RawName()).map(|h| h.to_string()).unwrap_or_default();
        let name = s.ConnectionServiceName().map(|h| h.to_string()).unwrap_or_default();
        ctx.ok(
            step,
            &format!("RfcommDeviceService {sid}"),
            &[],
            &format!("ConnectionHostName {host:?} ConnectionServiceName {name:?} ProtectionLevel {:?} MaxProtectionLevel {:?}", s.ProtectionLevel().ok(), s.MaxProtectionLevel().ok()),
        );
        let areq = format!("{sid} GetSdpRawAttributesWithCacheModeAsync(Uncached)");
        let attrs = match w(&areq, s.GetSdpRawAttributesWithCacheModeAsync(BluetoothCacheMode::Uncached)).and_then(|op| wait(op, Duration::from_secs(30), &areq)) {
            Ok(m) => {
                let mut v: Vec<(u16, Vec<u8>)> = m.into_iter().filter_map(|kv| Some((kv.Key().ok()? as u16, bytes(&kv.Value().ok()?)))).collect();
                v.sort_by_key(|x| x.0);
                v
            }
            Err(f) => {
                ctx.fail(step, &areq, &f);
                vec![]
            }
        };
        let mut rec = Vec::new();
        for (aid, raw) in &attrs {
            match sdp::parse_de(raw) {
                Ok((de, _)) => rec.push((*aid, de)),
                Err(e) => crate::log::line(&format!("            0x{aid:04X} unparsed ({e}): {}", hex(raw))),
            }
        }
        if !attrs.is_empty() {
            let all: Vec<u8> = attrs.iter().flat_map(|(_, r)| r.clone()).collect();
            ctx.ok(step, &areq, &all, &format!("{} attributes: {}", attrs.len(), sdp::summary_line(&sdp::summarize(&rec))));
            for l in sdp::describe_record(&rec) {
                crate::log::line(&format!("            {l}"));
            }
        }
        out.push((s, rec));
    }
    out
}
