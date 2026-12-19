//! Whole sessions against the receiver on 127.0.0.1 with a fake phone: real FairPlay (recorded
//! vectors), the phone's key schedule and framing, NTP timing, audio SETUP, feedback, every
//! TEARDOWN variant, the iOS 27 shape, takeover, missed feedback and crafted bodies.

use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use airplay_windows::protocol::mirror::{Codec, build};
use airplay_windows::protocol::{keys, plistv, timing};
use airplay_windows::server::{self, Config, Event, Summary, VideoFactory};
use plist::{Dictionary, Value};
use std::io::Write;
use tetherly_tests::airplay::*;

struct StopOnDrop<'a>(&'a AtomicBool);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn wait_for<T>(rx: &mpsc::Receiver<Event>, seen: &mut Vec<Event>, f: impl Fn(&Event) -> Option<T>) -> T {
    if let Some(x) = seen.iter().find_map(&f) {
        return x;
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(e) = rx.recv_timeout(Duration::from_millis(50)) {
            let hit = f(&e);
            seen.push(e);
            if let Some(x) = hit {
                return x;
            }
        }
    }
    panic!("event not seen; got {seen:?}");
}

fn int(v: i64) -> Value {
    Value::Integer(v.into())
}

fn streams(types: &[(i64, Option<i64>)]) -> Dictionary {
    let a = types
        .iter()
        .map(|(t, id)| {
            let mut d = plistv::dict(vec![("type", int(*t))]);
            if let Some(i) = id {
                d.insert("streamConnectionID".into(), int(*i));
                d.insert("latencyMs".into(), int(100));
            }
            if *t == 96 {
                d.insert("ct".into(), int(8));
                d.insert("spf".into(), int(480));
                d.insert("controlPort".into(), int(50000));
            }
            Value::Dictionary(d)
        })
        .collect();
    plistv::dict(vec![("streams", Value::Array(a))])
}

/// Runs a receiver with a capturing sink; `f` gets its RTSP port, the event stream and the
/// captured video.
fn with_receiver(cfg: Config, f: impl FnOnce(u16, &mpsc::Receiver<Event>, &mut Vec<Event>, &Arc<Mutex<Captured>>)) -> (Summary, Vec<Event>) {
    let stop = AtomicBool::new(false);
    let cap = Arc::new(Mutex::new(Captured::default()));
    let cap2 = cap.clone();
    let video: VideoFactory = Arc::new(move || Box::new(CaptureSink(cap2.clone())));
    let cap3 = cap.clone();
    let audio: airplay_windows::audio::AudioFactory = Arc::new(move || Box::new(AudioCapture(cap3.clone())));
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let mut seen = Vec::new();
    let sum = std::thread::scope(|s| {
        let server = s.spawn(|| {
            let ev = |e: Event| {
                let _ = tx.lock().unwrap().send(e);
            };
            server::run(&cfg, &stop, video, Some(audio), &ev)
        });
        let guard = StopOnDrop(&stop);
        let port = wait_for(&rx, &mut seen, |e| if let Event::Listening { rtsp_port } = e { Some(*rtsp_port) } else { None });
        f(port, &rx, &mut seen, &cap);
        drop(guard);
        server.join().unwrap().unwrap()
    });
    while let Ok(e) = rx.try_recv() {
        seen.push(e);
    }
    (sum, seen)
}

/// fp-setup with a recorded handshake, then SETUP #1; returns the session key the phone
/// would hold and the phone's timing socket.
fn handshake(c: &mut Rtsp, extra: Vec<(&str, Value)>) -> ([u8; 16], UdpSocket) {
    let (keymsg, ekey, aes) = fairplay_vectors().swap_remove(1);
    let m1 = vec![0x46, 0x50, 0x4c, 0x59, 0x03, 0x01, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x00, keymsg[12], 0xbb];
    assert_eq!(c.call("POST", "/fp-setup", "application/octet-stream", m1).body.len(), 142);
    assert_eq!(c.call("POST", "/fp-setup", "application/octet-stream", keymsg).body.len(), 32);
    let sender_timing = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut d = plistv::dict(vec![
        ("ekey", Value::Data(ekey)),
        ("eiv", Value::Data(vec![3; 16])),
        ("et", int(32)),
        ("timingPort", int(sender_timing.local_addr().unwrap().port() as i64)),
        ("timingProtocol", Value::String("NTP".into())),
        ("isScreenMirroringSession", Value::Boolean(true)),
        ("sessionUUID", Value::String("5A1B6F2C-0000-4000-8000-000000000001".into())),
        ("deviceID", Value::String("AA:BB:CC:DD:EE:FF".into())),
        ("model", Value::String("iPhone15,2".into())),
        ("osVersion", Value::String("26.4.2".into())),
    ]);
    for (k, v) in extra {
        d.insert(k.into(), v);
    }
    let r = c.plist("SETUP", "rtsp://127.0.0.1/1234567890", d);
    assert!(r["timingPort"].as_unsigned_integer().unwrap() > 0);
    assert_eq!(r["eventPort"].as_unsigned_integer(), Some(0));
    (keys::session_key(&aes, None), sender_timing)
}

const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x28, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xc0];
const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0xb0];

fn idr(n: usize) -> Vec<u8> {
    let mut v = vec![0x65];
    v.extend((0..n).map(|i| (i * 7 + 3) as u8 & 0x7f));
    v
}

fn non_idr(n: usize) -> Vec<u8> {
    let mut v = vec![0x41];
    v.extend((0..n).map(|i| (i * 5 + 1) as u8 & 0x7f));
    v
}

fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in nals {
        v.extend_from_slice(&[0, 0, 0, 1]);
        v.extend_from_slice(n);
    }
    v
}

#[test]
fn full_session_ios26() {
    let (sum, seen) = with_receiver(loopback_config(), |port, rx, seen, cap| {
        let mut c = Rtsp::connect(port);
        // qualifier /info first, as iOS 26 does
        let q = plistv::dict_binary(plistv::dict(vec![("qualifier", Value::Array(vec![Value::String("txtAirPlay".into())]))]));
        let r = c.call("GET", "/info", BPLIST, q);
        let d = plistv::parse_dict(&r.body).unwrap();
        assert_eq!(d.len(), 1);
        assert!(r.header("Server").unwrap().starts_with("AirTunes/"));
        let (sk, sender_timing) = handshake(&mut c, vec![]);
        // timing: the receiver asks, the phone answers with its clock 5 s ahead
        assert!(timing::answer_one(&sender_timing, 5_000_000, &|| false));
        let t = wait_for(rx, seen, |e| if let Event::Timing(t) = e { Some(*t) } else { None });
        assert!((t.offset_us - 5_000_000).abs() < 100_000, "{t:?}");
        // the full /info now carries the display box
        let full = plistv::parse_dict(&c.call("GET", "/info", "", Vec::new()).body).unwrap();
        assert_eq!(full["name"].as_string(), Some("Loopback-test"));
        assert!(full["displays"].as_array().is_some());

        let id: i64 = -6_917_529_027_641_081_856;
        let r2 = c.plist("SETUP", "rtsp://127.0.0.1/1234567890", streams(&[(110, Some(id))]));
        let data_port = r2["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap() as u16;
        let r3 = c.call("RECORD", "rtsp://127.0.0.1/1234567890", "", Vec::new());
        assert_eq!(r3.header("Audio-Latency"), Some("0"));
        let r4 = c.plist("SETUP", "rtsp://127.0.0.1/1234567890", streams(&[(96, None)]));
        let a = r4["streams"].as_array().unwrap()[0].as_dictionary().unwrap();
        assert_eq!(a["type"].as_unsigned_integer(), Some(96));
        assert!(a["dataPort"].as_unsigned_integer().unwrap() > 0 && a["controlPort"].as_unsigned_integer().unwrap() > 0);
        // audio packets are drained without effect
        let au = UdpSocket::bind("127.0.0.1:0").unwrap();
        au.send_to(&[0x80, 0x60, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 1, 2, 3], ("127.0.0.1", a["dataPort"].as_unsigned_integer().unwrap() as u16)).unwrap();

        // the phone's side of the key schedule and framing
        let (k, iv) = keys::stream_key_iv(&sk, id as u64);
        let mut data = TcpStream::connect(("127.0.0.1", data_port)).unwrap();
        let mut snd = build::Sender::new(&k, &iv);
        let (i0, p1, i1) = (idr(3000), non_idr(500), idr(10));
        let mut wire = build::codec_packet(&build::avcc(SPS, PPS), false, 500.0, 1080.0);
        wire.extend(snd.video_packet(&build::length_prefixed(&[&i0]), 0x0000_0100_0000_0000, true));
        wire.extend(build::Sender::heartbeat());
        wire.extend(snd.video_packet(&build::length_prefixed(&[&[0x06, 0x05, 0x01], &p1]), 0x0000_0100_4000_0000, false));
        wire.extend(snd.video_packet(&build::length_prefixed(&[&i1]), 0x0000_0100_8000_0000, true));
        for chunk in wire.chunks(777) {
            data.write_all(chunk).unwrap();
        }
        wait_for(rx, seen, |e| matches!(e, Event::StreamFormat { codec: Codec::H264, format } if format.width == 500 && format.height == 1080).then_some(()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while cap.lock().unwrap().frames.len() < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            let cap = cap.lock().unwrap();
            assert_eq!(cap.codecs.len(), 1);
            assert_eq!(cap.codecs[0].0.annexb, annexb(&[SPS, PPS]));
            assert_eq!(cap.frames.len(), 3);
            assert_eq!(cap.frames[0].0, annexb(&[&i0]));
            assert_eq!(cap.frames[1].0, annexb(&[&[0x06, 0x05, 0x01], &p1]));
            assert!(cap.frames[0].1.keyframe && !cap.frames[1].1.keyframe && cap.frames[2].1.keyframe);
            assert_eq!(cap.frames[1].1.ntp_raw, 0x0000_0100_4000_0000);
        }

        // keepalive traffic, then the three TEARDOWNs iOS 26 sends
        let r = c.call("GET_PARAMETER", "rtsp://127.0.0.1/1234567890", "text/parameters", b"volume\r\n".to_vec());
        // UxPlay's "volume: %9.6f": 0 dB before the phone set a volume
        assert_eq!(r.body, b"volume:  0.000000\r\n");
        let r = c.call("GET_PARAMETER", "rtsp://127.0.0.1/1234567890", "", b"volume\r\n".to_vec());
        assert_eq!((r.status, r.header("Audio-Jack-Status")), (451, None));
        assert_eq!(c.call("SET_PARAMETER", "rtsp://127.0.0.1/1234567890", "text/parameters", b"volume: -20.0\r\n".to_vec()).status, 200);
        let r = c.call("GET_PARAMETER", "rtsp://127.0.0.1/1234567890", "text/parameters", b"volume\r\n".to_vec());
        assert_eq!(r.body, b"volume: -20.000000\r\n");
        assert_eq!(c.call("POST", "/feedback", "", Vec::new()).status, 200);
        assert_eq!(c.call("POST", "/audioMode", BPLIST, plistv::dict_binary(plistv::dict(vec![("audioMode", Value::String("default".into()))]))).status, 200);
        assert_eq!(c.call("FLUSH", "rtsp://127.0.0.1/1234567890", "", Vec::new()).status, 200);
        assert!(c.call("OPTIONS", "*", "", Vec::new()).header("Public").unwrap().contains("TEARDOWN"));
        // UxPlay puts Connection: close on every TEARDOWN but closes only on the typeless one:
        // the audio TEARDOWN leaves the connection and the video up
        let r = c.call("TEARDOWN", "rtsp://127.0.0.1/1234567890", BPLIST, plistv::dict_binary(streams(&[(96, None)])));
        assert_eq!((r.status, r.header("Connection")), (200, Some("close")));
        assert_eq!(c.call("POST", "/feedback", "", Vec::new()).status, 200);
        seen.extend(rx.try_iter());
        assert!(!seen.iter().any(|e| matches!(e, Event::MirroringStopped { .. } | Event::ClientDisconnected { .. })));
        assert_eq!(c.call("TEARDOWN", "rtsp://127.0.0.1/1234567890", BPLIST, plistv::dict_binary(streams(&[(110, None)]))).status, 200);
        wait_for(rx, seen, |e| if let Event::MirroringStopped { frames } = e { Some(*frames) } else { None });
        let r = c.call("TEARDOWN", "rtsp://127.0.0.1/1234567890", "", Vec::new());
        assert_eq!((r.status, r.header("Connection")), (200, Some("close")));
        wait_for(rx, seen, |e| matches!(e, Event::ClientDisconnected { .. }).then_some(()));
    });
    assert_eq!((sum.frames, sum.keyframes, sum.mirror_streams, sum.sessions, sum.bad_packets, sum.fairplay_failures), (3, 2, 1, 1, 0, 0));
    assert_eq!(sum.codec, Some(Codec::H264));
    assert!(seen.contains(&Event::Stopped));
}

/// iPadOS 27 beta: no qualifier /info, an unknown SETUP key, HEVC, and no TEARDOWN 110: the
/// typeless TEARDOWN must stop video too.
#[test]
fn ios27_shape_with_typeless_teardown() {
    let (sum, seen) = with_receiver(loopback_config(), |port, rx, seen, cap| {
        let mut c = Rtsp::connect(port);
        let (sk, _t) = handshake(&mut c, vec![("combinedGetInfoWithControlSetup", Value::Boolean(true)), ("someFutureKey", Value::Data(vec![1, 2]))]);
        wait_for(rx, seen, |e| matches!(e, Event::Log(l) if l.contains("someFutureKey")).then_some(()));
        let id: i64 = 42;
        let r2 = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(id)), (96, None)]));
        let data_port = r2["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap() as u16;
        let (k, iv) = keys::stream_key_iv(&sk, id as u64);
        let mut data = TcpStream::connect(("127.0.0.1", data_port)).unwrap();
        let mut snd = build::Sender::new(&k, &iv);
        let (vps, sps, pps) = ([0x40u8, 0x01, 0x0c, 0x01], [0x42u8, 0x01, 0x01, 0x01, 0x60], [0x44u8, 0x01, 0xc1]);
        data.write_all(&build::codec_packet(&build::hvc1_entry(&vps, &sps, &pps), true, 1284.0, 2778.0)).unwrap();
        data.write_all(&snd.video_packet(&build::length_prefixed(&[&[0x26, 0x01, 0xaf, 0x10]]), 1, true)).unwrap();
        data.write_all(&snd.video_packet(&build::length_prefixed(&[&[0x02, 0x01, 0xd0, 0x09]]), 2, false)).unwrap();
        wait_for(rx, seen, |e| matches!(e, Event::StreamFormat { codec: Codec::Hevc, format } if format.height == 2778).then_some(()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while cap.lock().unwrap().frames.len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cap.lock().unwrap().frames[0].1.keyframe);
        let r = c.call("TEARDOWN", "rtsp://127.0.0.1/1", "", Vec::new());
        assert_eq!(r.header("Connection"), Some("close"));
        wait_for(rx, seen, |e| matches!(e, Event::MirroringStopped { .. }).then_some(()));
    });
    assert_eq!(sum.codec, Some(Codec::Hevc));
    assert_eq!(sum.frames, 2);
    assert!(seen.iter().any(|e| matches!(e, Event::MirroringStopped { frames: 2 })));
}

#[test]
fn rotation_and_sleep_send_new_codec_packets() {
    let (_sum, _seen) = with_receiver(loopback_config(), |port, rx, seen, cap| {
        let mut c = Rtsp::connect(port);
        let (sk, _t) = handshake(&mut c, vec![]);
        let r2 = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(7))]));
        let data_port = r2["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap() as u16;
        let (k, iv) = keys::stream_key_iv(&sk, 7);
        let mut data = TcpStream::connect(("127.0.0.1", data_port)).unwrap();
        let mut snd = build::Sender::new(&k, &iv);
        data.write_all(&build::codec_packet(&build::avcc(SPS, PPS), false, 500.0, 1080.0)).unwrap();
        data.write_all(&snd.video_packet(&build::length_prefixed(&[&idr(50)]), 1, true)).unwrap();
        // rotation: a new codec packet with the landscape size
        data.write_all(&build::codec_packet(&build::avcc(SPS, PPS), false, 1920.0, 888.0)).unwrap();
        data.write_all(&snd.video_packet(&build::length_prefixed(&[&idr(60)]), 2, true)).unwrap();
        // sleep: the pausing flag
        let mut sleep = build::codec_packet(&build::avcc(SPS, PPS), false, 1920.0, 888.0);
        sleep[6] = 0x56;
        data.write_all(&sleep).unwrap();
        data.write_all(&build::codec_packet(&build::avcc(SPS, PPS), false, 1920.0, 888.0)).unwrap();
        wait_for(rx, seen, |e| matches!(e, Event::Paused(false)).then_some(()));
        // the pause event goes out just before the decoder gets that codec packet
        let end = Instant::now() + Duration::from_secs(5);
        while cap.lock().unwrap().codecs.len() < 4 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        let cap = cap.lock().unwrap();
        assert_eq!(cap.codecs.len(), 4, "every codec packet reaches the decoder");
        assert_eq!((cap.codecs[1].1.width, cap.codecs[1].1.height), (1920, 888));
        assert_eq!(cap.paused, vec![true, false]);
        assert_eq!(cap.frames.len(), 2);
    });
}

#[test]
fn a_new_phone_takes_over() {
    let (sum, seen) = with_receiver(loopback_config(), |port, rx, seen, _cap| {
        let mut a = Rtsp::connect(port);
        handshake(&mut a, vec![]);
        let mut b = Rtsp::connect(port);
        handshake(&mut b, vec![]);
        wait_for(rx, seen, |e| matches!(e, Event::Log(l) if l.contains("replaces")).then_some(()));
        // the first control connection is closed by the receiver
        assert!(a.send("POST", "/feedback", "", Vec::new(), true).is_none());
        assert_eq!(b.call("POST", "/feedback", "", Vec::new()).status, 200);
    });
    assert_eq!(sum.sessions, 2);
    assert!(seen.iter().filter(|e| matches!(e, Event::SessionStarted { .. })).count() == 2);
}

#[test]
fn missed_feedback_ends_the_session() {
    let cfg = Config { feedback_timeout: Duration::from_millis(600), ..loopback_config() };
    let (_sum, seen) = with_receiver(cfg, |port, rx, seen, _cap| {
        let mut c = Rtsp::connect(port);
        handshake(&mut c, vec![]);
        c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(1))]));
        wait_for(rx, seen, |e| matches!(e, Event::Warning(w) if w.contains("no feedback")).then_some(()));
        wait_for(rx, seen, |e| matches!(e, Event::ClientDisconnected { .. }).then_some(()));
    });
    assert!(seen.iter().any(|e| matches!(e, Event::ClientDisconnected { .. })));
}

/// Wrong key sizes, missing handshake, crafted TEARDOWN/SETUP bodies and garbage: the receiver
/// answers with errors and keeps serving.
#[test]
fn crafted_requests_are_refused_not_fatal() {
    let (sum, _seen) = with_receiver(loopback_config(), |port, _rx, _seen, _cap| {
        let mut c = Rtsp::connect(port);
        let bad = |d: Vec<(&str, Value)>| plistv::dict_binary(plistv::dict(d));
        // ekey before fp-setup, short ekey, eiv missing
        assert_eq!(c.call("SETUP", "rtsp://x/1", BPLIST, bad(vec![("ekey", Value::Data(vec![0; 72])), ("eiv", Value::Data(vec![0; 16]))])).status, 400);
        assert_eq!(c.call("SETUP", "rtsp://x/1", BPLIST, bad(vec![("ekey", Value::Data(vec![0; 71])), ("eiv", Value::Data(vec![0; 16]))])).status, 400);
        assert_eq!(c.call("SETUP", "rtsp://x/1", BPLIST, bad(vec![("ekey", Value::Data(vec![0; 72]))])).status, 400);
        // mirroring before a key, and a stream without its ID
        assert_eq!(c.call("SETUP", "rtsp://x/1", BPLIST, plistv::dict_binary(streams(&[(110, Some(1))]))).status, 400);
        assert_eq!(c.call("SETUP", "rtsp://x/1", BPLIST, b"not a plist".to_vec()).status, 400);
        assert_eq!(c.call("POST", "/fp-setup", "application/octet-stream", vec![0x46, 0x50, 0x4c, 0x59, 2, 1, 1, 0, 0, 0, 0, 4, 2, 0, 1, 0xbb]).status, 501);
        assert_eq!(c.call("POST", "/fp-setup", "application/octet-stream", vec![1, 2, 3]).status, 400);
        // TEARDOWN shapes that crashed other receivers: streams not an array, type not a number
        let td = |v: Value| plistv::dict_binary(plistv::dict(vec![("streams", v)]));
        assert_eq!(c.call("TEARDOWN", "rtsp://x/1", BPLIST, td(Value::String("x".into()))).status, 200);
        let mut c = Rtsp::connect(port);
        assert_eq!(c.call("TEARDOWN", "rtsp://x/1", BPLIST, td(Value::Array(vec![Value::Dictionary(plistv::dict(vec![("type", Value::String("110".into()))]))]))).status, 200);
        let mut c = Rtsp::connect(port);
        assert_eq!(c.call("TEARDOWN", "rtsp://x/1", BPLIST, b"bplist00\xff\xff\xff".to_vec()).status, 200);
        // raw garbage on a fresh connection, then the receiver still answers
        let mut g = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = g.write_all(b"\x00\x01\x02 GET\r\n\r\nContent-Length: zz\r\n\r\n");
        let _ = g.write_all(&vec![b'A'; 20_000]);
        drop(g);
        let mut c = Rtsp::connect(port);
        assert_eq!(c.call("GET", "/info", "", Vec::new()).status, 200);
    });
    assert!(sum.fairplay_failures >= 3);
}

/// TV icon class: a session that dies in setup says to try Apple TV; a working one says nothing.
#[test]
fn tv_icon_failure_points_to_apple_tv() {
    let tv = Config { model: "Tetherly1,1".into(), device_type: Some(1), ..loopback_config() };
    let (_sum, seen) = with_receiver(tv.clone(), |port, rx, seen, _cap| {
        let mut c = Rtsp::connect(port);
        // a request this receiver does not implement (MFi style), then a bad fp-setup, then gone
        c.call("POST", "/auth-setup", "application/octet-stream", vec![1; 33]);
        assert_eq!(c.call("POST", "/fp-setup", "application/octet-stream", vec![1, 2, 3]).status, 400);
        drop(c);
        wait_for(rx, seen, |e| matches!(e, Event::Warning(w) if w.contains("before video started") && w.contains("Apple TV")).then_some(()));
    });
    assert!(seen.iter().any(|e| matches!(e, Event::Warning(w) if w.contains("/auth-setup") && w.contains("at=1"))));
    // a TXT-only /info visit is not a failed setup
    let (_sum, seen) = with_receiver(tv, |port, rx, seen, _cap| {
        let mut c = Rtsp::connect(port);
        c.call("GET", "/info", "", Vec::new());
        drop(c);
        wait_for(rx, seen, |e| matches!(e, Event::ClientDisconnected { .. }).then_some(()));
    });
    assert!(!seen.iter().any(|e| matches!(e, Event::Warning(w) if w.contains("Apple TV"))));
    // the Apple TV class never adds the hint
    let atv = Config { model: "AppleTV3,2".into(), device_type: None, ..loopback_config() };
    let (_sum, seen) = with_receiver(atv, |port, rx, seen, _cap| {
        let mut c = Rtsp::connect(port);
        assert_eq!(c.call("POST", "/fp-setup", "application/octet-stream", vec![1, 2, 3]).status, 400);
        drop(c);
        wait_for(rx, seen, |e| matches!(e, Event::ClientDisconnected { .. }).then_some(()));
    });
    assert!(!seen.iter().any(|e| matches!(e, Event::Warning(w) if w.contains("Apple TV"))));
}

/// Live check of the Windows registration (advertises on the LAN, so ignored): the SRV target
/// of both instances must resolve to an IPv4 address. Needs dns-sd.exe.
/// `cargo test -p tetherly-tests --features airplay --test airplay_loopback -- --ignored mdns`
#[test]
#[ignore]
fn mdns_srv_target_resolves() {
    use airplay_windows::mdns::{Advertiser, ServiceSet};
    let set = ServiceSet {
        name: "TetherlyCheck".into(),
        raop_name: "TetherlyCheck".into(),
        mac_hex: "02AABBCCDDEE".into(),
        port: 7999,
        airplay_txt: vec![("deviceid".into(), "02:AA:BB:CC:DD:EE".into()), ("at".into(), "1".into())],
        raop_txt: vec![("ch".into(), "2".into())],
        raop: true,
        host_base: "Tetherly-CCDDEE".into(),
    };
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let l2 = lines.clone();
    let adv = Advertiser::start(set, true, Arc::new(move |s: &str| l2.lock().unwrap().push(s.to_string())));
    std::thread::sleep(Duration::from_secs(4));
    let run = |args: &[&str]| {
        let out = std::env::temp_dir().join(format!("dnssd-{}-{}.txt", std::process::id(), args[0].trim_start_matches('-')));
        let f = std::fs::File::create(&out).unwrap();
        let mut c = std::process::Command::new("dns-sd").args(args).stdout(f).spawn().expect("dns-sd");
        std::thread::sleep(Duration::from_secs(4));
        let _ = c.kill();
        let _ = c.wait();
        std::fs::read_to_string(&out).unwrap_or_default()
    };
    eprintln!("{:?}", lines.lock().unwrap());
    for (inst, ty) in [("TetherlyCheck", "_airplay._tcp"), ("02AABBCCDDEE@TetherlyCheck", "_raop._tcp")] {
        let l = run(&["-L", inst, ty, "local"]);
        eprintln!("{l}");
        let host = l.split("can be reached at ").nth(1).and_then(|x| x.split(':').next()).expect("instance resolved").trim_end_matches('.').to_string();
        let g = run(&["-G", "v4", &host]);
        eprintln!("{g}");
        assert!(g.lines().any(|x| x.contains(&host) && x.split_whitespace().any(|w| w.parse::<std::net::Ipv4Addr>().is_ok())), "{host} has no A record");
    }
    drop(adv);
}

/// Audio stream 96 end to end: CBC-encrypted AAC-ELD from the fake phone is decoded, volume
/// SET_PARAMETER changes the gain, FLUSH drops what came before its sequence number.
#[test]
fn audio_stream_volume_and_flush() {
    let (_sum, _seen) = with_receiver(loopback_config(), |port, _rx, _seen, cap| {
        let mut c = Rtsp::connect(port);
        let (sk, _t) = handshake(&mut c, vec![]);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(96, None)]));
        let a = r["streams"].as_array().unwrap()[0].as_dictionary().unwrap();
        let data_port = a["dataPort"].as_unsigned_integer().unwrap() as u16;
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut enc = EldEncoder::new();
        let mut seq = 0u16;
        let send = |enc: &mut EldEncoder, seq: &mut u16, f: usize| {
            if let Some(mut au) = enc.encode(&tone(f * 480, 8000.0)) {
                airplay_windows::audio::encrypt(&sk, &[3; 16], &mut au);
                let mut d = vec![0x80, 0x60];
                d.extend_from_slice(&seq.to_be_bytes());
                d.extend_from_slice(&(*seq as u32 * 480).to_be_bytes());
                d.extend_from_slice(&[0, 0, 0, 0]);
                d.extend_from_slice(&au);
                udp.send_to(&d, ("127.0.0.1", data_port)).unwrap();
                *seq += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let wait = |n: usize| {
            let end = Instant::now() + Duration::from_secs(10);
            while cap.lock().unwrap().audio.len() < n && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        for f in 0..20 {
            send(&mut enc, &mut seq, f);
        }
        wait(10);
        assert!(cap.lock().unwrap().audio.iter().all(|(_, g)| *g == 1.0));
        assert_eq!(c.call("SET_PARAMETER", "rtsp://127.0.0.1/1", "text/parameters", b"volume: -20.000000\r\n".to_vec()).status, 200);
        let before = cap.lock().unwrap().audio.len();
        for f in 20..30 {
            send(&mut enc, &mut seq, f);
        }
        wait(before + 5);
        let last_gain = cap.lock().unwrap().audio.last().unwrap().1;
        assert!((last_gain - 0.1).abs() < 1e-4, "{last_gain}");
        // FLUSH ahead of what is sent: the next packets are dropped until that sequence
        let flush_at = seq + 5;
        let r = {
            c.cseq += 1;
            let req = airplay_windows::protocol::rtsp::Request {
                method: "FLUSH".into(),
                uri: "rtsp://127.0.0.1/1".into(),
                proto: "RTSP/1.0".into(),
                headers: vec![("CSeq".into(), c.cseq.to_string()), ("RTP-Info".into(), format!("seq={flush_at};rtptime=0"))],
                body: Vec::new(),
            };
            c.sock.write_all(&req.encode()).unwrap();
            let mut buf = Vec::new();
            airplay_windows::protocol::rtsp::read_response(&mut c.sock, &mut buf).unwrap().unwrap()
        };
        assert_eq!(r.status, 200);
        let before = cap.lock().unwrap().audio.len();
        for f in 30..45 {
            send(&mut enc, &mut seq, f);
        }
        wait(before + 5);
        let got = cap.lock().unwrap();
        assert_eq!(got.flushes, 1);
        let after = got.audio.len() - before;
        assert!((5..=10).contains(&after), "packets before seq {flush_at} were dropped ({after} played)");
        assert!(got.audio.iter().all(|(s, _)| s.len() == 960));
    });
}

/// Audio off while mirroring: the phone's audio stream is declined, never drained, so the phone
/// keeps its sound; a SETUP that also carries the video still succeeds without the audio.
#[test]
fn audio_off_declines_the_audio_stream() {
    let cfg = Config { play_audio: false, no_audio: airplay_windows::server::NoAudio::Refuse, ..loopback_config() };
    with_receiver(cfg, |port, _rx, _seen, _cap| {
        let mut c = Rtsp::connect(port);
        let _ = handshake(&mut c, vec![]);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(7))]));
        assert_eq!(r["streams"].as_array().unwrap().len(), 1);
        let r = c.call("SETUP", "rtsp://127.0.0.1/1", BPLIST, plistv::dict_binary(streams(&[(96, None)])));
        assert_eq!(r.status, 453);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(8)), (96, None)]));
        let types: Vec<_> = r["streams"].as_array().unwrap().iter().map(|s| s.as_dictionary().unwrap()["type"].as_unsigned_integer()).collect();
        assert_eq!(types, vec![Some(110)]);
    });
}

/// The default with audio off (Omit): SETUP 96 is answered 200 with no audio entry, as often as
/// the phone re-sends it, and the video port stays the same.
#[test]
fn audio_off_by_default_takes_and_drops_the_audio_stream() {
    // iOS will not mirror without its audio part, so audio off still takes the stream (and drops it)
    let cfg = Config { play_audio: false, ..loopback_config() };
    with_receiver(cfg, |port, _rx, _seen, _cap| {
        let mut c = Rtsp::connect(port);
        let _ = handshake(&mut c, vec![]);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(7))]));
        let data_port = r["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer();
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(96, None)]));
        let st = r["streams"].as_array().unwrap();
        assert_eq!(st.len(), 1);
        assert_eq!(st[0].as_dictionary().unwrap()["type"].as_unsigned_integer(), Some(96));
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", streams(&[(110, Some(8))]));
        assert_eq!(r["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer(), data_port);
    });
}
