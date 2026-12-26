//! AirPlay protocol pieces against recorded data: FairPlay vectors from real devices, stream
//! key vectors from an independent implementation, a recorded /info request, real /info
//! plists, the mirror framing and fuzz-style input to every parser. No sockets.

use airplay_windows::protocol::fairplay::PlayFair;
use airplay_windows::protocol::info::{self, Display, Identity, InfoQuery};
use airplay_windows::protocol::mirror::{self, Codec, Header, build};
use airplay_windows::protocol::rtsp;
use airplay_windows::protocol::{keys, plistv, timing};
use plist::Value;
use tetherly_tests::airplay::*;

#[test]
fn fairplay_unwraps_recorded_keys() {
    let v = fairplay_vectors();
    assert_eq!(v.len(), 20);
    for (i, (keymsg, ekey, want)) in v.iter().enumerate() {
        let mut fp = PlayFair::default();
        // message 1 with the same mode, as the phone sends it first
        let m1 = [0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, keymsg[12], 0xbb];
        let r1 = fp.setup(&m1).unwrap();
        assert_eq!(&r1[..14], &[0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x82, 0x02, keymsg[12]]);
        let r2 = fp.setup(keymsg).unwrap();
        assert_eq!(&r2[..12], &[0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x04, 0x00, 0x00, 0x00, 0x00, 0x14]);
        assert_eq!(&r2[12..], &keymsg[144..]);
        assert_eq!(&fp.decrypt_key(ekey).unwrap(), want, "vector {i}");
    }
}

#[test]
fn fp_setup_recorded_message1() {
    // iOS 16.7's first fp-setup (UxPlay issue #535 trace), mode 1
    let m1 = [0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x02, 0x00, 0x01, 0xbb];
    let r = PlayFair::default().setup(&m1).unwrap();
    assert_eq!(r.len(), 142);
    assert_eq!(r[13], 1);
}

#[test]
fn stream_keys_match_independent_vectors() {
    for (sk, id, k, iv) in stream_key_vectors() {
        assert_eq!(keys::stream_key_iv(&sk, id), (k, iv), "id {id}");
    }
    // the plist carries big IDs as negative signed integers; they must print unsigned
    let d = plistv::dict(vec![("streamConnectionID", Value::Integer((-6_917_529_027_641_081_856i64).into()))]);
    let back = plistv::parse_dict(&plistv::dict_binary(d)).unwrap();
    assert_eq!(plistv::get_u64_bits(&back, "streamConnectionID"), Some(11_529_215_046_068_469_760));
    // without pair-verify the session key is the FairPlay key itself
    assert_eq!(keys::session_key(&[9; 16], None), [9; 16]);
}

fn ident() -> Identity {
    Identity {
        name: "Tetherly".into(),
        device_id: "02:AA:BB:CC:DD:EE".into(),
        features: info::features(true),
        pk: [3; 32],
        pi: "2e388006-13ba-4041-9a67-25dd4a43d536".into(),
        model: "AppleTV3,2".into(),
        source_version: "220.68".into(),
        device_type: None,
    }
}

#[test]
fn txt_records() {
    let id = ident();
    let a = info::parse_txt_rdata(&info::txt_rdata(&info::airplay_txt(&id))).unwrap();
    assert!(a.contains(&"features=0x527FFEE6,0x400".to_string()));
    assert!(a.contains(&"deviceid=02:AA:BB:CC:DD:EE".to_string()));
    assert!(a.contains(&"flags=0x4".to_string()) && a.contains(&"srcvers=220.68".to_string()));
    assert!(a.iter().any(|s| s.starts_with("pk=") && s.len() == 3 + 64));
    let r = info::parse_txt_rdata(&info::txt_rdata(&info::raop_txt(&id))).unwrap();
    for want in ["ch=2", "cn=0,1,2,3", "et=0,3,5", "ft=0x527FFEE6,0x400", "am=AppleTV3,2", "pw=false", "sf=0x4", "tp=UDP", "vs=220.68"] {
        assert!(r.contains(&want.to_string()), "{want}");
    }
    let off = info::parse_txt_rdata(&info::txt_rdata(&info::airplay_txt(&Identity { features: info::features(false), ..ident() }))).unwrap();
    assert!(off.contains(&"features=0x527FFEE6,0x0".to_string()));
    assert_eq!(info::source_version("AppleTV6,2"), "380.20.1");
    assert_eq!(info::source_version("MyBox1,1"), "220.68");
}

/// Icon classes: `at` only in the AirPlay TXT, the model in TXT, RAOP `am` and /info alike.
#[test]
fn icon_classes() {
    for i in info::ICONS {
        let id = Identity { model: i.model.into(), device_type: i.device_type, ..ident() };
        let a = info::parse_txt_rdata(&info::txt_rdata(&info::airplay_txt(&id))).unwrap();
        match i.device_type {
            Some(t) => assert!(a.contains(&format!("at={t}")), "{}", i.id),
            None => assert!(!a.iter().any(|x| x.starts_with("at=")), "{}", i.id),
        }
        assert!(a.contains(&format!("model={}", i.model)));
        let r = info::parse_txt_rdata(&info::txt_rdata(&info::raop_txt(&id))).unwrap();
        assert!(r.contains(&format!("am={}", i.model)));
        let d = Display { width: 1284, height: 2778, max_fps: 60, refresh_hz: 60, overscanned: false };
        let full = plistv::parse_dict(&info::info_reply(&id, &d, &[], &[], InfoQuery::from_request("/info", &[], true))).unwrap();
        assert_eq!(full["model"].as_string(), Some(i.model));
    }
    // only Apple TV mirrors video (live test): it is the default and has no `at`
    let d = info::icon(info::DEFAULT_ICON).unwrap();
    assert_eq!((d.label, d.model, d.device_type), ("Apple TV", "AppleTV3,2", None));
    assert_eq!(info::icon("tv").unwrap().device_type, Some(1));
}

#[test]
fn recorded_ble_info_request() {
    // `GET /info?txtAirPlay&txtRAOP` with CSeq 0 and Connection: close (airplay-spec capture)
    let mut raw = std::fs::read(data("airplay/get_info_ble_request.bin")).unwrap();
    let (first, headers, body) = rtsp::take_message(&mut raw).unwrap().unwrap();
    let req = rtsp::parse_request(&first, headers, body);
    assert_eq!((req.method.as_str(), req.path()), ("GET", "/info"));
    let q = InfoQuery::from_request(&req.uri, &req.body, req.header("CSeq").is_some());
    assert!(q.txt_airplay && q.txt_raop && !q.txt_only);
    let id = ident();
    let d = Display { width: 1284, height: 2778, max_fps: 60, refresh_hz: 60, overscanned: false };
    let reply = plistv::parse_dict(&info::info_reply(&id, &d, b"\x03a=1", b"\x03b=2", q)).unwrap();
    assert_eq!(reply["txtRAOP"].as_data(), Some(&b"\x03b=2"[..]));
    assert_eq!(reply["name"].as_string(), Some("Tetherly"));
}

#[test]
fn display_box_and_rates_in_info() {
    let id = ident();
    for (w, h) in [(1284, 2778), (2778, 2778), (1920, 1080)] {
        let d = Display { width: w, height: h, max_fps: 60, refresh_hz: 60, overscanned: true };
        let full = plistv::parse_dict(&info::info_reply(&id, &d, &[], &[], InfoQuery::from_request("/info", &[], true))).unwrap();
        let disp = full["displays"].as_array().unwrap()[0].as_dictionary().unwrap();
        assert_eq!((disp["width"].as_unsigned_integer(), disp["height"].as_unsigned_integer()), (Some(w as u64), Some(h as u64)));
        assert_eq!(disp["widthPixels"].as_unsigned_integer(), Some(w as u64));
        assert_eq!(disp["maxFPS"].as_unsigned_integer(), Some(60));
        assert!((disp["refreshRate"].as_real().unwrap() - 1.0 / 60.0).abs() < 1e-12);
        assert_eq!(disp["overscanned"].as_boolean(), Some(true));
        assert_eq!(disp["rotation"].as_boolean(), Some(false));
        assert_eq!(full["model"].as_string(), Some("AppleTV3,2"));
        assert_eq!(full["statusFlags"].as_unsigned_integer(), Some(0x44));
    }
}

/// Real receivers' /info plists (Apple TV 4K, AirServer): the checked parser takes them, and
/// unknown keys are simply there.
#[test]
fn real_info_plists_parse() {
    for f in ["airplay/appletv4k_info.plist", "airplay/airserver_info.plist"] {
        let d = plistv::parse_dict(&std::fs::read(data(f)).unwrap()).unwrap();
        assert!(d.get("features").is_some() || d.get("deviceID").is_some(), "{f}");
        // and as a qualifier body it is ignored without harm
        let q = InfoQuery::from_request("/info", &std::fs::read(data(f)).unwrap(), true);
        assert!(!q.txt_only);
    }
}

#[test]
fn mirror_header_fields() {
    let mut h = Header::encode(1234, mirror::TYPE_CODEC, [0x56, 0x01], 0x0000_0010_8000_0000);
    for (off, v) in [(40, 1284.0f32), (44, 2778.0), (48, 0.0), (52, 0.0), (56, 500.0), (60, 1080.0)] {
        h[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    h[5] = 0x10;
    let p = Header::parse(&h);
    assert_eq!((p.payload_size, p.payload_type, p.idr_flag, p.pausing()), (1234, 1, true, true));
    let f = p.format();
    assert_eq!((f.width, f.height, f.source_width, f.source_height), (500, 1080, 1284, 2778));
    assert_eq!(timing::ntp_to_us(p.ntp_raw), 16_500_000);
    // garbage floats are clamped, not trusted
    let mut bad = [0u8; 128];
    bad[56..60].copy_from_slice(&f32::NAN.to_le_bytes());
    bad[60..64].copy_from_slice(&(-5.0f32).to_le_bytes());
    let f = Header::parse(&bad).format();
    assert_eq!((f.width, f.height), (0, 0));
}

#[test]
fn hevc_parameter_sets_from_a_real_stream() {
    let es = std::fs::read(data("camera/1080p60_hevc_aud.hevc")).unwrap();
    let s = phone_stream(&es[..es.len().min(400_000)], true, 2);
    assert_eq!(s.params.len(), 3, "VPS, SPS, PPS");
    let entry = build::hvc1_entry(&s.params[0], &s.params[1], &s.params[2]);
    assert_eq!(&entry[4..8], b"hvc1");
    let c = mirror::parse_codec_payload(&entry).unwrap();
    assert_eq!(c.codec, Codec::Hevc);
    let mut want = Vec::new();
    for p in &s.params {
        want.extend_from_slice(&[0, 0, 0, 1]);
        want.extend_from_slice(p);
    }
    assert_eq!(c.annexb, want);
    // a keyframe of that stream is recognised after the in-place rewrite
    let nals: Vec<&[u8]> = s.access_units[0].iter().map(|v| &v[..]).collect();
    let mut p = build::length_prefixed(&nals);
    let mut starts = Vec::new();
    assert!(mirror::annexb_in_place(&mut p, Codec::Hevc, &mut starts).unwrap().keyframe);
}

#[test]
fn h264_codec_packet_from_a_real_stream() {
    let es = std::fs::read(data("camera/1080p60_4slice_aud.h264")).unwrap();
    let s = phone_stream(&es[..400_000], false, 3);
    assert_eq!(s.params.len(), 2);
    let c = mirror::parse_codec_payload(&build::avcc(&s.params[0], &s.params[1])).unwrap();
    assert_eq!((c.codec, c.nal_len_size), (Codec::H264, 4));
    let nals: Vec<&[u8]> = s.access_units[1].iter().map(|v| &v[..]).collect();
    let mut p = build::length_prefixed(&nals);
    let mut starts = Vec::new();
    let n = mirror::annexb_in_place(&mut p, Codec::H264, &mut starts).unwrap();
    assert_eq!(n.count as usize, nals.len());
    assert_eq!(starts.len(), nals.len());
    assert!(starts.iter().all(|&o| p[o as usize..o as usize + 3] == [0, 0, 1]));
}

/// Deterministic xorshift for the fuzz loops.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// Random and mutated input to every parser: errors are fine, panics are not.
#[test]
fn parsers_survive_crafted_input() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let seeds: Vec<Vec<u8>> = vec![
        plistv::dict_binary(plistv::dict(vec![("streams", Value::Array(vec![Value::Dictionary(plistv::dict(vec![("type", Value::Integer(110.into()))]))]))])),
        plistv::dict_binary(plistv::dict(vec![("qualifier", Value::Array(vec![Value::String("txtAirPlay".into())]))])),
        std::fs::read(data("airplay/appletv4k_info.plist")).unwrap(),
        build::avcc(&[0x67, 0x64, 0, 0x28, 1, 2, 3], &[0x68, 1]),
        build::hvc1_entry(&[0x40, 1, 2], &[0x42, 1, 2], &[0x44, 1, 2]),
    ];
    for round in 0..20_000usize {
        let mut b = if round % 3 == 0 {
            let n = (rng.next() % 300) as usize;
            rng.bytes(n)
        } else {
            seeds[round % seeds.len()].clone()
        };
        if !b.is_empty() {
            for _ in 0..(1 + rng.next() % 6) {
                let i = (rng.next() as usize) % b.len();
                b[i] = rng.next() as u8;
            }
            if rng.next().is_multiple_of(4) {
                b.truncate((rng.next() as usize) % b.len());
            }
        }
        let _ = plistv::parse(&b);
        if let Ok(d) = plistv::parse_dict(&b) {
            let _ = plistv::stream_types(&d);
            let _ = plistv::get_u64_bits(&d, "streamConnectionID");
        }
        let _ = InfoQuery::from_request("/info?txtAirPlay", &b, true);
        let _ = mirror::parse_codec_payload(&b);
        let mut c = b.clone();
        let mut st = Vec::new();
        let _ = mirror::annexb_in_place(&mut c, Codec::H264, &mut st);
        let _ = mirror::annexb_copy(&b, 1 + (round % 4), Codec::Hevc, &mut Vec::new(), &mut st);
        let _ = timing::TimingPacket::decode(&b);
        let _ = info::parse_txt_rdata(&b);
        let _ = PlayFair::default().setup(&b);
        let mut buf = b.clone();
        let _ = rtsp::take_message(&mut buf);
        if b.len() >= 128 {
            let h: [u8; 128] = b[..128].try_into().unwrap();
            let _ = Header::parse(&h).format();
        }
    }
}

/// The plist bomb shapes: deep nesting and huge counts are refused, not walked.
#[test]
fn plist_limits() {
    let mut v = Value::Boolean(true);
    for _ in 0..40 {
        v = Value::Dictionary(plistv::dict(vec![("streams", v)]));
    }
    assert!(plistv::parse(&plistv::to_binary(&v)).is_err());
    let wide = Value::Array((0..10_000).map(|i| Value::Integer(i.into())).collect());
    assert!(plistv::parse(&plistv::to_binary(&wide)).is_err());
    assert!(plistv::parse(&vec![b'b'; plistv::MAX_BODY + 1]).is_err());
}

/// AAC-ELD as the phone sends it: our 480-frame encoder's config is the one the receiver
/// assumes, and a tone survives encrypt, decrypt and decode.
#[test]
fn aac_eld_round_trip() {
    use airplay_windows::audio::{self, AudioSink, Decoder, Format, Stream};
    let mut enc = EldEncoder::new();
    assert_eq!(enc.asc, audio::ASC_AAC_ELD, "the receiver's fixed AudioSpecificConfig");
    let (key, iv) = ([0x11u8; 16], [0x22u8; 16]);
    let mut st = Stream::new(key, iv, Decoder::new(Format::AacEld).unwrap());
    struct Sink(Vec<Vec<i16>>, u32);
    impl AudioSink for Sink {
        fn pcm(&mut self, s: &[i16], _g: f32) {
            self.0.push(s.to_vec());
        }
        fn flush(&mut self) {
            self.1 += 1;
        }
    }
    let mut sink = Sink(Vec::new(), 0);
    let mut packets = Vec::new();
    for f in 0..40usize {
        if let Some(au) = enc.encode(&tone(f * 480, 8000.0)) {
            let mut p = au;
            audio::encrypt(&key, &iv, &mut p);
            let seq = packets.len() as u16;
            let mut d = vec![0x80, 0x60];
            d.extend_from_slice(&seq.to_be_bytes());
            d.extend_from_slice(&((seq as u32) * 480).to_be_bytes());
            d.extend_from_slice(&[0, 0, 0, 0]);
            d.extend_from_slice(&p);
            packets.push(d);
        }
    }
    assert!(packets.len() >= 35);
    for (i, d) in packets.iter().enumerate() {
        if i == 10 {
            continue; // lost
        }
        st.packet(d, 1.0, &mut sink);
        if i == 12 {
            st.packet(&packets[10], 1.0, &mut sink); // late: never played, but newer ones were
        }
        if i == 20 {
            st.packet(&packets[19], 1.0, &mut sink); // copy of a played one
            st.packet(d, 1.0, &mut sink); // copy of the newest
        }
    }
    assert_eq!(st.counts.lost, 0, "the late packet is no longer counted lost");
    assert_eq!(st.counts.late, 1);
    assert_eq!((st.counts.duplicates, st.counts.duplicates_identical), (2, 2));
    assert_eq!(st.counts.errors, 0);
    assert_eq!(sink.0.len() as u64, st.counts.packets);
    assert!(sink.0.iter().all(|c| c.len() == 960), "480 stereo frames per packet");
    let loud = sink.0[sink.0.len() - 5..].iter().flatten().map(|&v| (v as i64).abs()).max().unwrap();
    assert!(loud > 3000, "the tone comes through ({loud})");
    // FLUSH up to a sequence number drops everything before it
    st.flush(1000, &mut sink);
    assert_eq!(sink.1, 1);
    let mut old = packets[5].clone();
    old[2..4].copy_from_slice(&999u16.to_be_bytes());
    assert_eq!(st.packet(&old, 1.0, &mut sink), None);
    assert_eq!(st.counts.flushed, 1);
}

/// Phone to PC age: the video timestamp is the presentation time (capture plus latencyMs)
/// without the 1900 epoch; the timing offset is in the 1900 epoch.
#[test]
fn video_age_sign_and_epoch() {
    use airplay_windows::server::StreamStats;
    const NTP_UNIX_US: i64 = 2_208_988_800 * 1_000_000;
    let off = 3_900_000_000_000_000i64; // sender (1900 epoch) minus our clock
    let capture_local = 50_000_000i64;
    let now = capture_local + 12_000; // 12 ms encode plus network
    let pts_sender_1970 = capture_local + off + 100_000 - NTP_UNIX_US;
    let ntp = timing::us_to_ntp(pts_sender_1970);
    let age = StreamStats::age_us(off, ntp, now, 100_000).unwrap();
    assert!((age - 12_000).abs() <= 2, "{age}");
    // without the latency it would read 88 ms early, as the live stat did
    assert!((StreamStats::age_us(off, ntp, now, 0).unwrap() + 88_000).abs() <= 2);
    assert_eq!(StreamStats::age_us(i64::MIN, ntp, now, 0), None);
}
