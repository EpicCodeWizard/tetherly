//! SDP data elements and service records: a pure parser and decoders (tested with sample
//! bytes), plus the two Windows read paths: the records Windows cached
//! (`BluetoothDevice.SdpRecords`, `GetSdpRawAttributes`) and a live query
//! (`WSALookupServiceBegin` with `LUP_FLUSHCACHE`).

use crate::util::{be16, bit_names, hex};

pub const BASE: u128 = 0x0000_0000_0000_1000_8000_0080_5F9B_34FB;

pub fn uuid_from16(v: u16) -> u128 {
    ((v as u128) << 96) | BASE
}

/// The 16-bit form of a base UUID.
pub fn short(u: u128) -> Option<u16> {
    if u & ((1u128 << 96) - 1) == BASE && (u >> 112) == 0 {
        Some((u >> 96) as u16)
    } else {
        None
    }
}

/// One SDP data element.
#[derive(Clone, Debug, PartialEq)]
pub enum De {
    Nil,
    /// Value and size in bytes.
    Uint(u128, u8),
    Int(i128, u8),
    /// Full 128-bit UUID and the size it was sent in.
    Uuid(u128, u8),
    Text(Vec<u8>),
    Bool(bool),
    Seq(Vec<De>),
    Alt(Vec<De>),
    Url(Vec<u8>),
    Unknown(u8, Vec<u8>),
}

impl De {
    pub fn uint(&self) -> Option<u128> {
        match self {
            De::Uint(v, _) => Some(*v),
            _ => None,
        }
    }
    pub fn uuid(&self) -> Option<u128> {
        match self {
            De::Uuid(u, _) => Some(*u),
            _ => None,
        }
    }
    pub fn items(&self) -> &[De] {
        match self {
            De::Seq(v) | De::Alt(v) => v,
            _ => &[],
        }
    }
    pub fn text(&self) -> Option<String> {
        match self {
            De::Text(b) | De::Url(b) => Some(String::from_utf8_lossy(b).trim_end_matches('\0').to_string()),
            _ => None,
        }
    }
}

fn need(b: &[u8], at: usize, n: usize) -> Result<&[u8], String> {
    b.get(at..at + n).ok_or_else(|| format!("element needs {n} bytes at offset {at}, buffer has {}", b.len()))
}

fn int_be(b: &[u8]) -> u128 {
    b.iter().fold(0u128, |a, &x| (a << 8) | x as u128)
}

/// Parses one element; returns it and the bytes used.
pub fn parse_de(b: &[u8]) -> Result<(De, usize), String> {
    let h = *b.first().ok_or("empty buffer")?;
    let t = h >> 3;
    let s = h & 7;
    // variable-length forms
    let var = |at: usize| -> Result<(usize, usize), String> {
        match s {
            5 => Ok((*need(b, at, 1)?.first().unwrap() as usize, 2)),
            6 => Ok((be16(need(b, at, 2)?, 0).unwrap() as usize, 3)),
            7 => {
                let x = need(b, at, 4)?;
                Ok((u32::from_be_bytes([x[0], x[1], x[2], x[3]]) as usize, 5))
            }
            _ => Err(format!("size index {s} is not variable for type {t}")),
        }
    };
    let fixed = |s: u8| -> Result<usize, String> {
        match s {
            0 => Ok(1),
            1 => Ok(2),
            2 => Ok(4),
            3 => Ok(8),
            4 => Ok(16),
            _ => Err(format!("size index {s} is not fixed for type {t}")),
        }
    };
    match t {
        0 => Ok((De::Nil, 1)),
        1 | 2 => {
            let n = fixed(s)?;
            let v = need(b, 1, n)?;
            let u = int_be(v);
            if t == 1 {
                Ok((De::Uint(u, n as u8), 1 + n))
            } else {
                let bits = n as u32 * 8;
                let sv = if bits < 128 && u & (1u128 << (bits - 1)) != 0 { u as i128 - (1i128 << bits) } else { u as i128 };
                Ok((De::Int(sv, n as u8), 1 + n))
            }
        }
        3 => {
            let n = match s {
                1 => 2,
                2 => 4,
                4 => 16,
                _ => return Err(format!("UUID with size index {s}")),
            };
            let v = need(b, 1, n)?;
            let u = int_be(v);
            let full = if n == 16 { u } else { (u << 96) | BASE };
            Ok((De::Uuid(full, n as u8), 1 + n))
        }
        4 | 8 => {
            let (len, hl) = var(1)?;
            let v = need(b, hl, len)?.to_vec();
            Ok((if t == 4 { De::Text(v) } else { De::Url(v) }, hl + len))
        }
        5 => {
            let v = need(b, 1, 1)?;
            Ok((De::Bool(v[0] != 0), 2))
        }
        6 | 7 => {
            let (len, hl) = var(1)?;
            let body = need(b, hl, len)?;
            let mut items = Vec::new();
            let mut i = 0;
            while i < body.len() {
                let (e, used) = parse_de(&body[i..])?;
                items.push(e);
                i += used;
            }
            Ok((if t == 6 { De::Seq(items) } else { De::Alt(items) }, hl + len))
        }
        _ => {
            let n = fixed(s).or_else(|_| var(1).map(|(l, h)| l + h - 1))?;
            Ok((De::Unknown(t, need(b, 1, n)?.to_vec()), 1 + n))
        }
    }
}

/// A full record: a sequence of (attribute id, value) pairs.
pub fn parse_record(b: &[u8]) -> Result<Vec<(u16, De)>, String> {
    let (top, _) = parse_de(b)?;
    let items = match top {
        De::Seq(v) => v,
        other => return Err(format!("record is not a sequence: {other:?}")),
    };
    if items.len() % 2 != 0 {
        return Err("odd number of elements in the attribute list".into());
    }
    let mut out = Vec::new();
    for pair in items.chunks(2) {
        let id = pair[0].uint().ok_or("attribute id is not an unsigned integer")? as u16;
        out.push((id, pair[1].clone()));
    }
    Ok(out)
}

pub fn uuid_name(u: u128) -> String {
    match short(u) {
        Some(s) => {
            let n = match s {
                0x0001 => "SDP",
                0x0003 => "RFCOMM",
                0x0008 => "OBEX",
                0x000F => "BNEP",
                0x0017 => "AVCTP",
                0x0019 => "AVDTP",
                0x0100 => "L2CAP",
                0x1000 => "ServiceDiscoveryServer",
                0x1002 => "PublicBrowseRoot",
                0x1101 => "SerialPort",
                0x1105 => "OBEXObjectPush",
                0x1106 => "OBEXFileTransfer",
                0x1108 => "Headset",
                0x110A => "AudioSource",
                0x110B => "AudioSink",
                0x110C => "AVRemoteControlTarget",
                0x110D => "AdvancedAudioDistribution",
                0x110E => "AVRemoteControl",
                0x110F => "AVRemoteControlController",
                0x1112 => "HeadsetAudioGateway",
                0x1115 => "PANU",
                0x1116 => "NAP",
                0x1117 => "GN",
                0x111A => "Imaging",
                0x111B => "ImagingResponder",
                0x111E => "Handsfree",
                0x111F => "HandsfreeAudioGateway",
                0x1124 => "HID",
                0x112D => "SIMAccess",
                0x112E => "PhonebookAccessPCE",
                0x112F => "PhonebookAccessPSE",
                0x1130 => "PhonebookAccess",
                0x1132 => "MessageAccessServer",
                0x1133 => "MessageNotificationServer",
                0x1134 => "MessageAccessProfile",
                0x1200 => "PnPInformation",
                0x1203 => "GenericAudio",
                _ => "",
            };
            if n.is_empty() {
                format!("0x{s:04X}")
            } else {
                format!("0x{s:04X} {n}")
            }
        }
        None => {
            let h = format!("{u:032x}");
            let name = match h.as_str() {
                "00000000decafadedecadeafdecacafe" => " (Wireless iAP)",
                "020303021d19415f86f222a2106a0a77" => " (Wireless iAP v2)",
                "1ff31936572e4b36a2bfb2409b1aa6f4" => " (AAP Client)",
                "2d8d2466e14d451c88bc7301abea291a" => " (CarPlay, iPhone side, unconfirmed)",
                _ => "",
            };
            format!("{}-{}-{}-{}-{}{name}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
        }
    }
}

/// One element as compact text.
pub fn fmt_de(d: &De) -> String {
    match d {
        De::Nil => "nil".into(),
        De::Uint(v, n) => format!("uint{} 0x{:0w$X} ({v})", n * 8, v, w = (*n as usize) * 2),
        De::Int(v, n) => format!("int{} {v}", n * 8),
        De::Uuid(u, n) => format!("uuid{} {}", n * 8, uuid_name(*u)),
        De::Text(b) => format!("text {:?}", String::from_utf8_lossy(b).trim_end_matches('\0')),
        De::Url(b) => format!("url {:?}", String::from_utf8_lossy(b)),
        De::Bool(b) => format!("bool {b}"),
        De::Seq(v) => format!("seq[{}]", v.iter().map(fmt_de).collect::<Vec<_>>().join(", ")),
        De::Alt(v) => format!("alt[{}]", v.iter().map(fmt_de).collect::<Vec<_>>().join(", ")),
        De::Unknown(t, b) => format!("type{t} {}", hex(b)),
    }
}

pub fn attr_name(id: u16) -> &'static str {
    match id {
        0x0000 => "ServiceRecordHandle",
        0x0001 => "ServiceClassIDList",
        0x0002 => "ServiceRecordState",
        0x0003 => "ServiceID",
        0x0004 => "ProtocolDescriptorList",
        0x0005 => "BrowseGroupList",
        0x0006 => "LanguageBaseAttributeIDList",
        0x0007 => "ServiceInfoTimeToLive",
        0x0008 => "ServiceAvailability",
        0x0009 => "BluetoothProfileDescriptorList",
        0x000A => "DocumentationURL",
        0x000B => "ClientExecutableURL",
        0x000C => "IconURL",
        0x000D => "AdditionalProtocolDescriptorLists",
        0x0100 => "ServiceName",
        0x0101 => "ServiceDescription",
        0x0102 => "ProviderName",
        0x0200 => "GoepL2capPsm / VersionNumberList / DI SpecificationID",
        0x0201 => "ServiceDatabaseState / DI VendorID",
        0x0202 => "DI ProductID",
        0x0203 => "DI Version",
        0x0204 => "DI PrimaryRecord",
        0x0205 => "DI VendorIDSource",
        0x0301 => "Network (HFP AG) / ExternalNetwork",
        0x0311 => "SupportedFeatures (16-bit)",
        0x0314 => "SupportedRepositories (PBAP)",
        0x0315 => "MASInstanceID (MAP)",
        0x0316 => "SupportedMessageTypes (MAP)",
        0x0317 => "PbapSupportedFeatures / MapSupportedFeatures (32-bit)",
        _ => "",
    }
}

/// `L2CAP(psm 0x0019) > AVDTP(v0x0103)` for one protocol stack (a sequence of protocol entries).
pub fn fmt_stack(stack: &De) -> String {
    stack
        .items()
        .iter()
        .map(|p| {
            let it = p.items();
            let name = it.first().and_then(|u| u.uuid()).map(uuid_name).unwrap_or_else(|| "?".into());
            let params: Vec<String> = it[1.min(it.len())..]
                .iter()
                .map(|x| match x {
                    De::Uint(v, _) => format!("0x{v:04X}"),
                    other => fmt_de(other),
                })
                .collect();
            if params.is_empty() {
                name
            } else {
                format!("{name}({})", params.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join(" > ")
}

/// The interesting parts of one record.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub handle: Option<u32>,
    pub classes: Vec<u128>,
    pub name: Option<String>,
    pub rfcomm: Option<u8>,
    pub psm: Option<u16>,
    /// PSMs from AdditionalProtocolDescriptorLists, with whether OBEX rides on them.
    pub extra_psms: Vec<(u16, bool)>,
    pub goep_psm: Option<u16>,
    pub profiles: Vec<(u128, u16)>,
    pub features16: Option<u16>,
    pub features32: Option<u32>,
}

fn stack_ports(stack: &De) -> (Option<u16>, Option<u8>, bool) {
    let mut psm = None;
    let mut ch = None;
    let mut obex = false;
    for p in stack.items() {
        let it = p.items();
        let Some(u) = it.first().and_then(|x| x.uuid()).and_then(short) else { continue };
        match u {
            0x0100 => psm = it.get(1).and_then(|x| x.uint()).map(|v| v as u16),
            0x0003 => ch = it.get(1).and_then(|x| x.uint()).map(|v| v as u8),
            0x0008 => obex = true,
            _ => {}
        }
    }
    (psm, ch, obex)
}

pub fn summarize(rec: &[(u16, De)]) -> Summary {
    let mut s = Summary::default();
    for (id, v) in rec {
        match id {
            0x0000 => s.handle = v.uint().map(|x| x as u32),
            0x0001 => s.classes = v.items().iter().filter_map(|x| x.uuid()).collect(),
            0x0004 => {
                let (p, c, _) = stack_ports(v);
                s.psm = p;
                s.rfcomm = c;
            }
            0x000D => {
                for st in v.items() {
                    let (p, _, obex) = stack_ports(st);
                    if let Some(p) = p {
                        s.extra_psms.push((p, obex));
                    }
                }
            }
            0x0009 => {
                for p in v.items() {
                    let it = p.items();
                    if let (Some(u), Some(ver)) = (it.first().and_then(|x| x.uuid()), it.get(1).and_then(|x| x.uint())) {
                        s.profiles.push((u, ver as u16));
                    }
                }
            }
            0x0100 => s.name = v.text(),
            0x0200 => {
                if let De::Uint(x, 2) = v {
                    s.goep_psm = Some(*x as u16);
                }
            }
            0x0311 => s.features16 = v.uint().map(|x| x as u16),
            0x0317 => s.features32 = v.uint().map(|x| x as u32),
            _ => {}
        }
    }
    s
}

pub const HFP_AG_FEATURES: &[(u32, &str)] = &[
    (0, "3-way calling"),
    (1, "EC/NR"),
    (2, "voice recognition"),
    (3, "in-band ring"),
    (4, "voice tag"),
    (5, "wide band speech"),
    (6, "enhanced VR status"),
    (7, "VR text"),
    (8, "super wide band"),
];
pub const AVRCP_TG_FEATURES: &[(u32, &str)] = &[
    (0, "Cat1"),
    (1, "Cat2"),
    (2, "Cat3"),
    (3, "Cat4"),
    (4, "player application settings"),
    (5, "group navigation"),
    (6, "browsing"),
    (7, "multiple players"),
    (8, "cover art"),
];
pub const AVRCP_CT_FEATURES: &[(u32, &str)] = &[
    (0, "Cat1"),
    (1, "Cat2"),
    (2, "Cat3"),
    (3, "Cat4"),
    (6, "browsing"),
    (7, "cover art GetImageProperties"),
    (8, "cover art GetImage"),
    (9, "cover art GetLinkedThumbnail"),
];
pub const A2DP_SRC_FEATURES: &[(u32, &str)] = &[(0, "player"), (1, "microphone"), (2, "tuner"), (3, "mixer")];
pub const PBAP_FEATURES: &[(u32, &str)] = &[
    (0, "download"),
    (1, "browsing"),
    (2, "database identifier"),
    (3, "folder version counters"),
    (4, "vCard selecting"),
    (5, "enhanced missed calls"),
    (6, "X-BT-UCI vCard property"),
    (7, "X-BT-UID vCard property"),
    (8, "contact referencing"),
    (9, "default contact image format"),
];
pub const PBAP_REPOS: &[(u32, &str)] = &[(0, "local phonebook"), (1, "SIM card"), (2, "speed dial"), (3, "favorites")];
pub const MAP_FEATURES: &[(u32, &str)] = &[
    (0, "notification registration"),
    (1, "notification"),
    (2, "browsing"),
    (3, "uploading"),
    (4, "delete"),
    (5, "instance information"),
    (6, "extended event report 1.1"),
    (7, "event report 1.2"),
    (8, "message format 1.1"),
    (9, "messages-listing format 1.1"),
    (10, "persistent message handles"),
    (11, "database identifier"),
    (12, "folder version counter"),
    (13, "conversation version counters"),
    (14, "participant presence change"),
    (15, "participant chat state change"),
    (16, "PBAP contact cross reference"),
    (17, "notification filtering"),
    (18, "UTC offset timestamp format"),
    (19, "MapSupportedFeatures in CONNECT"),
    (20, "conversation listing"),
    (21, "owner status"),
    (22, "message forwarding"),
];
pub const MAP_MSG_TYPES: &[(u32, &str)] = &[(0, "EMAIL"), (1, "SMS_GSM"), (2, "SMS_CDMA"), (3, "MMS"), (4, "IM")];

/// Decoded meaning of an attribute value given the record's service classes.
pub fn decode_attr(id: u16, v: &De, classes: &[u128]) -> String {
    let has = |c: u16| classes.iter().any(|u| short(*u) == Some(c));
    match id {
        0x0001 => v.items().iter().filter_map(|x| x.uuid()).map(uuid_name).collect::<Vec<_>>().join(", "),
        0x0004 => fmt_stack(v),
        0x000D => v.items().iter().map(fmt_stack).collect::<Vec<_>>().join(" | "),
        0x0009 => v
            .items()
            .iter()
            .map(|p| {
                let it = p.items();
                let u = it.first().and_then(|x| x.uuid()).map(uuid_name).unwrap_or_default();
                let ver = it.get(1).and_then(|x| x.uint()).unwrap_or(0) as u16;
                format!("{u} v{}.{}", ver >> 8, ver & 0xFF)
            })
            .collect::<Vec<_>>()
            .join(", "),
        0x0100..=0x0102 => v.text().unwrap_or_else(|| fmt_de(v)),
        0x0311 => {
            let f = v.uint().unwrap_or(0) as u64;
            if has(0x111F) {
                format!("HFP AG: {}", bit_names(f, HFP_AG_FEATURES))
            } else if has(0x110C) {
                format!("AVRCP TG: {}", bit_names(f, AVRCP_TG_FEATURES))
            } else if has(0x110E) || has(0x110F) {
                format!("AVRCP CT: {}", bit_names(f, AVRCP_CT_FEATURES))
            } else if has(0x110A) {
                format!("A2DP source: {}", bit_names(f, A2DP_SRC_FEATURES))
            } else {
                fmt_de(v)
            }
        }
        0x0314 => format!("PBAP repositories: {}", bit_names(v.uint().unwrap_or(0) as u64, PBAP_REPOS)),
        0x0315 => format!("MAS instance {}", v.uint().unwrap_or(0)),
        0x0316 => format!("message types: {}", bit_names(v.uint().unwrap_or(0) as u64, MAP_MSG_TYPES)),
        0x0317 => {
            let f = v.uint().unwrap_or(0) as u64;
            if has(0x112F) {
                format!("PBAP features: {}", bit_names(f, PBAP_FEATURES))
            } else if has(0x1132) || has(0x1133) {
                format!("MAP features: {}", bit_names(f, MAP_FEATURES))
            } else {
                fmt_de(v)
            }
        }
        0x0200 if has(0x1200) => format!("DI specification 0x{:04X}", v.uint().unwrap_or(0)),
        0x0201 if has(0x1200) => format!("DI vendor 0x{:04X}", v.uint().unwrap_or(0)),
        0x0202 if has(0x1200) => format!("DI product 0x{:04X}", v.uint().unwrap_or(0)),
        0x0203 if has(0x1200) => format!("DI version 0x{:04X}", v.uint().unwrap_or(0)),
        0x0205 if has(0x1200) => format!("DI vendor source {} (1 SIG, 2 USB-IF)", v.uint().unwrap_or(0)),
        0x0200 => format!("GOEP L2CAP PSM 0x{:04X} (not usable from Windows user mode)", v.uint().unwrap_or(0)),
        _ => fmt_de(v),
    }
}

/// Multi-line dump of a record.
pub fn describe_record(rec: &[(u16, De)]) -> Vec<String> {
    let classes = summarize(rec).classes;
    rec.iter()
        .map(|(id, v)| {
            let n = attr_name(*id);
            format!("  0x{id:04X} {n:<34} {}", decode_attr(*id, v, &classes))
        })
        .collect()
}

pub fn summary_line(s: &Summary) -> String {
    let classes: Vec<String> = s.classes.iter().map(|u| uuid_name(*u)).collect();
    let mut parts = vec![format!("[{}]", classes.join(", "))];
    if let Some(n) = &s.name {
        parts.push(format!("name {n:?}"));
    }
    if let Some(c) = s.rfcomm {
        parts.push(format!("RFCOMM {c}"));
    }
    if let Some(p) = s.psm {
        parts.push(format!("PSM 0x{p:04X}"));
    }
    for (p, obex) in &s.extra_psms {
        parts.push(format!("extra PSM 0x{p:04X}{}", if *obex { " (OBEX)" } else { "" }));
    }
    if let Some(p) = s.goep_psm {
        parts.push(format!("GOEP PSM 0x{p:04X}"));
    }
    for (u, v) in &s.profiles {
        parts.push(format!("profile {} v{}.{}", uuid_name(*u), v >> 8, v & 0xFF));
    }
    parts.join(", ")
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use crate::util::{Fail, R};
    use windows::core::{GUID, PWSTR};
    use windows::Win32::Devices::Bluetooth::NS_BTH;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Networking::WinSock::{
        WSACleanup, WSAGetLastError, WSALookupServiceBeginW, WSALookupServiceEnd, WSALookupServiceNextW, WSAStartup,
        LUP_FLUSHCACHE, LUP_RETURN_ADDR, LUP_RETURN_BLOB, LUP_RETURN_NAME, LUP_RETURN_TYPE, WSADATA, WSAQUERYSETW,
    };

    /// One record from a live query: service instance name and raw record bytes.
    pub struct LiveRecord {
        pub name: String,
        pub blob: Vec<u8>,
    }

    /// Live SDP search for `class` on the phone (`LUP_FLUSHCACHE` when `flush`).
    pub fn wsa_query(addr: u64, class: u128, flush: bool) -> R<Vec<LiveRecord>> {
        unsafe {
            let mut wsa = WSADATA::default();
            let rc = WSAStartup(0x0202, &mut wsa);
            if rc != 0 {
                return Err(Fail::wsa("WSAStartup", rc));
            }
            let r = query(addr, class, flush);
            WSACleanup();
            r
        }
    }

    unsafe fn query(addr: u64, class: u128, flush: bool) -> R<Vec<LiveRecord>> {
        let ctx = format!("({})", bluetooth::addr::format_bt_address(addr));
        let mut ctxw: Vec<u16> = ctx.encode_utf16().chain(std::iter::once(0)).collect();
        let mut guid = GUID::from_u128(class);
        let q = WSAQUERYSETW {
            dwSize: std::mem::size_of::<WSAQUERYSETW>() as u32,
            lpServiceClassId: &mut guid,
            dwNameSpace: NS_BTH,
            lpszContext: PWSTR(ctxw.as_mut_ptr()),
            ..Default::default()
        };
        let mut flags = LUP_RETURN_BLOB | LUP_RETURN_NAME | LUP_RETURN_TYPE | LUP_RETURN_ADDR;
        if flush {
            flags |= LUP_FLUSHCACHE;
        }
        let mut h = HANDLE::default();
        if WSALookupServiceBeginW(&q, flags, &mut h) != 0 {
            return Err(Fail::wsa("WSALookupServiceBeginW", WSAGetLastError().0));
        }
        let mut out = Vec::new();
        let mut buf = vec![0u64; 64 * 1024 / 8];
        loop {
            let mut len = (buf.len() * 8) as u32;
            let res = buf.as_mut_ptr() as *mut WSAQUERYSETW;
            if WSALookupServiceNextW(h, flags, &mut len, Some(res)) != 0 {
                let e = WSAGetLastError().0;
                if e == 10014 && len as usize > buf.len() * 8 {
                    buf = vec![0u64; len as usize / 8 + 1];
                    continue;
                }
                if e == 10110 || (e == 10108 && !out.is_empty()) {
                    break;
                }
                let _ = WSALookupServiceEnd(h);
                return Err(Fail::wsa("WSALookupServiceNextW", e));
            }
            let r = &*res;
            let name = if r.lpszServiceInstanceName.is_null() { String::new() } else { r.lpszServiceInstanceName.to_string().unwrap_or_default() };
            let blob = if r.lpBlob.is_null() || (*r.lpBlob).pBlobData.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts((*r.lpBlob).pBlobData, (*r.lpBlob).cbSize as usize).to_vec()
            };
            out.push(LiveRecord { name, blob });
        }
        let _ = WSALookupServiceEnd(h);
        Ok(out)
    }

    /// Cross-check with Windows' own parser: how many attributes `BluetoothSdpEnumAttributes`
    /// walks in the record.
    pub fn win_enum_count(blob: &[u8]) -> R<usize> {
        unsafe extern "system" fn cb(_id: u32, _v: *const u8, _n: u32, p: *const core::ffi::c_void) -> windows_core::BOOL {
            let c = p as *mut usize;
            *c += 1;
            windows_core::BOOL(1)
        }
        let mut n: usize = 0;
        unsafe {
            windows::Win32::Devices::Bluetooth::BluetoothSdpEnumAttributes(blob, Some(cb), &mut n as *mut usize as *const _)
                .map_err(|e| Fail::hr_ctx("BluetoothSdpEnumAttributes", &e))?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MAP MAS record like the 2025 iPhone 14 Pro sdptool dump: RFCOMM 2, MAP v1.4.
    fn mas_record() -> Vec<u8> {
        let mut r = vec![];
        // attr 0x0001 class list: seq{uuid16 0x1132}
        r.extend([0x09, 0x00, 0x01, 0x35, 0x03, 0x19, 0x11, 0x32]);
        // attr 0x0004: seq{seq{uuid L2CAP}, seq{uuid RFCOMM, uint8 2}, seq{uuid OBEX}}
        r.extend([0x09, 0x00, 0x04, 0x35, 0x11, 0x35, 0x03, 0x19, 0x01, 0x00, 0x35, 0x05, 0x19, 0x00, 0x03, 0x08, 0x02, 0x35, 0x03, 0x19, 0x00, 0x08]);
        // attr 0x0009: seq{seq{uuid 0x1134, uint16 0x0104}}
        r.extend([0x09, 0x00, 0x09, 0x35, 0x08, 0x35, 0x06, 0x19, 0x11, 0x34, 0x09, 0x01, 0x04]);
        // attr 0x0100: text "MAP MAS-iOS"
        r.extend([0x09, 0x01, 0x00, 0x25, 0x0B]);
        r.extend(b"MAP MAS-iOS");
        // attr 0x0315 uint8 0, 0x0316 uint8 0x02, 0x0317 uint32 0x0000000F
        r.extend([0x09, 0x03, 0x15, 0x08, 0x00, 0x09, 0x03, 0x16, 0x08, 0x02, 0x09, 0x03, 0x17, 0x0A, 0x00, 0x00, 0x00, 0x0F]);
        let mut out = vec![0x35, r.len() as u8];
        out.extend(r);
        out
    }

    #[test]
    fn parses_elements() {
        assert_eq!(parse_de(&[0x08, 0x05]).unwrap(), (De::Uint(5, 1), 2));
        assert_eq!(parse_de(&[0x09, 0x01, 0x04]).unwrap(), (De::Uint(0x0104, 2), 3));
        assert_eq!(parse_de(&[0x10, 0xFF]).unwrap(), (De::Int(-1, 1), 2));
        assert_eq!(parse_de(&[0x19, 0x11, 0x1F]).unwrap(), (De::Uuid(uuid_from16(0x111F), 2), 3));
        assert_eq!(parse_de(&[0x25, 0x02, b'h', b'i']).unwrap(), (De::Text(b"hi".to_vec()), 4));
        assert_eq!(parse_de(&[0x28, 0x01]).unwrap(), (De::Bool(true), 2));
        assert_eq!(parse_de(&[0x00]).unwrap(), (De::Nil, 1));
        assert!(parse_de(&[0x25, 0x05, b'h']).is_err());
        let u128v = [0x1C, 0x00, 0x00, 0x00, 0x00, 0xDE, 0xCA, 0xFA, 0xDE, 0xDE, 0xCA, 0xDE, 0xAF, 0xDE, 0xCA, 0xCA, 0xFE];
        let (d, n) = parse_de(&u128v).unwrap();
        assert_eq!(n, 17);
        assert!(fmt_de(&d).contains("Wireless iAP"));
    }

    #[test]
    fn parses_record() {
        let rec = parse_record(&mas_record()).unwrap();
        assert_eq!(rec.len(), 7);
        let s = summarize(&rec);
        assert_eq!(s.rfcomm, Some(2));
        assert_eq!(s.classes, vec![uuid_from16(0x1132)]);
        assert_eq!(s.profiles, vec![(uuid_from16(0x1134), 0x0104)]);
        assert_eq!(s.name.as_deref(), Some("MAP MAS-iOS"));
        assert_eq!(s.features32, Some(0x0F));
        let lines = describe_record(&rec).join("\n");
        assert!(lines.contains("RFCOMM(0x0002)"));
        assert!(lines.contains("message types: SMS_GSM"));
        assert!(lines.contains("MAP features: notification registration, notification, browsing, uploading"));
        assert!(summary_line(&s).contains("RFCOMM 2"));
    }

    #[test]
    fn avrcp_additional_stacks() {
        // 0x000D: seq{ seq{ seq{L2CAP, 0x001B}, seq{AVCTP, 0x0104} }, seq{ seq{L2CAP, 0x1005}, seq{OBEX} } }
        fn seq(body: &[u8]) -> Vec<u8> {
            let mut v = vec![0x35, body.len() as u8];
            v.extend_from_slice(body);
            v
        }
        let s1 = seq(&[seq(&[0x19, 0x01, 0x00, 0x09, 0x00, 0x1B]), seq(&[0x19, 0x00, 0x17, 0x09, 0x01, 0x04])].concat());
        let s2 = seq(&[seq(&[0x19, 0x01, 0x00, 0x09, 0x10, 0x05]), seq(&[0x19, 0x00, 0x08])].concat());
        let b = seq(&[s1, s2].concat());
        let (d, used) = parse_de(&b).unwrap();
        assert_eq!(used, b.len());
        let rec = vec![(0x0001u16, De::Seq(vec![De::Uuid(uuid_from16(0x110C), 2)])), (0x000Du16, d)];
        let s = summarize(&rec);
        assert_eq!(s.extra_psms, vec![(0x001B, false), (0x1005, true)]);
        let f = decode_attr(0x0311, &De::Uint(0x01C3, 2), &s.classes);
        assert!(f.contains("browsing") && f.contains("cover art"), "{f}");
    }

    #[test]
    fn short_uuids() {
        assert_eq!(short(uuid_from16(0x112F)), Some(0x112F));
        assert!(uuid_name(uuid_from16(0x112F)).contains("PhonebookAccessPSE"));
    }
}
