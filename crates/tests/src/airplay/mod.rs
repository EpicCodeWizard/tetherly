//! AirPlay test helpers: a fake phone (RTSP client, FairPlay from recorded vectors, the
//! sender's key schedule and packet framing), recorded data and a capturing video sink.
//! Everything talks to 127.0.0.1 only.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airplay_windows::protocol::mirror::{CodecConfig, StreamFormat};
use airplay_windows::protocol::rtsp::{self, ParsedResponse, Request};
use airplay_windows::protocol::plistv;
use airplay_windows::server::{Config, FrameInfo, Ports, VideoSink};

pub const BPLIST: &str = "application/x-apple-binary-plist";

pub fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data").join(name)
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
}

/// keymsg, ekey, AES key.
pub type FairPlayVector = (Vec<u8>, Vec<u8>, [u8; 16]);

/// Recorded from real devices.
pub fn fairplay_vectors() -> Vec<FairPlayVector> {
    let text = std::fs::read_to_string(data("airplay/fairplay_vectors.txt")).unwrap();
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            (unhex(p[0]), unhex(p[1]), unhex(p[2]).try_into().unwrap())
        })
        .collect()
}

/// Session key, streamConnectionID, key, iv.
pub type StreamKeyVector = ([u8; 16], u64, [u8; 16], [u8; 16]);

/// Computed with Python's hashlib.
pub fn stream_key_vectors() -> Vec<StreamKeyVector> {
    let text = std::fs::read_to_string(data("airplay/stream_key_vectors.txt")).unwrap();
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            (unhex(p[0]).try_into().unwrap(), p[1].parse().unwrap(), unhex(p[2]).try_into().unwrap(), unhex(p[3]).try_into().unwrap())
        })
        .collect()
}

/// A loopback config: no advertising, OS-chosen ports.
pub fn loopback_config() -> Config {
    Config {
        name: "Loopback.test".into(),
        bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise: false,
        ports: Ports { rtsp: 0, data: 0, timing: 0, audio: 0 },
        ..Config::default()
    }
}

pub struct Rtsp {
    pub sock: TcpStream,
    buf: Vec<u8>,
    pub cseq: u32,
}

impl Rtsp {
    pub fn connect(port: u16) -> Rtsp {
        let sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        Rtsp { sock, buf: Vec::new(), cseq: 0 }
    }

    pub fn send(&mut self, method: &str, uri: &str, ctype: &str, body: Vec<u8>, with_cseq: bool) -> Option<ParsedResponse> {
        self.cseq += 1;
        let mut headers = vec![("User-Agent".to_string(), "AirPlay/960.13.1".to_string())];
        if with_cseq {
            headers.push(("CSeq".into(), self.cseq.to_string()));
        }
        if !ctype.is_empty() {
            headers.push(("Content-Type".into(), ctype.into()));
        }
        let req = Request { method: method.into(), uri: uri.into(), proto: "RTSP/1.0".into(), headers, body };
        self.sock.write_all(&req.encode()).ok()?;
        rtsp::read_response(&mut self.sock, &mut self.buf).ok().flatten()
    }

    pub fn call(&mut self, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> ParsedResponse {
        let r = self.send(method, uri, ctype, body, true).expect("server closed");
        assert_eq!(r.header("CSeq"), Some(self.cseq.to_string().as_str()), "{method} {uri}");
        r
    }

    pub fn plist(&mut self, method: &str, uri: &str, d: plist::Dictionary) -> plist::Dictionary {
        let r = self.call(method, uri, BPLIST, plistv::dict_binary(d));
        assert_eq!(r.status, 200, "{method} {uri}");
        plistv::parse_dict(&r.body).unwrap()
    }
}

/// What a capturing sink saw.
#[derive(Default, Debug, Clone)]
pub struct Captured {
    pub codecs: Vec<(CodecConfig, StreamFormat)>,
    pub frames: Vec<(Vec<u8>, FrameInfo)>,
    pub paused: Vec<bool>,
    /// Decoded audio and the gain it came with.
    pub audio: Vec<(Vec<i16>, f32)>,
    pub flushes: u32,
}

pub struct CaptureSink(pub Arc<Mutex<Captured>>);

impl VideoSink for CaptureSink {
    fn codec(&mut self, cfg: &CodecConfig, fmt: StreamFormat) -> Result<(), String> {
        self.0.lock().unwrap().codecs.push((cfg.clone(), fmt));
        Ok(())
    }
    fn frame(&mut self, annexb: &[u8], _starts: &[u32], info: &FrameInfo) {
        self.0.lock().unwrap().frames.push((annexb.to_vec(), *info));
    }
    fn paused(&mut self, p: bool) {
        self.0.lock().unwrap().paused.push(p);
    }
}

/// NAL units of an Annex B stream (start codes removed).
pub fn split_nals(es: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= es.len() {
        if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(es.len(), |&n| n - 3);
        while e > s && es[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&es[s..e]);
        }
    }
    out
}

/// A recorded stream as the phone would send it: parameter sets for the codec packet, then
/// one access unit per AUD, AUD and parameter sets left out.
pub struct PhoneStream {
    pub params: Vec<Vec<u8>>,
    pub access_units: Vec<Vec<Vec<u8>>>,
}

pub fn phone_stream(es: &[u8], hevc: bool, max_aus: usize) -> PhoneStream {
    let ty = |n: &[u8]| if hevc { (n[0] >> 1) & 0x3f } else { n[0] & 0x1f };
    let (aud, params): (u8, &[u8]) = if hevc { (35, &[32, 33, 34]) } else { (9, &[7, 8]) };
    let mut ps: Vec<Vec<u8>> = Vec::new();
    let mut aus: Vec<Vec<Vec<u8>>> = Vec::new();
    let mut cur: Vec<Vec<u8>> = Vec::new();
    for n in split_nals(es) {
        let t = ty(n);
        if t == aud {
            if !cur.is_empty() {
                aus.push(std::mem::take(&mut cur));
                if aus.len() >= max_aus {
                    break;
                }
            }
            continue;
        }
        if params.contains(&t) {
            if !ps.iter().any(|p| p[..] == n[..]) && ps.len() < 3 {
                ps.push(n.to_vec());
            }
            continue;
        }
        cur.push(n.to_vec());
    }
    if !cur.is_empty() && aus.len() < max_aus {
        aus.push(cur);
    }
    PhoneStream { params: ps, access_units: aus }
}

/// AAC-ELD encoder as the phone configures it: 44.1 kHz stereo, 480-sample frames, raw.
pub struct EldEncoder {
    h: fdk_aac_sys::HANDLE_AACENCODER,
    pub asc: Vec<u8>,
}

impl EldEncoder {
    pub fn new() -> EldEncoder {
        use fdk_aac_sys as s;
        let mut h: s::HANDLE_AACENCODER = std::ptr::null_mut();
        // SAFETY: plain libfdk calls on a handle this struct owns.
        unsafe {
            assert_eq!(s::aacEncOpen(&mut h, 0, 2), s::AACENC_ERROR_AACENC_OK);
            for (p, v) in [
                (s::AACENC_PARAM_AACENC_AOT, s::AUDIO_OBJECT_TYPE_AOT_ER_AAC_ELD as u32),
                (s::AACENC_PARAM_AACENC_SAMPLERATE, 44100),
                (s::AACENC_PARAM_AACENC_CHANNELMODE, 2),
                (s::AACENC_PARAM_AACENC_GRANULE_LENGTH, 480),
                (s::AACENC_PARAM_AACENC_TRANSMUX, 0),
                (s::AACENC_PARAM_AACENC_BITRATE, 128_000),
            ] {
                assert_eq!(s::aacEncoder_SetParam(h, p, v), s::AACENC_ERROR_AACENC_OK, "param {p}");
            }
            assert_eq!(s::aacEncEncode(h, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null_mut()), s::AACENC_ERROR_AACENC_OK);
            let mut info: s::AACENC_InfoStruct = std::mem::zeroed();
            assert_eq!(s::aacEncInfo(h, &mut info), s::AACENC_ERROR_AACENC_OK);
            let asc = info.confBuf[..info.confSize as usize].to_vec();
            EldEncoder { h, asc }
        }
    }

    /// Feeds 480 stereo frames; returns an access unit once the encoder has one.
    pub fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>> {
        use fdk_aac_sys as s;
        use std::ffi::c_void;
        let mut out = vec![0u8; 2048];
        let mut inp = pcm.as_ptr() as *mut i16;
        let mut in_id: i32 = s::AACENC_BufferIdentifier_IN_AUDIO_DATA as i32;
        let mut in_size: i32 = (pcm.len() * 2) as i32;
        let mut in_el: i32 = 2;
        let in_desc = s::AACENC_BufDesc { numBufs: 1, bufs: &mut inp as *mut _ as *mut *mut c_void, bufferIdentifiers: &mut in_id, bufSizes: &mut in_size, bufElSizes: &mut in_el };
        let mut outp = out.as_mut_ptr();
        let mut out_id: i32 = s::AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as i32;
        let mut out_size: i32 = out.len() as i32;
        let mut out_el: i32 = 1;
        let out_desc = s::AACENC_BufDesc { numBufs: 1, bufs: &mut outp as *mut _ as *mut *mut c_void, bufferIdentifiers: &mut out_id, bufSizes: &mut out_size, bufElSizes: &mut out_el };
        let in_args = s::AACENC_InArgs { numInSamples: pcm.len() as i32, numAncBytes: 0 };
        // SAFETY: the descriptors point at live buffers of the stated sizes.
        let mut out_args: s::AACENC_OutArgs = unsafe { std::mem::zeroed() };
        let r = unsafe { s::aacEncEncode(self.h, &in_desc, &out_desc, &in_args, &mut out_args) };
        assert_eq!(r, s::AACENC_ERROR_AACENC_OK);
        (out_args.numOutBytes > 0).then(|| out[..out_args.numOutBytes as usize].to_vec())
    }
}

impl Default for EldEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for EldEncoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from aacEncOpen.
        unsafe { fdk_aac_sys::aacEncClose(&mut self.h) };
    }
}

/// A 1 kHz tone, 480 stereo frames starting at frame `n0`.
pub fn tone(n0: usize, amp: f32) -> Vec<i16> {
    (0..480)
        .flat_map(|i| {
            let v = (amp * (2.0 * std::f32::consts::PI * 1000.0 * (n0 + i) as f32 / 44100.0).sin()) as i16;
            [v, v]
        })
        .collect()
}

pub struct AudioCapture(pub Arc<Mutex<Captured>>);

impl airplay_windows::audio::AudioSink for AudioCapture {
    fn pcm(&mut self, samples: &[i16], gain: f32) {
        self.0.lock().unwrap().audio.push((samples.to_vec(), gain));
    }
    fn flush(&mut self) {
        self.0.lock().unwrap().flushes += 1;
    }
}
