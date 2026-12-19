//! GATT client helpers over WinRT: sessions, uncached discovery, reads and writes that report
//! `GattCommunicationStatus` plus the ATT error byte, CCCD reads and writes, notifications into a
//! channel, and a full GATT table dump.

use crate::log::Ctx;
use crate::util::{att_name, bit_names, hex, ascii, Fail, R};
use crate::winrt::{buffer, bytes, guid_text, w, wait};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use windows::core::{GUID, Ref};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Cccd, GattCommunicationStatus, GattDeviceService,
    GattProtectionLevel, GattSession, GattSessionStatusChangedEventArgs, GattValueChangedEventArgs, GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
use windows::Foundation::{IReference, TypedEventHandler};

pub const T: Duration = Duration::from_secs(10);

pub const PROPS: &[(u32, &str)] = &[
    (0, "Broadcast"),
    (1, "Read"),
    (2, "WriteWithoutResponse"),
    (3, "Write"),
    (4, "Notify"),
    (5, "Indicate"),
    (6, "AuthenticatedSignedWrites"),
    (7, "ExtendedProperties"),
    (8, "ReliableWrites"),
    (9, "WritableAuxiliaries"),
];

pub fn props_text(p: u32) -> String {
    format!("0x{p:03X} [{}]", bit_names(p as u64, PROPS))
}

pub fn has(c: &GattCharacteristic, bit: u32) -> bool {
    c.CharacteristicProperties().map(|p| p.0 & (1 << bit) != 0).unwrap_or(false)
}

pub fn protection_text(p: GattProtectionLevel) -> &'static str {
    match p {
        GattProtectionLevel::Plain => "Plain",
        GattProtectionLevel::AuthenticationRequired => "AuthenticationRequired",
        GattProtectionLevel::EncryptionRequired => "EncryptionRequired",
        GattProtectionLevel::EncryptionAndAuthenticationRequired => "EncryptionAndAuthenticationRequired",
        _ => "unknown",
    }
}

pub fn status_name(s: GattCommunicationStatus) -> &'static str {
    match s {
        GattCommunicationStatus::Success => "Success",
        GattCommunicationStatus::Unreachable => "Unreachable",
        GattCommunicationStatus::ProtocolError => "ProtocolError",
        GattCommunicationStatus::AccessDenied => "AccessDenied",
        _ => "unknown",
    }
}

/// A failure from a GATT status and the optional ATT error byte.
pub fn status_fail(s: GattCommunicationStatus, att: Option<u8>, what: &str) -> Fail {
    match (s, att) {
        (GattCommunicationStatus::ProtocolError, Some(a)) => {
            Fail::new(format!("GattCommunicationStatus::ProtocolError ATT 0x{a:02X}"), format!("{what}: {}", att_name(a)))
        }
        _ => Fail::new(
            format!("GattCommunicationStatus::{}", status_name(s)),
            format!(
                "{what}: {}",
                match s {
                    GattCommunicationStatus::Unreachable => "no LE link (phone out of range, locked or Bluetooth off on the phone)",
                    GattCommunicationStatus::AccessDenied => "Windows denied access (not bonded, or a system-protected service)",
                    _ => "see status",
                }
            ),
        ),
    }
}

fn att_of(r: windows_core::Result<IReference<u8>>) -> Option<u8> {
    r.ok().and_then(|x| x.Value().ok())
}

pub fn mode_name(m: BluetoothCacheMode) -> &'static str {
    if m == BluetoothCacheMode::Uncached {
        "Uncached"
    } else {
        "Cached"
    }
}

/// The maintained session (opens and holds the LE link). Logs MaxPduSize and session events.
pub fn session(ctx: Ctx, dev: &BluetoothLEDevice) -> Option<GattSession> {
    let s = match bluetooth::devices::maintained_session(dev, false) {
        Ok(s) => s,
        Err(e) => {
            ctx.fail("session", "GattSession::FromDeviceIdAsync + MaintainConnection", &Fail::hr(&e));
            return None;
        }
    };
    let pdu = s.MaxPduSize().unwrap_or(0);
    ctx.ok(
        "session",
        "GattSession::FromDeviceIdAsync, MaintainConnection=true",
        &[],
        &format!(
            "MaxPduSize {pdu} (payload per notification {}), CanMaintainConnection {:?}, MaintainConnection {:?}, SessionStatus {:?}",
            pdu.saturating_sub(3),
            s.CanMaintainConnection().ok(),
            s.MaintainConnection().ok(),
            s.SessionStatus().ok()
        ),
    );
    let _ = s.SessionStatusChanged(&TypedEventHandler::<GattSession, GattSessionStatusChangedEventArgs>::new(
        move |_, a: Ref<GattSessionStatusChangedEventArgs>| {
            if let Ok(a) = a.ok() {
                ctx.ev("session", &[], &format!("SessionStatusChanged: {:?}, error {:?}", a.Status().ok(), a.Error().ok()));
            }
            Ok(())
        },
    ));
    let _ = s.MaxPduSizeChanged(&TypedEventHandler::<GattSession, windows_core::IInspectable>::new(move |s: Ref<GattSession>, _| {
        if let Ok(s) = s.ok() {
            ctx.ev("session", &[], &format!("MaxPduSizeChanged: {:?}", s.MaxPduSize().ok()));
        }
        Ok(())
    }));
    Some(s)
}

/// Waits up to `secs` for the LE link to come up (the maintained session connects it).
pub fn wait_connected(dev: &BluetoothLEDevice, secs: u64) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) {
        if bluetooth::devices::le_connected(dev) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bluetooth::devices::le_connected(dev)
}

pub fn services(ctx: Ctx, step: &str, dev: &BluetoothLEDevice, mode: BluetoothCacheMode) -> Vec<GattDeviceService> {
    let req = format!("GetGattServicesWithCacheModeAsync({})", mode_name(mode));
    let r = match w(&req, dev.GetGattServicesWithCacheModeAsync(mode)).and_then(|op| wait(op, T, &req)) {
        Ok(r) => r,
        Err(f) => {
            ctx.fail(step, &req, &f);
            return vec![];
        }
    };
    let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
    if st != GattCommunicationStatus::Success {
        ctx.fail(step, &req, &status_fail(st, att_of(r.ProtocolError()), &req));
        return vec![];
    }
    let v: Vec<GattDeviceService> = r.Services().map(|s| s.into_iter().collect()).unwrap_or_default();
    let list: Vec<String> =
        v.iter().map(|s| format!("{} @0x{:04X}", s.Uuid().map(|g| guid_text(&g)).unwrap_or_default(), s.AttributeHandle().unwrap_or(0))).collect();
    ctx.ok(step, &req, &[], &format!("{} services: {}", v.len(), list.join(", ")));
    v
}

/// One service by UUID (uncached), retried for `retry_secs` when the list is empty.
pub fn service(ctx: Ctx, step: &str, dev: &BluetoothLEDevice, uuid: GUID, retry_secs: u64) -> Option<GattDeviceService> {
    let req = format!("GetGattServicesForUuidWithCacheModeAsync({}, Uncached)", guid_text(&uuid));
    let t0 = Instant::now();
    loop {
        let r = dev.GetGattServicesForUuidWithCacheModeAsync(uuid, BluetoothCacheMode::Uncached).map_err(|e| Fail::hr_ctx(&req, &e));
        let r = r.and_then(|op| wait(op, T, &req));
        match r {
            Err(f) => {
                ctx.fail(step, &req, &f);
                return None;
            }
            Ok(r) => {
                let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
                if st != GattCommunicationStatus::Success {
                    ctx.fail(step, &req, &status_fail(st, att_of(r.ProtocolError()), &req));
                    return None;
                }
                let v: Vec<GattDeviceService> = r.Services().map(|s| s.into_iter().collect()).unwrap_or_default();
                if let Some(s) = v.first() {
                    ctx.ok(step, &req, &[], &format!("{} instance(s), first at handle 0x{:04X}", v.len(), s.AttributeHandle().unwrap_or(0)));
                    return Some(s.clone());
                }
                if t0.elapsed() >= Duration::from_secs(retry_secs) {
                    ctx.fail(step, &req, &Fail::new("NOT_PUBLISHED", "the phone lists no such service (not published, or consent missing)"));
                    return None;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

pub fn chars(ctx: Ctx, step: &str, svc: &GattDeviceService) -> Vec<GattCharacteristic> {
    let req = format!("{} GetCharacteristicsWithCacheModeAsync(Uncached)", svc.Uuid().map(|g| guid_text(&g)).unwrap_or_default());
    let r = svc.GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached).map_err(|e| Fail::hr_ctx(&req, &e)).and_then(|op| wait(op, T, &req));
    match r {
        Err(f) => {
            ctx.fail(step, &req, &f);
            vec![]
        }
        Ok(r) => {
            let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
            if st != GattCommunicationStatus::Success {
                ctx.fail(step, &req, &status_fail(st, att_of(r.ProtocolError()), &req));
                return vec![];
            }
            let v: Vec<GattCharacteristic> = r.Characteristics().map(|s| s.into_iter().collect()).unwrap_or_default();
            ctx.ok(step, &req, &[], &format!("{} characteristics", v.len()));
            v
        }
    }
}

pub fn find_char(cs: &[GattCharacteristic], uuid: GUID) -> Option<GattCharacteristic> {
    cs.iter().find(|c| c.Uuid().map(|u| u == uuid).unwrap_or(false)).cloned()
}

pub fn cuuid(c: &GattCharacteristic) -> String {
    c.Uuid().map(|g| guid_text(&g)).unwrap_or_default()
}

/// Prints a characteristic: UUID, handle, properties, protection level, user description,
/// presentation formats and every descriptor with its value (CCCD decoded).
pub fn describe(ctx: Ctx, step: &str, c: &GattCharacteristic, label: &str) {
    let p = c.CharacteristicProperties().map(|p| p.0).unwrap_or(0);
    let pl = c.ProtectionLevel().map(protection_text).unwrap_or("?");
    let ud = c.UserDescription().map(|h| h.to_string()).unwrap_or_default();
    let pf: Vec<String> = c
        .PresentationFormats()
        .map(|v| {
            v.into_iter()
                .map(|f| {
                    format!(
                        "format 0x{:02X} exponent {} unit 0x{:04X} namespace 0x{:02X} description 0x{:04X}",
                        f.FormatType().unwrap_or(0),
                        f.Exponent().unwrap_or(0),
                        f.Unit().unwrap_or(0),
                        f.Namespace().unwrap_or(0),
                        f.Description().unwrap_or(0)
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    ctx.ok(
        step,
        &format!("characteristic {label}"),
        &[],
        &format!(
            "uuid {} handle 0x{:04X} properties {} protection {pl}{}{}",
            cuuid(c),
            c.AttributeHandle().unwrap_or(0),
            props_text(p),
            if ud.is_empty() { String::new() } else { format!(" user description {ud:?}") },
            if pf.is_empty() { String::new() } else { format!(" presentation formats [{}]", pf.join("; ")) }
        ),
    );
    let req = format!("{label} GetDescriptorsWithCacheModeAsync(Uncached)");
    let r = c.GetDescriptorsWithCacheModeAsync(BluetoothCacheMode::Uncached).map_err(|e| Fail::hr_ctx(&req, &e)).and_then(|op| wait(op, T, &req));
    let ds = match r {
        Ok(r) if r.Status() == Ok(GattCommunicationStatus::Success) => r.Descriptors().map(|d| d.into_iter().collect::<Vec<_>>()).unwrap_or_default(),
        Ok(r) => {
            ctx.fail(step, &req, &status_fail(r.Status().unwrap_or(GattCommunicationStatus::Unreachable), att_of(r.ProtocolError()), &req));
            vec![]
        }
        Err(f) => {
            ctx.fail(step, &req, &f);
            vec![]
        }
    };
    for d in ds {
        let du = d.Uuid().map(|g| guid_text(&g)).unwrap_or_default();
        let h = d.AttributeHandle().unwrap_or(0);
        let dreq = format!("{label} descriptor {du} @0x{h:04X} read (Uncached)");
        let rr = d.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached).map_err(|e| Fail::hr_ctx(&dreq, &e)).and_then(|op| wait(op, T, &dreq));
        match rr {
            Ok(r) if r.Status() == Ok(GattCommunicationStatus::Success) => {
                let v = r.Value().map(|b| bytes(&b)).unwrap_or_default();
                let dec = match du.as_str() {
                    "2902" => format!("CCCD {}", cccd_text(&v)),
                    "2901" => format!("user description {:?}", String::from_utf8_lossy(&v)),
                    "2900" => format!("extended properties 0x{:04X}", crate::util::le16(&v, 0).unwrap_or(0)),
                    "2904" => presentation_text(&v),
                    _ => format!("{:?}", ascii(&v)),
                };
                ctx.ok(step, &dreq, &v, &dec);
            }
            Ok(r) => ctx.fail(step, &dreq, &status_fail(r.Status().unwrap_or(GattCommunicationStatus::Unreachable), att_of(r.ProtocolError()), &dreq)),
            Err(f) => ctx.fail(step, &dreq, &f),
        }
    }
}

pub fn cccd_text(v: &[u8]) -> String {
    let x = crate::util::le16(v, 0).unwrap_or(0);
    format!(
        "0x{x:04X} ({})",
        match x {
            0 => "None",
            1 => "Notify",
            2 => "Indicate",
            3 => "Notify+Indicate",
            _ => "reserved bits",
        }
    )
}

/// 0x2904: format, exponent, unit, namespace, description.
pub fn presentation_text(v: &[u8]) -> String {
    if v.len() < 7 {
        return format!("presentation format (short, {} B)", v.len());
    }
    format!(
        "presentation format 0x{:02X} exponent {} unit 0x{:04X} namespace 0x{:02X} description 0x{:04X}{}",
        v[0],
        v[1] as i8,
        crate::util::le16(v, 2).unwrap_or(0),
        v[4],
        crate::util::le16(v, 5).unwrap_or(0),
        if v[0] == 0x04 && crate::util::le16(v, 2) == Some(0x27AD) { " (uint8 percentage)" } else { "" }
    )
}

pub fn read_raw(c: &GattCharacteristic, mode: BluetoothCacheMode) -> R<Vec<u8>> {
    let what = format!("{} ReadValueWithCacheModeAsync({})", cuuid(c), mode_name(mode));
    let r = wait(w(&what, c.ReadValueWithCacheModeAsync(mode))?, T, &what)?;
    let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
    if st != GattCommunicationStatus::Success {
        return Err(status_fail(st, att_of(r.ProtocolError()), &what));
    }
    Ok(r.Value().map(|b| bytes(&b)).unwrap_or_default())
}

/// Read, logged with hex and a decoding from `dec`.
pub fn read(ctx: Ctx, step: &str, label: &str, c: &GattCharacteristic, dec: impl Fn(&[u8]) -> String) -> R<Vec<u8>> {
    let req = format!("read {label} (Uncached)");
    match read_raw(c, BluetoothCacheMode::Uncached) {
        Ok(v) => {
            ctx.ok(step, &req, &v, &dec(&v));
            Ok(v)
        }
        Err(f) => {
            ctx.fail(step, &req, &f);
            Err(f)
        }
    }
}

pub fn write_raw(c: &GattCharacteristic, data: &[u8], opt: GattWriteOption) -> R<()> {
    let what = format!(
        "{} WriteValueWithResultAndOptionAsync({})",
        cuuid(c),
        if opt == GattWriteOption::WriteWithoutResponse { "WriteWithoutResponse" } else { "WriteWithResponse" }
    );
    let b = buffer(data)?;
    let r = wait(w(&what, c.WriteValueWithResultAndOptionAsync(&b, opt))?, T, &what)?;
    let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
    if st != GattCommunicationStatus::Success {
        return Err(status_fail(st, att_of(r.ProtocolError()), &what));
    }
    Ok(())
}

/// Write, logged with the bytes sent and the result.
pub fn write(ctx: Ctx, step: &str, label: &str, c: &GattCharacteristic, data: &[u8], opt: GattWriteOption, meaning: &str) -> R<()> {
    let req = format!(
        "write {label} {} [{}] {meaning}",
        if opt == GattWriteOption::WriteWithoutResponse { "without response" } else { "with response" },
        hex(data)
    );
    let t0 = Instant::now();
    match write_raw(c, data, opt) {
        Ok(()) => {
            ctx.ok(step, &req, data, &format!("Success ({} ms)", t0.elapsed().as_millis()));
            Ok(())
        }
        Err(f) => {
            ctx.fail_raw(step, &req, &f, data);
            Err(f)
        }
    }
}

/// CCCD write with result (so the ATT byte is visible).
pub fn cccd(ctx: Ctx, step: &str, label: &str, c: &GattCharacteristic, value: Cccd) -> R<()> {
    let req = format!("{label} CCCD = {:?}", value);
    let r = c
        .WriteClientCharacteristicConfigurationDescriptorWithResultAsync(value)
        .map_err(|e| Fail::hr_ctx(&req, &e))
        .and_then(|op| wait(op, T, &req));
    match r {
        Ok(r) => {
            let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
            if st == GattCommunicationStatus::Success {
                ctx.ok(step, &req, &[], "Success");
                Ok(())
            } else {
                let f = status_fail(st, att_of(r.ProtocolError()), &req);
                ctx.fail(step, &req, &f);
                Err(f)
            }
        }
        Err(f) => {
            ctx.fail(step, &req, &f);
            Err(f)
        }
    }
}

pub fn cccd_read(ctx: Ctx, step: &str, label: &str, c: &GattCharacteristic) -> R<i32> {
    let req = format!("{label} ReadClientCharacteristicConfigurationDescriptorAsync");
    let r = c.ReadClientCharacteristicConfigurationDescriptorAsync().map_err(|e| Fail::hr_ctx(&req, &e)).and_then(|op| wait(op, T, &req));
    match r {
        Ok(r) => {
            let st = r.Status().unwrap_or(GattCommunicationStatus::Unreachable);
            if st == GattCommunicationStatus::Success {
                let v = r.ClientCharacteristicConfigurationDescriptor().map(|v| v.0).unwrap_or(-1);
                ctx.ok(step, &req, &[], &format!("CCCD {}", cccd_text(&(v as u16).to_le_bytes())));
                Ok(v)
            } else {
                let f = status_fail(st, att_of(r.ProtocolError()), &req);
                ctx.fail(step, &req, &f);
                Err(f)
            }
        }
        Err(f) => {
            ctx.fail(step, &req, &f);
            Err(f)
        }
    }
}

/// A received notification: when, from which characteristic tag, the bytes.
#[derive(Clone, Debug)]
pub struct Note {
    pub at: Instant,
    pub tag: &'static str,
    pub data: Vec<u8>,
}

/// Hooks ValueChanged; notifications go to `tx` tagged. Returns the token.
pub fn on_value(c: &GattCharacteristic, tag: &'static str, tx: Sender<Note>) -> R<i64> {
    w(
        "ValueChanged",
        c.ValueChanged(&TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_, a: Ref<GattValueChangedEventArgs>| {
                if let Ok(a) = a.ok() {
                    let data = a.CharacteristicValue().map(|b| bytes(&b)).unwrap_or_default();
                    let _ = tx.send(Note { at: Instant::now(), tag, data });
                }
                Ok(())
            },
        )),
    )
}

/// Every service, characteristic and descriptor (uncached) as text; reads readable values when
/// `read_values`. Never writes a CCCD.
pub fn dump_table(ctx: Ctx, step: &str, dev: &BluetoothLEDevice, read_values: bool) -> String {
    let mut out = String::new();
    let svcs = services(ctx, step, dev, BluetoothCacheMode::Uncached);
    for s in &svcs {
        let su = s.Uuid().map(|g| guid_text(&g)).unwrap_or_default();
        out.push_str(&format!("service {su} handle 0x{:04X}\n", s.AttributeHandle().unwrap_or(0)));
        for c in chars(ctx, step, s) {
            let p = c.CharacteristicProperties().map(|p| p.0).unwrap_or(0);
            out.push_str(&format!(
                "  characteristic {} handle 0x{:04X} properties {} protection {}\n",
                cuuid(&c),
                c.AttributeHandle().unwrap_or(0),
                props_text(p),
                c.ProtectionLevel().map(protection_text).unwrap_or("?")
            ));
            describe(ctx, step, &c, &format!("{su}/{}", cuuid(&c)));
            if read_values && p & 0x02 != 0 {
                match read(ctx, step, &format!("{su}/{}", cuuid(&c)), &c, |v| format!("utf8 {:?}", String::from_utf8_lossy(v))) {
                    Ok(v) => out.push_str(&format!("    value {} {:?}\n", hex(&v), String::from_utf8_lossy(&v))),
                    Err(f) => out.push_str(&format!("    read failed: {f}\n")),
                }
            }
        }
    }
    out
}
