//! The screen-sharing media stream that opens `dtuhidd`'s HID gate. iOS drops synthetic HID
//! events unless a `com.apple.coredevice.displayservice` media stream is running (the same
//! session Device Hub shows as "screen sharing"). The stream is started as Device Hub starts it,
//! audio first and then video on one session id; its RTP is read and dropped, and a receiver
//! report goes back every [`KEEPALIVE`] because the device ends a stream without RTCP after 20 s.
//!
//! Offer layout from jkcoxson/idevice (`display_stream/negotiation.rs`, MIT), itself captured
//! from Device Hub.

use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::{write::ZlibEncoder, Compression};
use idevice::xpc::{Dictionary, XPCObject};

pub const SERVICE: &str = "com.apple.coredevice.displayservice";
pub const FEATURE_START: &str = "com.apple.coredevice.feature.startmediastream";
pub const FEATURE_STOP: &str = "com.apple.coredevice.feature.stopmediastream";
pub const ACTION_STOP: &str = "com.apple.coredevice.action.mediastreamstop";
const CORE_SERVICE_VERSION: &str = "629.3";
/// What we, the controller, support; Device Hub sends 140. The device's own mask breaks the offer.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
pub const AUDIO_SENDER_PORT: u16 = 50000;
pub const VIDEO_SENDER_PORT: u16 = 50001;
/// Receiver reports keep the stream up (the device's RTCP timeout is 20 s).
pub const KEEPALIVE: Duration = Duration::from_secs(2);

pub const MODE_SCREEN: i64 = 5;
pub const MODE_AUDIO: i64 = 6;
const HEVC_FLS: &str = "FLS;MS:-1;LF:-1;LTR;CABAC;POS:0;EOD:1;HTS:2;RR:3;AR:16/9,5/8;XR:16/9,5/8;";

/// Minimal protobuf writer: varints and length-delimited fields.
#[derive(Default)]
struct Pb(Vec<u8>);

impl Pb {
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn uint(&mut self, field: u64, v: u64) {
        self.varint(field << 3);
        self.varint(v);
    }
    fn bytes(&mut self, field: u64, b: &[u8]) {
        self.varint((field << 3) | 2);
        self.varint(b.len() as u64);
        self.0.extend_from_slice(b);
    }
    fn msg(&mut self, field: u64, f: impl FnOnce(&mut Pb)) {
        let mut inner = Pb::default();
        f(&mut inner);
        self.bytes(field, &inner.0);
    }
}

/// `VCCallInfoBlob` for this endpoint; the values are a captured Device Hub offer's.
fn call_info() -> Vec<u8> {
    let mut e = Pb::default();
    e.uint(1, 0);
    e.uint(2, 1);
    e.bytes(3, b"Mac17,7");
    e.bytes(4, b"2205.3.1");
    e.bytes(5, b"25F71");
    e.0
}

fn blob_tail(e: &mut Pb, ntp: u64) {
    let param = |e: &mut Pb, id: u64, value: u64, flags: Option<u64>| {
        e.msg(9, |m| {
            m.uint(1, id);
            m.uint(2, value);
            if let Some(f) = flags {
                m.uint(3, f);
            }
        })
    };
    e.bytes(6, b"Viceroy 1.7.0");
    e.uint(8, 0);
    param(e, 0, 20_000_000, Some(0x18000));
    param(e, 4074, 0, Some(0x4000));
    param(e, 0, 60_000_000, Some(0x40000));
    param(e, 0, 40_000_000, Some(0x3000));
    param(e, 16, 4100, None);
    param(e, 0, 6_000_000, Some(0x20000));
    param(e, 4, 6500, None);
    param(e, 0, 100_000_000, Some(0x100000));
    param(e, 1, 299, None);
    param(e, 0, 75_000_000, Some(0x80000));
    e.uint(13, ntp);
    e.uint(14, 2);
    e.uint(16, 0);
    e.uint(18, 1);
}

pub fn video_blob(ssrc: u32, ntp: u64) -> Vec<u8> {
    fn format(c: &mut Pb, variant: u64) {
        c.msg(2, |m| {
            m.uint(1, 1);
            m.uint(2, variant);
            m.uint(3, 0xc3c3);
            m.uint(4, 0);
        });
    }
    let mut e = Pb::default();
    e.uint(1, 1);
    e.uint(2, 1);
    e.msg(5, |m| {
        m.uint(1, ssrc as u64);
        m.uint(2, 0);
        m.msg(3, |c| {
            c.uint(1, 123);
            format(c, 1);
            format(c, 2);
            format(c, 1);
            format(c, 2);
            c.bytes(3, b"FLS;SW:1;");
            c.uint(4, 1);
        });
        m.msg(3, |c| {
            c.uint(1, 100);
            format(c, 1);
            format(c, 2);
            c.bytes(3, HEVC_FLS.as_bytes());
            c.uint(4, 14);
        });
        m.uint(7, 1);
        m.uint(8, 63);
        m.uint(12, 1);
    });
    blob_tail(&mut e, ntp);
    e.0
}

pub fn audio_blob(session: u32, ntp: u64) -> Vec<u8> {
    let mut e = Pb::default();
    e.uint(1, 1);
    e.uint(2, 1);
    e.msg(3, |m| {
        m.uint(1, session as u64);
        m.uint(2, 0);
        m.uint(3, 0);
        m.uint(4, 24_191);
        m.uint(5, 0);
        m.uint(6, 0);
    });
    blob_tail(&mut e, ntp);
    e.0
}

/// The `negotiatorOffer`: a binary plist around the zlib'd blob.
pub fn offer(call_id: &str, blob: &[u8], mode: i64) -> std::io::Result<Vec<u8>> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(blob)?;
    let mut d = plist::Dictionary::new();
    d.insert("avcMediaStreamOptionCallID".into(), plist::Value::String(call_id.into()));
    d.insert("avcMediaStreamNegotiatorMediaBlob".into(), plist::Value::Data(z.finish()?));
    d.insert("avcMediaStreamNegotiatorMode".into(), plist::Value::Integer(mode.into()));
    d.insert("avcMediaStreamOptionRemoteEndpointInfo".into(), plist::Value::Data(call_info()));
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &plist::Value::Dictionary(d)).map_err(std::io::Error::other)?;
    Ok(out)
}

fn codable(tag: &str, v: XPCObject) -> XPCObject {
    let mut d = Dictionary::new();
    d.insert(tag.into(), v);
    XPCObject::Dictionary(d)
}

pub struct Endpoints<'a> {
    pub receiver_ip: &'a str,
    pub receiver_port: u16,
    pub sender_ip: &'a str,
    pub sender_port: u16,
}

/// `MediaStreamStartParameters`. `display` is `Some` for video only.
pub fn start_parameters(kind: &str, ends: &Endpoints, offer: Vec<u8>, session: uuid::Uuid, display: Option<i64>) -> Dictionary {
    let mut options = Dictionary::new();
    options.insert("AVCMediaStreamNegotiatorTransportProtocolType".into(), codable("int", XPCObject::Int64(2)));
    options.insert("AVCMediaStreamNegotiatorAccessNetworkType".into(), codable("int", XPCObject::Int64(1)));
    options.insert("avcMediaStreamOptionClientSessionID".into(), codable("uuid", XPCObject::Uuid(session)));
    if let Some(id) = display {
        options.insert("CoreDeviceVideoDisplayMode".into(), codable("string", XPCObject::String("DisplayByID".into())));
        options.insert("VideoStreamForDisplayID".into(), codable("int", XPCObject::Int64(id)));
    }
    let mut p = Dictionary::new();
    p.insert("receiverIP".into(), XPCObject::String(ends.receiver_ip.into()));
    p.insert("receiverPort".into(), XPCObject::UInt64(ends.receiver_port as u64));
    p.insert("senderIP".into(), XPCObject::String(ends.sender_ip.into()));
    p.insert("senderPort".into(), XPCObject::UInt64(ends.sender_port as u64));
    p.insert("timeout".into(), XPCObject::UInt64(3600));
    p.insert("type".into(), XPCObject::String(kind.into()));
    p.insert("direction".into(), XPCObject::String("output".into()));
    p.insert("negotiatorOffer".into(), XPCObject::Data(offer));
    p.insert("clientSupportedFeatures".into(), XPCObject::UInt64(CLIENT_SUPPORTED_FEATURES));
    p.insert("options".into(), XPCObject::Dictionary(options));
    p
}

fn version(v: &str) -> XPCObject {
    let parts: Vec<XPCObject> = v.split('.').filter_map(|p| p.parse().ok()).map(XPCObject::UInt64).collect();
    let mut d = Dictionary::new();
    d.insert("originalComponentsCount".into(), XPCObject::Int64(parts.len() as i64));
    d.insert("components".into(), XPCObject::Array(parts));
    d.insert("stringValue".into(), XPCObject::String(v.into()));
    XPCObject::Dictionary(d)
}

/// A CoreDevice feature invocation; `action` switches to protocol version 2.
pub fn invocation(feature: &str, input: Dictionary, action: Option<&str>) -> Dictionary {
    let mut r = Dictionary::new();
    r.insert("CoreDevice.CoreDeviceDDIProtocolVersion".into(), XPCObject::Int64(if action.is_some() { 2 } else { 0 }));
    r.insert("CoreDevice.action".into(), XPCObject::Dictionary(Dictionary::new()));
    r.insert("CoreDevice.coreDeviceVersion".into(), version(CORE_SERVICE_VERSION));
    r.insert("CoreDevice.deviceIdentifier".into(), XPCObject::String(uuid::Uuid::new_v4().to_string()));
    r.insert("CoreDevice.featureIdentifier".into(), XPCObject::String(feature.into()));
    r.insert("CoreDevice.input".into(), XPCObject::Dictionary(input));
    r.insert("CoreDevice.invocationIdentifier".into(), XPCObject::String(uuid::Uuid::new_v4().to_string()));
    if let Some(a) = action {
        r.insert("CoreDevice.actionIdentifier".into(), XPCObject::String(a.into()));
    }
    r
}

pub fn ntp_now() -> u64 {
    const UNIX_TO_NTP: u64 = 2_208_988_800;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    ((now.as_secs() + UNIX_TO_NTP) << 32) | (((now.subsec_nanos() as u64) << 32) / 1_000_000_000)
}

/// What the receiver has seen of one stream, for its reports.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    /// The device's SSRC, from RTP or a sender report.
    pub ssrc: Option<u32>,
    pub highest_seq: u32,
    /// Where RTCP goes: the port the device's RTCP came from, else its RTP port.
    pub rtcp_port: Option<u16>,
    rtcp_from_rtcp: bool,
}

const PT_SR: u8 = 200;
const PT_RR: u8 = 201;
const PT_SDES: u8 = 202;

pub fn is_rtcp(b: &[u8]) -> bool {
    b.len() >= 8 && (200..=206).contains(&b[1])
}

impl Seen {
    pub fn datagram(&mut self, from_port: u16, b: &[u8]) {
        if b.len() < 12 && !is_rtcp(b) {
            return;
        }
        if is_rtcp(b) {
            if b[1] == PT_SR {
                self.ssrc = Some(u32::from_be_bytes([b[4], b[5], b[6], b[7]]));
            }
            self.rtcp_port = Some(from_port);
            self.rtcp_from_rtcp = true;
            return;
        }
        if b[0] >> 6 != 2 {
            return;
        }
        let seq = u16::from_be_bytes([b[2], b[3]]) as u32;
        self.ssrc = Some(u32::from_be_bytes([b[8], b[9], b[10], b[11]]));
        // extended with a cycle count on wrap
        let cycles = self.highest_seq & !0xFFFF;
        let last = self.highest_seq & 0xFFFF;
        self.highest_seq = if seq < last && last - seq > 0x8000 { cycles + 0x1_0000 + seq } else { cycles | seq.max(last) };
        if !self.rtcp_from_rtcp {
            self.rtcp_port = Some(from_port);
        }
    }
}

/// Compound RTCP: a receiver report for the device's stream plus SDES CNAME.
pub fn receiver_report(our_ssrc: u32, seen: &Seen) -> Option<Vec<u8>> {
    let source = seen.ssrc?;
    let mut out = vec![0x81, PT_RR, 0, 7];
    out.extend_from_slice(&our_ssrc.to_be_bytes());
    out.extend_from_slice(&source.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]); // fraction lost + cumulative lost
    out.extend_from_slice(&seen.highest_seq.to_be_bytes());
    out.extend_from_slice(&[0; 12]); // jitter, LSR, DLSR
    let cname = b"tetherly";
    let start = out.len();
    out.extend_from_slice(&[0x81, PT_SDES, 0, 0]);
    out.extend_from_slice(&our_ssrc.to_be_bytes());
    out.push(1);
    out.push(cname.len() as u8);
    out.extend_from_slice(cname);
    out.push(0);
    while (out.len() - start) % 4 != 0 {
        out.push(0);
    }
    let words = ((out.len() - start) / 4 - 1) as u16;
    out[start + 2..start + 4].copy_from_slice(&words.to_be_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_varints_and_fields() {
        let mut e = Pb::default();
        e.uint(1, 300);
        e.bytes(3, b"ab");
        e.msg(5, |m| m.uint(1, 1));
        assert_eq!(e.0, vec![0x08, 0xAC, 0x02, 0x1A, 2, b'a', b'b', 0x2A, 2, 0x08, 1]);
    }

    #[test]
    fn offers_round_trip_through_plist_and_zlib() {
        use std::io::Read;
        let blob = video_blob(0x1234_5678, 42);
        let raw = offer("CALL", &blob, MODE_SCREEN).unwrap();
        let v: plist::Value = plist::from_bytes(&raw).unwrap();
        let d = v.as_dictionary().unwrap();
        assert_eq!(d.get("avcMediaStreamOptionCallID").and_then(|v| v.as_string()), Some("CALL"));
        assert_eq!(d.get("avcMediaStreamNegotiatorMode").and_then(|v| v.as_signed_integer()), Some(5));
        let z = d.get("avcMediaStreamNegotiatorMediaBlob").and_then(|v| v.as_data()).unwrap();
        let mut back = Vec::new();
        flate2::read::ZlibDecoder::new(z).read_to_end(&mut back).unwrap();
        assert_eq!(back, blob);
        // field 1 = 1, field 2 = 1, then the stream group (field 5) led by the SSRC
        assert_eq!(&blob[..6], &[0x08, 1, 0x10, 1, 0x2A, blob[5]]);
        // ends with field 18 = 1 (tag 144 as a two-byte varint)
        assert_eq!(&blob[blob.len() - 3..], &[0x90, 0x01, 0x01]);
        let audio = audio_blob(7, 42);
        assert!(offer("A", &audio, MODE_AUDIO).is_ok());
        assert_eq!(&audio[4..6], &[0x1A, audio[5]]);
    }

    #[test]
    fn start_parameters_carry_display_only_for_video() {
        let ends = Endpoints { receiver_ip: "fd00::1", receiver_port: 1234, sender_ip: "fd00::2", sender_port: VIDEO_SENDER_PORT };
        let s = uuid::Uuid::nil();
        let v = start_parameters("video", &ends, vec![1], s, Some(1));
        let XPCObject::Dictionary(o) = &v["options"] else { panic!() };
        assert!(o.contains_key("VideoStreamForDisplayID"));
        assert_eq!(v["receiverPort"], XPCObject::UInt64(1234));
        assert_eq!(v["clientSupportedFeatures"], XPCObject::UInt64(140));
        let a = start_parameters("audio", &ends, vec![1], s, None);
        let XPCObject::Dictionary(o) = &a["options"] else { panic!() };
        assert!(!o.contains_key("VideoStreamForDisplayID"));
        assert_eq!(a["type"], XPCObject::String("audio".into()));
    }

    #[test]
    fn invocation_envelope() {
        let r = invocation(FEATURE_STOP, Dictionary::new(), Some(ACTION_STOP));
        assert_eq!(r["CoreDevice.CoreDeviceDDIProtocolVersion"], XPCObject::Int64(2));
        assert_eq!(r["CoreDevice.actionIdentifier"], XPCObject::String(ACTION_STOP.into()));
        let XPCObject::Dictionary(v) = &r["CoreDevice.coreDeviceVersion"] else { panic!() };
        assert_eq!(v["components"], XPCObject::Array(vec![XPCObject::UInt64(629), XPCObject::UInt64(3)]));
        let r = invocation(FEATURE_START, Dictionary::new(), None);
        assert_eq!(r["CoreDevice.CoreDeviceDDIProtocolVersion"], XPCObject::Int64(0));
        assert!(!r.contains_key("CoreDevice.actionIdentifier"));
    }

    fn rtp(seq: u16, ssrc: u32) -> Vec<u8> {
        let mut b = vec![0x80, 100];
        b.extend_from_slice(&seq.to_be_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&ssrc.to_be_bytes());
        b.extend_from_slice(&[0xAA; 20]);
        b
    }

    #[test]
    fn receiver_tracks_ssrc_sequence_and_rtcp_port() {
        let mut s = Seen::default();
        assert_eq!(receiver_report(1, &s), None, "nothing to report on before the first packet");
        s.datagram(50001, &rtp(65534, 0xABCD));
        s.datagram(50001, &rtp(65535, 0xABCD));
        s.datagram(50001, &rtp(2, 0xABCD));
        assert_eq!(s.highest_seq, 0x1_0002, "wrap counts a cycle");
        assert_eq!(s.rtcp_port, Some(50001));
        let mut sr = vec![0x80, PT_SR, 0, 6];
        sr.extend_from_slice(&0xABCDu32.to_be_bytes());
        sr.extend_from_slice(&[0; 20]);
        s.datagram(50002, &sr);
        s.datagram(50001, &rtp(3, 0xABCD));
        assert_eq!(s.rtcp_port, Some(50002), "a port that sent RTCP wins");
    }

    #[test]
    fn receiver_report_layout() {
        let mut s = Seen::default();
        s.datagram(50001, &rtp(9, 0x0102_0304));
        let r = receiver_report(0x1111_2222, &s).unwrap();
        assert_eq!(&r[..4], &[0x81, 201, 0, 7]);
        assert_eq!(&r[8..12], &[1, 2, 3, 4]);
        assert_eq!(&r[16..20], &9u32.to_be_bytes());
        // SDES chunk follows, 32-bit aligned, with its length patched
        assert_eq!(r[32], 0x81);
        assert_eq!(r[33], 202);
        assert_eq!(r.len() % 4, 0);
        let words = u16::from_be_bytes([r[34], r[35]]) as usize;
        assert_eq!((words + 1) * 4, r.len() - 32);
    }
}
