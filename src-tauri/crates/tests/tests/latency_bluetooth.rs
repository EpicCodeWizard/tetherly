//! Host-only latency benches for the Bluetooth cells (latency pass 2026-12). No radio: each bench
//! times the PC's own CPU work and queueing on one hot path, so the numbers are what the PC adds
//! on top of the air time (one or more BLE connection intervals of 7.5 to 60 ms).
//!
//! - remote control: input event -> coalescer -> HID report bytes ready for the notify call, and
//!   the WinRT buffer the notify call needs;
//! - notifications: ANCS Notification Source bytes -> Control Point write ready, and the Data
//!   Source response (whole and fragmented to the ATT MTU) -> toast command ready;
//! - media: AMS Entity Update -> parsed, applied and published to the SMTC waker;
//! - phone: HFP AT bytes -> parsed lines, and a call action -> AT command bytes;
//! - data link carrier: bytes -> ATT-MTU chunks -> reassembled stream (a proxy of the chunking in
//!   `datalink::transport::Bluetooth`), and the WinRT buffer copies on each chunk.
//!
//! Only public APIs that existed before this pass are used, so the file also builds against the
//! pre-pass tree for A/B runs.
//!
//! Run: `cargo test --release -p tetherly-tests --features remote,notifications,phone,speaker --test latency_bluetooth -- --ignored --nocapture --test-threads=1`
#![cfg(windows)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const N: usize = 20_000;

fn stats(label: &str, mut us: Vec<f64>) {
    assert!(!us.is_empty(), "{label}: no samples");
    us.sort_by(|a, b| a.total_cmp(b));
    let p = |q: f64| us[((us.len() as f64 - 1.0) * q).round() as usize];
    println!(
        "{label}: n={} p50={:.2}us p95={:.2}us p99={:.2}us max={:.2}us",
        us.len(),
        p(0.50),
        p(0.95),
        p(0.99),
        us[us.len() - 1]
    );
}

fn micros(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

/// Times `f` `n` times after a short warm-up.
fn time_each(label: &str, n: usize, mut f: impl FnMut(usize)) {
    for i in 0..n / 10 {
        f(i);
    }
    let mut us = Vec::with_capacity(n);
    for i in 0..n {
        let t = Instant::now();
        f(i);
        us.push(micros(t.elapsed()));
    }
    stats(label, us);
}

// ------------------------------------------------------------------ remote control (BLE HID)

mod hid {
    use super::*;
    use remote_control_windows::hid::{Coalescer, Encoder, InputEvent, KeyId, MouseButton};

    fn fresh() -> (Encoder, Coalescer) {
        let enc = Encoder::new(true);
        let mut c = Coalescer::new(128);
        c.set_scroll_steps(80, 200);
        c.set_hires(true, true);
        (enc, c)
    }

    #[test]
    #[ignore = "bench"]
    fn bench_hid_input_to_report() {
        let (mut enc, mut c) = fresh();
        time_each("hid pointer move -> report bytes", N, |i| {
            let at = Instant::now();
            c.push_event_at(&mut enc, InputEvent::MouseMove { dx: (i % 7) as i32 - 3, dy: 2 }, at);
            let (r, _) = c.drain_tick_timed(&enc).expect("a report");
            std::hint::black_box(r.payload);
        });
        let (mut enc, mut c) = fresh();
        time_each("hid wheel delta 120 -> report bytes", N, |i| {
            let at = Instant::now();
            let d = if i % 2 == 0 { 120 } else { -120 };
            c.push_event_at(&mut enc, InputEvent::WheelDelta(d), at);
            // a notch at 8x is 12 fine units, capped at 16 per report: one report
            while let Some((r, _)) = c.drain_tick_timed(&enc) {
                std::hint::black_box(r.payload);
            }
        });
        let (mut enc, mut c) = fresh();
        let k = KeyId::new(0x41, false);
        time_each("hid key down+up -> 2 report bytes", N, |_| {
            let at = Instant::now();
            c.push_event_at(&mut enc, InputEvent::KeyDown(k), at);
            c.push_event_at(&mut enc, InputEvent::KeyUp(k), at);
            let a = c.drain_tick_timed(&enc).expect("down");
            let b = c.drain_tick_timed(&enc).expect("up");
            std::hint::black_box((a.0.payload, b.0.payload));
        });
        let (mut enc, mut c) = fresh();
        time_each("hid click (down, up) -> 2 report bytes", N, |_| {
            let at = Instant::now();
            c.push_event_at(&mut enc, InputEvent::MouseButtonDown(MouseButton::Left), at);
            c.push_event_at(&mut enc, InputEvent::MouseButtonUp(MouseButton::Left), at);
            let a = c.drain_tick_timed(&enc).expect("down");
            let b = c.drain_tick_timed(&enc).expect("up");
            std::hint::black_box((a.0.payload, b.0.payload));
        });
    }

    /// The batching policy, not a timing: what one credit (one connection interval) carries.
    #[test]
    fn hid_coalescing_policy() {
        let (mut enc, mut c) = fresh();
        let t0 = Instant::now();
        // a 1000 Hz mouse during one 15 ms interval
        for _ in 0..15 {
            c.push_event_at(&mut enc, InputEvent::MouseMove { dx: 1, dy: -1 }, t0);
        }
        let (r, at) = c.drain_tick_timed(&enc).expect("one report");
        assert!(c.drain_tick_timed(&enc).is_none(), "15 moves between credits fold into one report");
        assert_eq!(at, Some(t0), "the report keeps its earliest input time");
        let dx = i16::from_le_bytes([r.payload[1], r.payload[2]]);
        assert_eq!(dx, 15, "no motion lost");

        // a fast touchpad flick: 6 notches at once go out 2 per report (16 fine units at 8x)
        let (mut enc, mut c) = fresh();
        for _ in 0..6 {
            c.push_event_at(&mut enc, InputEvent::WheelDelta(120), t0);
        }
        let mut reports = 0;
        while c.drain_tick_timed(&enc).is_some() {
            reports += 1;
        }
        println!("hid policy: 15 moves -> 1 report; a 6-notch flick -> {reports} reports");
        assert!(reports >= 2, "a flick is spread over reports");
    }
}

// ---------------------------------------------------------------- WinRT buffers (every notify)

mod buffers {
    use super::*;
    use windows_mic::Storage::Streams::{DataReader, DataWriter, IBuffer};

    // the pre-pass helpers, kept here as the reference for the A/B
    fn reference_from(bytes: &[u8]) -> IBuffer {
        let w = DataWriter::new().unwrap();
        w.WriteBytes(bytes).unwrap();
        w.DetachBuffer().unwrap()
    }
    fn reference_to(b: &IBuffer) -> Vec<u8> {
        let r = DataReader::FromBuffer(b).unwrap();
        let mut out = vec![0u8; r.UnconsumedBufferLength().unwrap() as usize];
        r.ReadBytes(&mut out).unwrap();
        out
    }

    #[test]
    #[ignore = "bench"]
    fn bench_winrt_buffers() {
        bluetooth::com::init_mta().expect("MTA");
        let report = [0x02u8, 0, 1, 0, 2, 0, 0, 0];
        let chunk = vec![0x5Au8; 182];
        for round in 0..2 {
            time_each(&format!("[{round}] buffer_from_bytes 8 B (HID report)"), N, |_| {
                std::hint::black_box(bluetooth::com::buffer_from_bytes(&report).unwrap());
            });
            time_each(&format!("[{round}] reference DataWriter 8 B"), N, |_| {
                std::hint::black_box(reference_from(&report));
            });
            time_each(&format!("[{round}] buffer_from_bytes 182 B (chunk)"), N, |_| {
                std::hint::black_box(bluetooth::com::buffer_from_bytes(&chunk).unwrap());
            });
            let b = bluetooth::com::buffer_from_bytes(&chunk).unwrap();
            time_each(&format!("[{round}] bytes_from_buffer 182 B (notification)"), N, |_| {
                std::hint::black_box(bluetooth::com::bytes_from_buffer(&b).unwrap());
            });
            time_each(&format!("[{round}] reference DataReader 182 B"), N, |_| {
                std::hint::black_box(reference_to(&b));
            });
        }
    }

    #[test]
    fn buffers_round_trip() {
        bluetooth::com::init_mta().expect("MTA");
        for n in [0usize, 1, 8, 20, 182, 512] {
            let v: Vec<u8> = (0..n).map(|i| i as u8).collect();
            let b = bluetooth::com::buffer_from_bytes(&v).unwrap();
            assert_eq!(b.Length().unwrap() as usize, n);
            assert_eq!(bluetooth::com::bytes_from_buffer(&b).unwrap(), v);
            assert_eq!(reference_to(&b), v, "readable by DataReader");
            assert_eq!(bluetooth::com::bytes_from_buffer(&reference_from(&v)).unwrap(), v);
        }
    }
}

// ------------------------------------------------------------------------ notifications (ANCS)

mod ancs {
    use super::*;
    use notifications_ios::config::{ConfigFile, Settings};
    use notifications_ios::engine::{Engine, SessionState, ToastCommand};

    fn settings() -> Settings {
        // what `Settings::resolve` gives with no flags and no file
        let _ = ConfigFile::default();
        Settings {
            json: false,
            replay: false,
            quiet_modify: false,
            dismiss_sends_negative: false,
            show_silent: false,
            redact: false,
            max_title_len: 255,
            max_subtitle_len: 255,
            max_message_len: 4096,
            icon_map_path: "app-icons.json".into(),
            fetch_icons: true,
            icon_corner_percent: 18,
            group_by_app: false,
            allow_app: vec![],
            deny_app: vec![],
            allow_category: vec![],
            deny_category: vec![],
            verbose: 0,
            notifications: true,
            media: Default::default(),
            icon_wait_ms: 5000,
            presenter: Default::default(),
            overlay: Default::default(),
            app_name_cache: true,
        }
    }

    fn engine() -> Engine {
        let mut s = SessionState::new();
        s.app_cache.insert("com.apple.MobileSMS", "Messages");
        Engine::new(settings(), s)
    }

    fn source(uid: u32) -> [u8; 8] {
        let u = uid.to_le_bytes();
        // Added, social, count 1
        [0x00, 0x00, 0x04, 0x01, u[0], u[1], u[2], u[3]]
    }

    /// A full Get Notification Attributes response with a realistic message.
    fn response(uid: u32) -> Vec<u8> {
        let mut b = vec![0x00];
        b.extend_from_slice(&uid.to_le_bytes());
        let attrs: [(u8, &str); 8] = [
            (0, "com.apple.MobileSMS"),
            (1, "Alex"),
            (2, ""),
            (3, "Running ten minutes late, the train is stuck outside the station. Order for me?"),
            (4, "82"),
            (5, "20261209T101500"),
            (6, ""),
            (7, "Clear"),
        ];
        for (id, v) in attrs {
            b.push(id);
            b.extend_from_slice(&(v.len() as u16).to_le_bytes());
            b.extend_from_slice(v.as_bytes());
        }
        b
    }

    fn shows(cmds: &[ToastCommand]) -> bool {
        cmds.iter().any(|t| matches!(t, ToastCommand::Show { .. }))
    }

    #[test]
    #[ignore = "bench"]
    fn bench_ancs_source_to_toast() {
        let mut eng = engine();
        let mut uid = 1u32;
        let mut write_us = Vec::with_capacity(N);
        let mut toast_us = Vec::with_capacity(N);
        let mut frag_us: Vec<(usize, Vec<f64>)> = [20usize, 182, 509].iter().map(|m| (*m, Vec::with_capacity(N))).collect();
        for i in 0..N + N / 10 {
            uid += 1;
            let t = Instant::now();
            let a = eng.on_notification_source(&source(uid));
            let w = a.write.expect("a Get Notification Attributes write");
            std::hint::black_box(w);
            let t_write = t.elapsed();
            eng.on_command_written();
            let body = response(uid);
            let warm = i >= N / 10;
            // whole response in one notification (ATT MTU 512)
            if i % 4 != 3 {
                let t = Instant::now();
                let a = eng.on_data_source(&body);
                let el = t.elapsed();
                assert!(a.response_complete && shows(&a.toasts));
                if warm {
                    toast_us.push(micros(el));
                }
            } else {
                // fragmented as the phone sends it at a smaller MTU
                let k = (i / 4) % 3;
                let m = frag_us[k].0;
                let t = Instant::now();
                let mut done = false;
                for part in body.chunks(m) {
                    let a = eng.on_data_source(part);
                    done |= a.response_complete && shows(&a.toasts);
                }
                let el = t.elapsed();
                assert!(done);
                if warm {
                    frag_us[k].1.push(micros(el));
                }
            }
            if warm {
                write_us.push(micros(t_write));
            }
        }
        stats("ancs notification source -> control point write ready", write_us);
        stats("ancs data source response (1 notification) -> toast command ready", toast_us);
        for (m, us) in frag_us {
            stats(&format!("ancs data source response in {m} B fragments -> toast command ready"), us);
        }
    }
}

// ------------------------------------------------------------------------------- media (AMS)

mod ams {
    use super::*;
    use bluetooth::ancs::ams_link::{AmsChar, AmsTransport, Characteristics, GattError, WriteMode};
    use media_ios::ams::client::{AmsHub, HubConfig};

    struct Quiet;
    impl AmsTransport for Quiet {
        fn characteristics(&self) -> Characteristics {
            Characteristics::all()
        }
        fn enable_notifications(&self, _ch: AmsChar) -> Result<(), GattError> {
            Ok(())
        }
        fn write(&self, _ch: AmsChar, _data: &[u8], _mode: WriteMode) -> Result<Instant, GattError> {
            Ok(Instant::now())
        }
        fn read(&self, _ch: AmsChar) -> Result<Vec<u8>, GattError> {
            Ok(Vec::new())
        }
        fn mtu(&self) -> u16 {
            185
        }
    }

    #[test]
    #[ignore = "bench"]
    fn bench_ams_entity_update_to_published() {
        let hub = AmsHub::new(HubConfig::default());
        let epoch = hub.begin_connection();
        hub.attach(Arc::new(Quiet), None, epoch).expect("attach");
        let woken = Arc::new(AtomicU64::new(0));
        let w = woken.clone();
        hub.add_waker(move || {
            w.fetch_add(1, Ordering::Relaxed);
        });
        let titles: Vec<Vec<u8>> = (0..64)
            .map(|i| {
                let mut p = vec![2, 2, 0];
                p.extend_from_slice(format!("Track number {i} (Remastered 2026)").as_bytes());
                p
            })
            .collect();
        time_each("ams entity update (track title) -> published + waker", N, |i| {
            hub.on_notify(AmsChar::EntityUpdate, &titles[i % titles.len()], Instant::now());
        });
        time_each("ams entity update (playback info) -> published + waker", N, |i| {
            let p = format!("{},1.0,{}.25", i % 2, i % 300);
            let mut b = vec![0, 1, 0];
            b.extend_from_slice(p.as_bytes());
            hub.on_notify(AmsChar::EntityUpdate, &b, Instant::now());
        });
        assert!(woken.load(Ordering::Relaxed) > 0, "the SMTC waker ran");
        hub.shutdown();
    }
}

// ------------------------------------------------------------------------------ phone (HFP AT)

mod hfp {
    use super::*;
    use phone_windows::profile::at::{cmd, AtLine, AtParser};

    #[test]
    #[ignore = "bench"]
    fn bench_hfp_at() {
        let mut p = AtParser::new();
        let lines: [&[u8]; 4] = [b"\r\nRING\r\n", b"\r\n+CLIP: \"+15551234567\",145,,,\"Alex\"\r\n", b"\r\n+CIEV: 2,1\r\n", b"\r\nOK\r\n"];
        time_each("hfp AT bytes (1 line) -> parsed", N, |i| {
            let out = p.push(lines[i % lines.len()]);
            assert_eq!(out.len(), 1);
            std::hint::black_box(out);
        });
        // a +CLCC reply split across RFCOMM reads
        let clcc = b"\r\n+CLCC: 1,1,4,0,0,\"+15551234567\",145\r\n\r\nOK\r\n";
        time_each("hfp AT +CLCC reply in 3 reads -> parsed", N, |_| {
            let mut n = 0;
            for part in clcc.chunks(17) {
                n += p.push(part).len();
            }
            assert_eq!(n, 2);
        });
        time_each("hfp call action (answer, hang up, dial) -> AT bytes", N, |i| {
            let b = match i % 3 {
                0 => cmd::answer(),
                1 => cmd::chup(),
                _ => cmd::dial("+15551234567"),
            };
            std::hint::black_box(b);
        });
        assert!(matches!(p.push(b"\r\nERROR\r\n").as_slice(), [AtLine::Error]));
    }
}

// ------------------------------------------------------------- data link carrier (BLE chunking)

mod chunker {
    use super::*;

    /// What `datalink::transport::Bluetooth` does per write: read up to MTU - 3 bytes from the
    /// duplex, copy them into a fresh `Vec`, hand it to the writer thread; the receive side
    /// appends each notification to the stream in order.
    fn round_trip(data: &[u8], mtu: usize, out: &mut Vec<u8>) -> usize {
        let chunk = mtu.max(23) - 3;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let mut n = 0;
        let mut it = data.chunks(chunk);
        loop {
            match it.next() {
                Some(c) => {
                    tx.send(c.to_vec()).unwrap();
                    n += 1;
                }
                None => break,
            }
            while let Ok(c) = rx.try_recv() {
                out.extend_from_slice(&c);
            }
        }
        drop(tx);
        while let Ok(c) = rx.recv() {
            out.extend_from_slice(&c);
        }
        n
    }

    #[test]
    #[ignore = "bench"]
    fn bench_ble_chunker() {
        let data: Vec<u8> = (0..64 * 1024).map(|i| (i * 31 % 251) as u8).collect();
        for mtu in [23usize, 185, 247, 517] {
            let mut out = Vec::with_capacity(data.len());
            let mut chunks = 0;
            let mut per_chunk = Vec::with_capacity(400);
            for _ in 0..400 {
                out.clear();
                let t = Instant::now();
                chunks = round_trip(&data, mtu, &mut out);
                per_chunk.push(micros(t.elapsed()) / chunks as f64);
            }
            assert_eq!(out, data);
            stats(&format!("ble chunker mtu {mtu}: 64 KiB -> {chunks} chunks -> reassembled, per chunk"), per_chunk);
        }
    }

    #[test]
    fn chunker_round_trip_is_exact() {
        let data: Vec<u8> = (0..5000).map(|i| i as u8).collect();
        for mtu in [0usize, 23, 24, 185, 517] {
            let mut out = Vec::new();
            round_trip(&data, mtu, &mut out);
            assert_eq!(out, data);
        }
    }
}
