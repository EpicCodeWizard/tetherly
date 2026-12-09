//! End to end on the GPU: a fake phone on 127.0.0.1 encrypts a real H.264 / HEVC recording
//! with the session's key schedule, the receiver decrypts it in place and feeds the shared
//! NVDEC decoder, and the screen mirror's presenter (offscreen, inline) shows every picture.
//! Skips without an NVIDIA GPU.

use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use airplay_windows::protocol::mirror::{CodecConfig, StreamFormat, build};
use airplay_windows::protocol::{keys, plistv};
use airplay_windows::server::{self, Event, FrameInfo, VideoFactory, VideoSink};
use airplay_windows::video::{GpuVideo, VideoOptions};
use plist::Value;
use tetherly_tests::airplay::*;

#[derive(Default, Debug)]
struct Result_ {
    frames: u64,
    presented: u64,
    errors: u64,
    readback: Option<(usize, u32, u32, u64)>,
    /// The sink was dropped (end of stream).
    done: bool,
    codec_errors: Vec<String>,
    /// Wall time of each `frame` call: decrypted access unit to picture presented (inline).
    frame_us: Vec<f64>,
}

/// GpuVideo plus what the test reads after the stream ends (on the read thread).
struct Probe {
    v: GpuVideo,
    out: Arc<Mutex<Result_>>,
    frame_us: Vec<f64>,
    frames: u64,
    errors: Vec<String>,
}

impl VideoSink for Probe {
    fn codec(&mut self, cfg: &CodecConfig, fmt: StreamFormat) -> Result<(), String> {
        let r = self.v.codec(cfg, fmt);
        if let Err(e) = &r {
            self.errors.push(e.clone());
        }
        r
    }
    fn frame(&mut self, annexb: &[u8], starts: &[u32], info: &FrameInfo) {
        let t = Instant::now();
        self.v.frame(annexb, starts, info);
        self.frame_us.push(t.elapsed().as_secs_f64() * 1e6);
        self.frames += 1;
        self.out.lock().unwrap().frames = self.frames;
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let rb = self.v.readback().map(|(d, w, h)| {
            let nonblack = d.iter().take((w * h) as usize).filter(|&&y| y > 20).count() as u64;
            (d.len(), w, h, nonblack)
        });
        let mut o = self.out.lock().unwrap();
        o.frames = self.frames;
        o.presented = self.v.presented();
        o.errors = self.v.decode_errors();
        o.readback = rb;
        o.codec_errors = std::mem::take(&mut self.errors);
        o.frame_us = std::mem::take(&mut self.frame_us);
        o.done = true;
    }
}

fn run_stream(file: &str, hevc: bool, aus: usize, w: f32, h: f32) -> Option<Result_> {
    // TETHERLY_TEST_PREF=cpu|gpu|auto: the "Hardware acceleration" setting for the run
    if let Ok(p) = std::env::var("TETHERLY_TEST_PREF") {
        gpu::set_pref(gpu::Pref::from_key(&p));
    }
    if let Err(e) = airplay_windows::video::decoder_available() {
        eprintln!("skipped: {e}");
        return None;
    }
    let es = std::fs::read(data(file)).unwrap();
    let stream = phone_stream(&es, hevc, aus);
    let out = Arc::new(Mutex::new(Result_::default()));
    let o2 = out.clone();
    let vopts = VideoOptions { show_window: false, inline_present: true, gpu_ordinal: 0, hot_thread: false };
    let video: VideoFactory = Arc::new(move || {
        Box::new(Probe { v: GpuVideo::new(vopts, Arc::new(|l: &str| eprintln!("{l}"))), out: o2.clone(), frame_us: Vec::new(), frames: 0, errors: Vec::new() })
    });
    let cfg = loopback_config();
    let stop = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<Event>();
    let tx = Mutex::new(tx);
    std::thread::scope(|s| {
        let server = s.spawn(|| {
            let ev = |e: Event| {
                let _ = tx.lock().unwrap().send(e);
            };
            server::run(&cfg, &stop, video, None, &ev)
        });
        let port = loop {
            match rx.recv_timeout(Duration::from_secs(10)).expect("receiver did not start") {
                Event::Listening { rtsp_port } => break rtsp_port,
                _ => continue,
            }
        };
        let mut c = Rtsp::connect(port);
        let (keymsg, ekey, aes) = fairplay_vectors().swap_remove(0);
        c.call("POST", "/fp-setup", "application/octet-stream", vec![0x46, 0x50, 0x4c, 0x59, 3, 1, 1, 0, 0, 0, 0, 4, 2, 0, keymsg[12], 0xbb]);
        c.call("POST", "/fp-setup", "application/octet-stream", keymsg);
        c.plist("SETUP", "rtsp://127.0.0.1/1", plistv::dict(vec![("ekey", Value::Data(ekey)), ("eiv", Value::Data(vec![1; 16]))]));
        let id = 0xdead_beef_u64;
        let st = Value::Array(vec![Value::Dictionary(plistv::dict(vec![("type", Value::Integer(110.into())), ("streamConnectionID", Value::Integer(id.into()))]))]);
        let r = c.plist("SETUP", "rtsp://127.0.0.1/1", plistv::dict(vec![("streams", st)]));
        let port = r["streams"].as_array().unwrap()[0].as_dictionary().unwrap()["dataPort"].as_unsigned_integer().unwrap() as u16;
        let (k, iv) = keys::stream_key_iv(&aes, id);
        let mut d = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut snd = build::Sender::new(&k, &iv);
        let p = &stream.params;
        let codec = if hevc { build::hvc1_entry(&p[0], &p[1], &p[2]) } else { build::avcc(&p[0], &p[1]) };
        d.write_all(&build::codec_packet(&codec, hevc, w, h)).unwrap();
        for (i, au) in stream.access_units.iter().enumerate() {
            let nals: Vec<&[u8]> = au.iter().map(|v| &v[..]).collect();
            d.write_all(&snd.video_packet(&build::length_prefixed(&nals), i as u64, i == 0)).unwrap();
        }
        d.flush().unwrap();
        // the inline presenter shows each picture inside the read loop; wait for the last
        let want = stream.access_units.len() as u64;
        let deadline = Instant::now() + Duration::from_secs(30);
        while out.lock().unwrap().frames < want && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(d);
        assert_eq!(c.call("TEARDOWN", "rtsp://127.0.0.1/1", "", Vec::new()).status, 200);
        while !out.lock().unwrap().done && Instant::now() < deadline + Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap().unwrap();
    });
    let r = std::mem::take(&mut *out.lock().unwrap());
    let mut us = r.frame_us.clone();
    us.sort_by(f64::total_cmp);
    if !us.is_empty() {
        eprintln!(
            "{file}: {} frames, {} presented, decode+present per frame median {:.0} us, p95 {:.0} us (inline, offscreen)",
            r.frames,
            r.presented,
            us[us.len() / 2],
            us[us.len() * 95 / 100]
        );
    }
    Some(r)
}

#[test]
fn h264_recording_through_nvdec_and_presenter() {
    let Some(r) = run_stream("camera/1080p60_4slice_aud.h264", false, 90, 1920.0, 1080.0) else { return };
    assert!(r.codec_errors.is_empty(), "{:?}", r.codec_errors);
    assert_eq!(r.frames, 90);
    assert_eq!(r.presented, 90, "every picture is shown in decode order");
    assert_eq!(r.errors, 0);
    let (len, w, h, nonblack) = r.readback.expect("readback");
    assert_eq!((w, h), (1920, 1080));
    assert_eq!(len, (w * h * 3 / 2) as usize);
    assert!(nonblack > (w * h / 20) as u64, "the picture has content");
}

#[test]
fn hevc_recording_through_nvdec_and_presenter() {
    let Some(r) = run_stream("camera/1080p60_hevc_aud.hevc", true, 90, 1920.0, 1080.0) else { return };
    assert!(r.codec_errors.is_empty(), "{:?}", r.codec_errors);
    assert_eq!(r.frames, 90);
    assert_eq!(r.presented, 90);
    assert_eq!(r.errors, 0);
    let (_, w, h, nonblack) = r.readback.expect("readback");
    assert_eq!((w, h), (1920, 1080));
    assert!(nonblack > (w * h / 20) as u64);
}

/// Screen off (pausing codec packet): the window goes black; the phone's next parameter sets
/// and keyframe bring the picture back. Driven directly, on this thread.
#[test]
fn screen_off_shows_black_then_video_returns() {
    use airplay_windows::protocol::mirror::{self, Codec};
    if let Err(e) = airplay_windows::video::decoder_available() {
        eprintln!("skipped: {e}");
        return;
    }
    for (file, hevc) in [("camera/1080p60_4slice_aud.h264", false), ("camera/1080p60_hevc_aud.hevc", true)] {
        let es = std::fs::read(data(file)).unwrap();
        let st = phone_stream(&es, hevc, 6);
        let p = &st.params;
        let codec = if hevc { build::hvc1_entry(&p[0], &p[1], &p[2]) } else { build::avcc(&p[0], &p[1]) };
        let cfg = mirror::parse_codec_payload(&codec).unwrap();
        assert_eq!(cfg.codec, if hevc { Codec::Hevc } else { Codec::H264 });
        let fmt = StreamFormat { width: 1920, height: 1080, ..Default::default() };
        let mut v = GpuVideo::new(VideoOptions { show_window: false, inline_present: true, gpu_ordinal: 0, hot_thread: false }, Arc::new(|l: &str| eprintln!("{l}")));
        let mut seq = 0u64;
        let mut feed = |v: &mut GpuVideo, aus: &[Vec<Vec<u8>>]| {
            for (i, au) in aus.iter().enumerate() {
                let nals: Vec<&[u8]> = au.iter().map(|x| &x[..]).collect();
                let mut b = build::length_prefixed(&nals);
                let mut starts = Vec::new();
                let n = mirror::annexb_in_place(&mut b, cfg.codec, &mut starts).unwrap();
                let info = FrameInfo { seq, keyframe: n.keyframe || i == 0, bytes: b.len(), ..Default::default() };
                seq += 1;
                v.frame(&b, &starts, &info);
            }
        };
        let luma = |v: &mut GpuVideo| {
            let (d, w, h) = v.readback().expect("readback");
            let y = &d[..(w * h) as usize];
            (y.iter().map(|&x| x as u64).sum::<u64>() / y.len() as u64, w, h)
        };
        v.codec(&cfg, fmt).unwrap();
        feed(&mut v, &st.access_units);
        let (bright, w, _) = luma(&mut v);
        assert_eq!(w, 1920);
        let shown = v.presented();
        v.paused(true);
        let (dark, w, h) = luma(&mut v);
        assert!(v.presented() > shown, "{file}: the black picture was presented");
        assert!(dark <= 20 && w <= 256 && h <= 256, "{file}: black, got mean luma {dark} at {w}x{h}");
        // a second pause notice changes nothing; a non-keyframe while black is held back
        v.paused(true);
        // wake: the phone's codec packet, then its keyframe
        v.codec(&cfg, fmt).unwrap();
        feed(&mut v, &st.access_units);
        let (again, w, _) = luma(&mut v);
        assert_eq!(w, 1920);
        assert!(again.abs_diff(bright) <= 2, "{file}: the picture is back ({again} vs {bright})");
        assert_eq!(v.decode_errors(), 0, "{file}");
    }
}
