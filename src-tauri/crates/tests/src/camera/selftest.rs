//! --self-test: unit tests always; integration tests when their prerequisites exist, else SKIP.

use camera_ios::info;
use super::windows;
use camera_windows::assembler::{Assembler, Ctx};
use camera_windows::clock_sync::{MinRttFilter, ntp_sample};
use camera_windows::frame_types::*;
use camera_windows::nal_scan::*;
use camera_windows::options::{BoundaryMode, Options};
use camera_windows::pipeline::Pipeline;
use camera_windows::sideband::{Sideband, wire};
use camera_windows::spsc::SpscRing;
use camera_windows::vcam::{
    self, DS_FILTER_CLSID, DS_SUFFIX, DsCamera, MF_SOURCE_CLSID, MF_SUFFIX, MfCamera, exe_dir,
    query_com_server,
};
use camera_windows::{arena::Arena, h264, net_guard, plist, usbmux};
use camera_ipc::{self as ipc, qpc};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};
use windows::Win32::System::Registry::{KEY_WOW64_32KEY, KEY_WOW64_64KEY};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum R {
    Pass,
    Fail,
    Skip,
}

static RESULTS: Mutex<Vec<(String, R, String)>> = Mutex::new(Vec::new());

fn record(name: &str, r: R, detail: &str) {
    RESULTS
        .lock()
        .unwrap()
        .push((name.into(), r, detail.into()));
    let tag = match r {
        R::Pass => "\x1b[32mPASS\x1b[0m",
        R::Fail => "\x1b[31mFAIL\x1b[0m",
        R::Skip => "\x1b[33mSKIP\x1b[0m",
    };
    info!(
        "  [{tag}] {name}{}{detail}",
        if detail.is_empty() { "" } else { "  -- " }
    );
}

fn check(name: &str, f: impl FnOnce() -> Result<String, String>) {
    match f() {
        Ok(d) => record(name, R::Pass, &d),
        Err(e) => record(name, R::Fail, &e),
    }
}

macro_rules! ensure {
    ($c:expr, $($m:tt)*) => { if !$c { return Err(format!($($m)*)); } };
}

/// Walks up from the exe, then tetherly-tests' data\camera, then tetherly\camera\testdata.
pub fn find_test_data(file: &str) -> Option<PathBuf> {
    let mut dir = exe_dir();
    for _ in 0..5 {
        let p = dir.join("testdata").join(file);
        if p.exists() {
            return Some(p);
        }
        if !dir.pop() {
            break;
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        root.join("data").join("camera").join(file),
        root.join(r"..\..\..\..\camera\testdata").join(file),
    ]
    .into_iter()
    .find(|p| p.exists())
}

pub fn test_plist_and_header() {
    check(
        "usbmux plist round-trip, header encoding, PortNumber byte-swap",
        || {
            let mut w = plist::Writer::default();
            w.kv("MessageType", "Connect")
                .kv_int("DeviceID", 7)
                .kv_int("PortNumber", usbmux::wire_port(22) as i64);
            w.kv("Data", plist::Node::Data(vec![0, 1, 2, 250, 251]))
                .kv("Flag", true)
                .kv("Esc", "a<b&c>\"'");
            let xml = w.finish();
            let n = plist::parse(xml.as_bytes()).ok_or("parse failed")?;
            ensure!(
                n.get_int("PortNumber") == Some(5632),
                "PortNumber 22 must go on the wire as 5632"
            );
            ensure!(
                usbmux::wire_port(22) == 5632 && usbmux::wire_port(7001) == 0x591B,
                "wirePort byte swap"
            );
            ensure!(n.get_int("DeviceID") == Some(7), "DeviceID");
            ensure!(n.get_int("Flag") == Some(1), "bool");
            let d = n.get_data("Data").ok_or("data")?;
            ensure!(d.len() == 5 && d[3] == 250, "data base64 round trip");
            ensure!(n.get_string("Esc") == Some("a<b&c>\"'"), "entity escaping");
            ensure!(
                usbmux::encode_header(100, 9) == [116, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 9, 0, 0, 0],
                "header must be LE {{16+len, 1, 8, tag}}"
            );
            let req = usbmux::CLIENT.request(
                "Connect",
                &[
                    ("DeviceID", 3),
                    ("PortNumber", usbmux::wire_port(7002) as i64),
                ],
            );
            let r = plist::parse(req.as_bytes()).ok_or("request parse")?;
            ensure!(
                r.get_string("ProgName").is_some()
                    && r.get_string("ClientVersionString").is_some()
                    && r.get_string("MessageType").is_some(),
                "every request carries MessageType, ClientVersionString, ProgName"
            );
            let reply = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!DOCTYPE plist><plist version=\"1.0\"><dict><key>DeviceList</key><array><dict><key>DeviceID</key><integer>4</integer><key>MessageType</key><string>Attached</string><key>Properties</key><dict><key>ConnectionType</key><string>USB</string><key>SerialNumber</key><string>00008110-AAA</string><key>ProductID</key><integer>4776</integer></dict></dict><dict><key>DeviceID</key><integer>9</integer><key>Properties</key><dict><key>ConnectionType</key><string>Network</string><key>SerialNumber</key><string>00008110-BBB</string></dict></dict></array></dict></plist>";
            let lr = plist::parse(reply.as_bytes()).ok_or("ListDevices reply parse")?;
            ensure!(
                lr.get("DeviceList").and_then(plist::Node::as_array).is_some_and(|l| l.len() == 2),
                "DeviceList array"
            );
            Ok(String::new())
        },
    );
}

pub fn test_usb_only() {
    check(
        "USB-only device selection (Wi-Fi-attached devices refused)",
        || {
            let dev = |id, u: &str, t: &str| usbmux::Device {
                device_id: id,
                udid: u.into(),
                connection_type: t.into(),
                ..Default::default()
            };
            let (usb, wifi) = (dev(4, "AAA", "USB"), dev(9, "BBB", "Network"));
            let e = usbmux::CLIENT.choose_device(std::slice::from_ref(&wifi), "", None)
                .err()
                .ok_or("a lone network device must be refused")?;
            ensure!(e.contains("network"), "error must say why: {e}");
            ensure!(
                usbmux::CLIENT.choose_device(&[wifi.clone(), usb.clone()], "BBB", None).is_err(),
                "explicit --udid of a network device must be refused"
            );
            ensure!(
                usbmux::CLIENT.choose_device(&[wifi.clone(), usb.clone()], "", None).map(|d| d.device_id)
                    == Ok(4),
                "USB device chosen, Wi-Fi ignored"
            );
            ensure!(
                usbmux::CLIENT.choose_device(&[usb.clone(), dev(5, "CCC", "USB")], "", None).is_err(),
                "two USB devices need --udid"
            );
            ensure!(
                usbmux::CLIENT.choose_device(&[usb, dev(5, "CCC", "USB")], "CCC", None)
                    .map(|d| d.device_id)
                    == Ok(5),
                "--udid picks"
            );
            Ok(String::new())
        },
    );
}

fn all_codes(f: FindStartCodeFn, b: &[u8]) -> Vec<usize> {
    let mut v = Vec::new();
    let mut i = 0;
    loop {
        let k = unsafe { f(b.as_ptr(), i, b.len()) };
        if k >= b.len() {
            break;
        }
        v.push(k);
        i = k + 1;
    }
    v
}

pub fn test_scanner() {
    check(
        "start-code scan: AVX2 == scalar (random, adversarial, every split offset)",
        || {
            let mut fns = vec![pick_scanner()];
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi1")
            {
                fns.push(find_start_code_avx2_step30 as FindStartCodeFn);
            }
            for fast in fns {
                scanner_case(fast)?;
            }
            Ok(String::new())
        },
    );
}

fn scanner_case(fast: FindStartCodeFn) -> Result<(), String> {
    {
        let mut rng = 1234u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for t in 0..400 {
            let n = 1 + (next() % 3000) as usize;
            let b: Vec<u8> = (0..n)
                .map(|_| {
                    let r = next() % 8;
                    if r < 4 {
                        0
                    } else if r < 6 {
                        1
                    } else {
                        next() as u8
                    }
                })
                .collect();
            ensure!(
                all_codes(fast, &b) == all_codes(find_start_code_scalar, &b),
                "mismatch on random buffer {t}"
            );
        }
        for off in 0..200 {
            let mut b = vec![0xAAu8; 260];
            b[off] = 0;
            b[off + 1] = 0;
            b[off + 2] = 1;
            ensure!(
                all_codes(fast, &b) == vec![off],
                "missed start code at offset {off}"
            );
            b[off + 2] = 2;
            ensure!(all_codes(fast, &b).is_empty(), "false positive at {off}");
        }
        let mut s = vec![0x55u8; 512];
        for p in [
            0, 7, 29, 30, 31, 32, 33, 61, 62, 63, 64, 100, 254, 255, 256, 400, 509,
        ] {
            s[p] = 0;
            s[p + 1] = 0;
            s[p + 2] = 1;
        }
        let r = all_codes(find_start_code_scalar, &s);
        for split in 1..s.len() {
            let mut got = Vec::new();
            let mut scan = 0;
            for end in [split, s.len()] {
                loop {
                    if end < scan + 3 {
                        break;
                    }
                    let k = unsafe { fast(s.as_ptr(), scan, end) };
                    if k >= end {
                        scan = end - 2;
                        break;
                    }
                    got.push(k);
                    scan = k + 3;
                }
            }
            ensure!(got == r, "straddling split at {split}");
        }
        Ok(())
    }
}

pub fn test_emulation_prevention() {
    check(
        "emulation prevention removal (incl. the frameId-1 SEI example)",
        || {
            let mut o = [0u8; 16];
            let n = h264::unescape(&[0, 0, 3, 1, 0, 0, 3, 0, 0, 0, 3, 3], &mut o);
            ensure!(o[..n] == [0, 0, 1, 0, 0, 0, 0, 0, 3], "generic unescape");
            let sei = [
                0x05, 0x14, 0xC4, 0x4E, 0x5F, 0x92, 0x7B, 0x3A, 0x4D, 0x1E, 0x9A, 0x6C, 0x2F, 0x81,
                0xD5, 0xB7, 0xE3, 0x48, 0x01, 0x00, 0x00, 0x03, 0x00, 0x80,
            ];
            let mut r = [0u8; 32];
            let m = h264::unescape(&sei, &mut r);
            let id = u32::from_le_bytes(r[18..22].try_into().unwrap());
            ensure!(
                m == 23 && id == 1 && r[22] == 0x80,
                "frameId 1 SEI must unescape to id 1"
            );
            Ok(String::new())
        },
    );
}

pub fn test_sps() {
    let name = "SPS/PPS parsing against known-good bitstreams (x264 1080p High, 720p Main)";
    let cases = [
        ("1080p60_4slice_aud.h264", 1920, 1080, 100u8),
        ("720p30_noaud.h264", 1280, 720, 77),
    ];
    let mut ran = 0;
    for (file, w, h, profile) in cases {
        let Some(p) = find_test_data(file) else {
            continue;
        };
        let r = (|| -> Result<(), String> {
            let mut b = std::fs::read(&p).map_err(|e| e.to_string())?;
            b.truncate(4096);
            let (mut found_sps, mut found_pps) = (false, false);
            let mut i = 0;
            loop {
                let s = unsafe { find_start_code_scalar(b.as_ptr(), i, b.len()) };
                if s + 4 >= b.len() {
                    break;
                }
                let t = b[s + 3] & 0x1F;
                let e = unsafe { find_start_code_scalar(b.as_ptr(), s + 3, b.len()) };
                let mut rb = [0u8; 600];
                let m = h264::unescape(&b[s + 4..s + 4 + (e - s - 4).min(500)], &mut rb);
                if t == NAL_SPS && !found_sps {
                    let sps = h264::parse_sps(&rb[..m]).ok_or("SPS parse failed")?;
                    ensure!(
                        sps.width == w && sps.height == h,
                        "SPS size {}x{}",
                        sps.width,
                        sps.height
                    );
                    ensure!(
                        sps.profile_idc == profile,
                        "profile_idc {}",
                        sps.profile_idc
                    );
                    ensure!(
                        sps.frame_mbs_only && sps.chroma_format_idc == 1,
                        "progressive 4:2:0"
                    );
                    found_sps = true;
                }
                if t == NAL_PPS && !found_pps {
                    ensure!(
                        h264::parse_pps(&rb[..m]).is_some_and(|p| p.sps_id == 0),
                        "PPS parse"
                    );
                    found_pps = true;
                }
                i = s + 3;
            }
            ensure!(found_sps && found_pps, "no SPS/PPS in the first 4 KB");
            Ok(())
        })();
        if let Err(e) = r {
            record(name, R::Fail, &e);
            return;
        }
        ran += 1;
    }
    if ran == 0 {
        record(name, R::Skip, "testdata/*.h264 not found");
    } else {
        record(name, R::Pass, &format!("{ran} streams"));
    }
}

struct SendPtr(*mut u8);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

pub fn test_seqlock() {
    check(
        "seqlock + triple buffering under concurrent read/write stress",
        || {
            let mut mem = vec![0u8; ipc::REGION_BYTES as usize + 64];
            let base = ((mem.as_mut_ptr() as usize + 63) & !63) as *mut u8;
            unsafe { ipc::init_region(base) };
            let bp = Arc::new(SendPtr(base));
            const BYTES: usize = 256 * 1024;
            let stop = Arc::new(AtomicBool::new(false));
            let (torn, reads, retries_total) = (
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicU64::new(0)),
            );
            std::thread::scope(|sc| {
                sc.spawn(|| {
                    let base = bp.0;
                    let h = unsafe { ipc::header(base) };
                    let mut f = 1u64;
                    while !stop.load(Relaxed) {
                        let slot = unsafe { ipc::pick_write_slot(h, base) };
                        let s = unsafe { ipc::slot_header(base, slot) };
                        ipc::begin_write(s);
                        unsafe {
                            std::ptr::write_bytes(ipc::slot_payload(base, slot), f as u8, BYTES)
                        };
                        s.frame_id.store(f, Relaxed);
                        s.width.store(512, Relaxed);
                        s.height.store(341, Relaxed);
                        s.stride_y.store(512, Relaxed);
                        s.stride_uv.store(512, Relaxed);
                        s.offset_uv.store(512 * 342, Relaxed);
                        ipc::end_write(s);
                        ipc::publish(h, slot, qpc::now());
                        f += 1;
                    }
                });
                for _ in 0..3 {
                    sc.spawn(|| {
                        let base = bp.0;
                        let h = unsafe { ipc::header(base) };
                        let mut buf = vec![0u8; BYTES];
                        let mut retries = 0u64;
                        while !stop.load(Relaxed) {
                            let mut fi = ipc::FrameInfo::default();
                            let ok = unsafe {
                                ipc::read_latest(
                                    h,
                                    base,
                                    &mut fi,
                                    |p, _| {
                                        std::ptr::copy_nonoverlapping(p, buf.as_mut_ptr(), BYTES)
                                    },
                                    Some(&mut retries),
                                )
                            };
                            if !ok {
                                continue;
                            }
                            reads.fetch_add(1, Relaxed);
                            let want = fi.frame_id as u8;
                            if (0..BYTES).step_by(4096).any(|i| buf[i] != want)
                                || buf[BYTES - 1] != want
                            {
                                torn.fetch_add(1, Relaxed);
                            }
                        }
                        retries_total.fetch_add(retries, Relaxed);
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(1500));
                stop.store(true, SeqCst);
            });
            ensure!(
                reads.load(Relaxed) > 1000,
                "too few reads: {}",
                reads.load(Relaxed)
            );
            ensure!(
                torn.load(Relaxed) == 0,
                "{} torn frames accepted",
                torn.load(Relaxed)
            );
            Ok(format!(
                "{} consistent reads, {} detected-and-retried, 0 torn",
                reads.load(Relaxed),
                retries_total.load(Relaxed)
            ))
        },
    );
}

pub fn test_spsc() {
    check(
        "SPSC ring producer/consumer stress (ordering, no loss, no duplication)",
        || {
            let ring = SpscRing::<u64, 256>::boxed();
            const N: u64 = 20_000_000;
            let (mut bad, mut got, mut expect) = (0u64, 0u64, 1u64);
            std::thread::scope(|sc| {
                sc.spawn(|| {
                    let mut i = 1;
                    while i <= N {
                        if ring.push(i) {
                            i += 1;
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                });
                while got < N {
                    let Some(v) = ring.pop() else {
                        std::hint::spin_loop();
                        continue;
                    };
                    if v != expect {
                        bad += 1;
                    }
                    expect = v + 1;
                    got += 1;
                }
            });
            ensure!(bad == 0, "{bad} out-of-order values");
            Ok(format!("{N} values"))
        },
    );
}

fn nal(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(bytes);
}

pub fn test_assembler() {
    check(
        "AU assembly closes on the AUD with zero frame delay (wire format example)",
        || {
            let sps = [
                0x67, 0x42, 0xC0, 0x28, 0xDA, 0x01, 0xE0, 0x08, 0x9F, 0x96, 0x10, 0x00, 0x00, 0x03,
                0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC8, 0xF1, 0x83, 0x2A,
            ];
            let mut stream = Vec::new();
            nal(
                &mut stream,
                &[
                    0x06, 0x05, 0x14, 0xC4, 0x4E, 0x5F, 0x92, 0x7B, 0x3A, 0x4D, 0x1E, 0x9A, 0x6C,
                    0x2F, 0x81, 0xD5, 0xB7, 0xE3, 0x48, 0x01, 0x00, 0x00, 0x03, 0x00, 0x80,
                ],
            );
            nal(&mut stream, &sps);
            nal(&mut stream, &[0x68, 0xCE, 0x3C, 0x80]);
            nal(
                &mut stream,
                &[
                    0x65, 0x88, 0x84, 0x00, 0x33, 0xFF, 0x10, 0x20, 0x30, 0x40, 0x50,
                ],
            );
            nal(&mut stream, &[0x09, 0x30]);
            let au1_end = stream.len() as u64 - 6;
            stream.extend_from_slice(&[
                0x00, 0x00, 0x00, 0x01, 0x06, 0x05, 0x14, 0xC4, 0x4E, 0x5F, 0x92, 0x7B, 0x3A, 0x4D,
                0x1E, 0x9A, 0x6C, 0x2F, 0x81, 0xD5, 0xB7, 0xE3, 0x48, 0x02, 0x00, 0x00, 0x03, 0x00,
                0x80, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x02, 0x1C, 0x0F, 0x00, 0x00, 0x00, 0x01,
                0x41, 0x01, 0xE7, 0x40, 0x21, 0x00, 0x00, 0x00, 0x01, 0x09, 0x30,
            ]);
            let au2_end = stream.len() as u64 - 6;
            for mode in 0..2 {
                let (arena, _) = Arena::new(1 << 20)?;
                let aus = AuRing::boxed();
                let params = ParamRing::boxed();
                let lengths = LengthRing::boxed();
                let a = Assembler::new(BoundaryMode::Auto, pick_scanner());
                let cx = Ctx {
                    arena: &arena,
                    aus: &aus,
                    params: &params,
                    lengths: Some(&lengths),
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(stream.as_ptr(), arena.at(0), stream.len())
                };
                let mut got: Vec<AuItem> = Vec::new();
                let mut closed_at = [0u64; 2];
                let step = if mode == 0 { 1 } else { stream.len() };
                let mut end = step;
                while end <= stream.len() {
                    a.on_bytes(&cx, end as u64, qpc::now());
                    while let Some(it) = aus.pop() {
                        if got.len() < 2 {
                            closed_at[got.len()] = end as u64;
                        }
                        got.push(it);
                    }
                    end += step;
                }
                ensure!(
                    got.len() == 2,
                    "expected 2 AUs, got {}{}",
                    got.len(),
                    if mode == 1 {
                        " (one chunk)"
                    } else {
                        " (byte by byte)"
                    }
                );
                ensure!(got[0].start == 0 && got[0].end == au1_end, "AU1 bounds");
                ensure!(
                    got[0].t.flags & AU_IDR != 0
                        && got[0].t.phone_frame_id == 1
                        && got[0].t.close == CloseReason::Aud,
                    "AU1 flags/frameId"
                );
                ensure!(
                    got[1].start == au1_end && got[1].end == au2_end,
                    "AU2 bounds (starts at AU1's AUD)"
                );
                ensure!(
                    got[1].t.phone_frame_id == 2
                        && got[1].t.slices == 2
                        && got[1].t.close == CloseReason::Aud,
                    "AU2 frameId/slices"
                );
                if mode == 0 {
                    ensure!(
                        closed_at[0] == au1_end + 5,
                        "AU1 closed at byte {}, AUD header is at {}",
                        closed_at[0],
                        au1_end + 5
                    );
                    ensure!(closed_at[1] == au2_end + 5, "AU2 closed late");
                }
            }
            Ok("closed at the AUD header byte, frameIds 1 and 2 from the SEI".into())
        },
    );
}

pub fn test_sideband_codec() {
    check(
        "sideband codec vs the wire format worked examples (FrameTiming, ClockPing, RequestIDR, Hello)",
        || {
            let ft: [u8; 80] = [
                0x4C, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x02,
                0x00, 0x00, 0x35, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF2, 0x05, 0x2A,
                0x01, 0x00, 0x00, 0x00, 0xFC, 0x45, 0x06, 0x2A, 0x01, 0x00, 0x00, 0x00, 0x1A, 0x46,
                0x06, 0x2A, 0x01, 0x00, 0x00, 0x00, 0x42, 0x50, 0x06, 0x2A, 0x01, 0x00, 0x00, 0x00,
                0x42, 0x50, 0x06, 0x2A, 0x01, 0x00, 0x00, 0x00, 0x60, 0x50, 0x06, 0x2A, 0x01, 0x00,
                0x00, 0x00, 0x7E, 0x50, 0x06, 0x2A, 0x01, 0x00, 0x00, 0x00,
            ];
            let pt = wire::frame_timing(&ft).ok_or("FrameTiming decode")?;
            ensure!(
                pt.frame_id == 2 && pt.is_idr == 0 && pt.slice_count == 2 && pt.frame_bytes == 53,
                "FrameTiming header fields"
            );
            ensure!(
                pt.capture_pts_us == 5000000000
                    && pt.capture_callback_us == 5000021500
                    && pt.encode_submit_us == 5000021530
                    && pt.encode_output_us == 5000024130
                    && pt.encode_complete_us == 5000024130
                    && pt.first_byte_send_us == 5000024160
                    && pt.last_byte_send_us == 5000024190,
                "FrameTiming timestamps"
            );
            ensure!(
                wire::clock_ping(9, 1000)
                    == [
                        0x14, 0, 0, 0, 3, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0xE8, 0x03, 0, 0, 0, 0,
                        0, 0
                    ],
                "ClockPing bytes"
            );
            ensure!(
                wire::request_idr(1, 3) == [0x0C, 0, 0, 0, 5, 0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0],
                "RequestIDR bytes"
            );
            let mut h = [0u8; 50];
            h[0..4].copy_from_slice(&46u32.to_le_bytes());
            h[4] = 1;
            h[8] = 1;
            h[10] = 1;
            h[12] = 1;
            h[14] = 42;
            for (o, v) in [
                (16, 1920u32),
                (20, 1080),
                (24, 60),
                (28, 1),
                (32, 4),
                (40, 6),
            ] {
                h[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            h[44..50].copy_from_slice(b"iPhone");
            let dh = wire::hello(&h).ok_or("Hello decode")?;
            ensure!(
                dh.device_name == "iPhone"
                    && dh.width == 1920
                    && dh.height == 1080
                    && dh.fps_num == 60
                    && dh.level == 42
                    && dh.profile == "Constrained Baseline",
                "Hello fields"
            );
            h[40] = 200;
            ensure!(
                wire::hello(&h).is_none(),
                "overrunning deviceNameLen accepted"
            );
            Ok(String::new())
        },
    );
}

pub fn test_clock_sync() {
    check("NTP clock correlation (offset/RTT, min-RTT filter)", || {
        let s = ntp_sample(100, 1000700, 1000750, 1350);
        ensure!(
            s.offset_us == 1000000 && s.rtt_us == 1200,
            "offset {} rtt {}",
            s.offset_us,
            s.rtt_us
        );
        let a = ntp_sample(0, 1000900, 1000900, 1200);
        ensure!(
            a.offset_us == 1000300 && (a.offset_us - 1000000).abs() <= a.rtt_us / 2,
            "asymmetric bound"
        );
        let mut f = MinRttFilter::default();
        for (o, r) in [(5, 3000), (7, 900), (9, 1500)] {
            f.add(camera_windows::clock_sync::ClockSample {
                offset_us: o,
                rtt_us: r,
            });
        }
        ensure!(
            f.best().map(|b| b.offset_us) == Some(7),
            "min-RTT sample wins"
        );
        Ok(String::new())
    });
}

pub fn unit_all() {
    test_plist_and_header();
    test_usb_only();
    test_scanner();
    test_emulation_prevention();
    test_sps();
    test_seqlock();
    test_spsc();
    test_assembler();
    test_sideband_codec();
    test_clock_sync();
}

pub fn failures() -> Vec<String> {
    RESULTS
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.1 == R::Fail)
        .map(|r| format!("{}: {}", r.0, r.2))
        .collect()
}

fn start_replay(
    base: &Options,
    file: &Path,
    ds: bool,
    mf: bool,
    dump: Option<(&Path, u32)>,
) -> Result<Arc<Pipeline>, String> {
    let mut o = base.clone();
    o.replay_path = file.to_string_lossy().into_owned();
    o.replay_loop = true;
    o.no_ds = !ds;
    o.no_mf = !mf;
    if let Some((d, n)) = dump {
        o.dump_dir = d.to_string_lossy().into_owned();
        o.dump_frames = n;
    }
    let p = Pipeline::new(&o)?;
    if let Err(e) = p.start_replay() {
        p.stop();
        return Err(e);
    }
    let sps = p.replay_sps();
    p.publisher
        .set_format(sps.width, sps.height, p.replay_fps() as u32, 1);
    Ok(p)
}

fn secs_since(t0: u64) -> f64 {
    qpc::ticks_to_us((qpc::now() - t0) as i64) / 1e6
}

pub fn test_decode_vs_reference(o: &Options) {
    let name = "canned H.264 through the full NVDEC path == reference decode (bit-exact)";
    let (Some(file), Some(reff)) = (
        find_test_data("1080p60_4slice_aud.h264"),
        find_test_data("1080p60_ref.nv12"),
    ) else {
        record(
            name,
            R::Skip,
            "testdata/1080p60_4slice_aud.h264 and 1080p60_ref.nv12 needed (see README)",
        );
        return;
    };
    check(name, || {
        let dir = std::env::temp_dir().join("camera_selftest");
        let _ = std::fs::create_dir_all(&dir);
        const N: u32 = 40;
        let p = start_replay(o, &file, true, false, Some((&dir, N)))?;
        let t0 = qpc::now();
        while p.decoder.stats().published.load(Relaxed) < (N + 5) as u64 && secs_since(t0) < 10.0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        p.stop();
        let frame_bytes = 1920 * 1080 * 3 / 2;
        use std::io::{Read, Seek, SeekFrom};
        let mut rf = std::fs::File::open(&reff).map_err(|_| "cannot open reference")?;
        let mut a = vec![0u8; frame_bytes];
        let (mut compared, mut mismatched) = (0, 0);
        for k in 1..=N {
            let path = dir.join(format!("frame_{k:05}.nv12"));
            let b = std::fs::read(&path).unwrap_or_default();
            let _ = std::fs::remove_file(&path);
            if b.len() != frame_bytes {
                continue;
            }
            rf.seek(SeekFrom::Start((k as u64 - 1) * frame_bytes as u64))
                .map_err(|e| e.to_string())?;
            rf.read_exact(&mut a).map_err(|e| e.to_string())?;
            compared += 1;
            if a != b {
                mismatched += 1;
            }
        }
        let _ = std::fs::remove_dir(&dir);
        ensure!(compared >= N - 1, "only {compared} frames dumped");
        ensure!(
            mismatched == 0,
            "{mismatched} of {compared} frames differ from libavcodec"
        );
        Ok(format!(
            "{compared} frames identical to ffmpeg/libavcodec's decode"
        ))
    });
}

struct DecodeRun {
    hashes: Vec<(u64, u64)>,
    records: Vec<(u64, u64, u64)>,
    aus: u64,
    own: u64,
    with_starts: u64,
    fallbacks: u64,
    errors: u64,
    surface_drops: u64,
    surface_waits: u64,
    ring_drops: u64,
    pre_idr_drops: u64,
    resyncs: u64,
}

fn decode_hashes(base: &Options, file: &Path, own: bool, fps: f64) -> Result<DecodeRun, String> {
    decode_run(base, file, own, fps, None, |_| {})
}

type Until<'a> = Option<&'a dyn Fn(&[(u64, u64, u64)]) -> bool>;

fn decode_run(
    base: &Options,
    file: &Path,
    own: bool,
    fps: f64,
    until: Until,
    tweak: impl FnOnce(&mut Options),
) -> Result<DecodeRun, String> {
    let mut o = base.clone();
    o.replay_path = file.to_string_lossy().into_owned();
    o.replay_loop = until.is_some();
    o.replay_fps = fps;
    o.no_ds = false;
    o.no_mf = true;
    o.catch_up = false;
    o.own_h264_parser = own;
    o.hash_frames = true;
    tweak(&mut o);
    let p = Pipeline::new(&o)?;
    if let Err(e) = p.start_replay() {
        p.stop();
        return Err(e);
    }
    let sps = p.replay_sps();
    p.publisher
        .set_format(sps.width, sps.height, p.replay_fps() as u32, 1);
    let t0 = qpc::now();
    let mut last = (u64::MAX, qpc::now());
    while secs_since(t0) < 120.0 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if let Some(done) = until {
            if done(&p.decoder.frame_records()) {
                break;
            }
            continue;
        }
        let n = p.decoder.stats().published.load(Relaxed);
        if n != last.0 || p.decoder.backlog() != 0 {
            last = (n, qpc::now());
        } else if p.source_ended() && secs_since(last.1) > 0.5 {
            break;
        }
    }
    p.stop();
    let d = p.decoder.stats();
    let a = p.assembler.stats();
    Ok(DecodeRun {
        hashes: p.decoder.frame_hashes(),
        records: p.decoder.frame_records(),
        surface_drops: d.surface_drops.load(Relaxed),
        surface_waits: d.surface_waits.load(Relaxed),
        ring_drops: a.dropped_ring_full.load(Relaxed) + d.pic_ring_drops.load(Relaxed),
        resyncs: a.resyncs.load(Relaxed),
        pre_idr_drops: a.dropped_before_idr.load(Relaxed),
        aus: p.assembler.stats().aus.load(Relaxed),
        own: d.own_parser_pictures.load(Relaxed),
        with_starts: d.own_parser_with_starts.load(Relaxed),
        fallbacks: d.own_parser_fallbacks.load(Relaxed),
        errors: d.parse_errors.load(Relaxed)
            + d.decode_errors.load(Relaxed)
            + d.status_errors.load(Relaxed)
            + d.map_errors.load(Relaxed)
            + d.pic_ring_drops.load(Relaxed),
    })
}

pub fn test_own_parser_vs_cuvid(o: &Options) {
    let name = "own H.264 parser == CUVID parser: every output frame identical (checksums)";
    if find_test_data("1080p60_4slice_aud.h264").is_none() {
        record(name, R::Skip, "testdata/1080p60_4slice_aud.h264 missing");
        return;
    }
    check(name, || {
        let mut detail = String::new();
        for (f, fps) in [
            ("1080p60_4slice_aud.h264", 120.0),
            ("1080p60_cbp_1slice_aud.h264", 120.0),
            ("720p30_noaud.h264", 120.0),
            ("fmtswitch_1080_4032x3024_1080.h264", 30.0),
        ] {
            let Some(file) = find_test_data(f) else {
                continue;
            };
            let a = decode_hashes(o, &file, true, fps)?;
            let b = decode_hashes(o, &file, false, fps)?;
            ensure!(a.fallbacks == 0, "{f}: the own parser refused the stream");
            ensure!(
                a.errors == 0 && b.errors == 0,
                "{f}: errors (own {}, cuvid {})",
                a.errors,
                b.errors
            );
            ensure!(
                a.aus > 0 && a.own == a.aus && a.with_starts == a.aus,
                "{f}: own parser took {} of {} AUs ({} with offsets)",
                a.own,
                a.aus,
                a.with_starts
            );
            ensure!(
                b.own == 0,
                "{f}: --h264-parser cuvid still used the own parser"
            );
            ensure!(
                a.hashes.len() as u64 == a.aus && b.hashes.len() as u64 == b.aus,
                "{f}: published own {} of {}, cuvid {} of {}",
                a.hashes.len(),
                a.aus,
                b.hashes.len(),
                b.aus
            );
            let differ = a
                .hashes
                .iter()
                .zip(&b.hashes)
                .filter(|(x, y)| x != y)
                .count();
            ensure!(
                differ == 0,
                "{f}: {differ} of {} frames differ",
                a.hashes.len()
            );
            detail += &format!("{f}: {} frames identical; ", a.hashes.len());
        }
        Ok(detail)
    });
}

/// Direct3D 11 video (the device a GPU without a vendor backend gets) publishes the same
/// pictures as the vendor decoder, bit for bit; the format switch (scaled) must decode cleanly.
pub fn test_dxva_vs_vendor(o: &Options) {
    let name = "camera on Direct3D 11 video == vendor decoder: every output frame identical";
    if find_test_data("1080p60_4slice_aud.h264").is_none() {
        record(name, R::Skip, "testdata/1080p60_4slice_aud.h264 missing");
        return;
    }
    check(name, || {
        let mut detail = String::new();
        for (f, fps, compare) in [
            ("1080p60_4slice_aud.h264", 120.0, true),
            ("1080p60_cbp_1slice_aud.h264", 120.0, true),
            ("720p30_noaud.h264", 120.0, true),
            ("fmtswitch_1080_4032x3024_1080.h264", 30.0, false),
        ] {
            let Some(file) = find_test_data(f) else {
                continue;
            };
            std::env::remove_var("TETHERLY_GPU_BACKEND");
            let a = decode_hashes(o, &file, true, fps)?;
            std::env::set_var("TETHERLY_GPU_BACKEND", "d3d11");
            let b = decode_hashes(o, &file, true, fps);
            std::env::remove_var("TETHERLY_GPU_BACKEND");
            let b = b?;
            ensure!(b.errors == 0 && b.fallbacks == 0, "{f}: Direct3D 11: {} errors, {} fallbacks", b.errors, b.fallbacks);
            ensure!(
                b.hashes.len() as u64 == b.aus && b.aus == a.aus,
                "{f}: published vendor {} of {}, Direct3D 11 {} of {}",
                a.hashes.len(),
                a.aus,
                b.hashes.len(),
                b.aus
            );
            if compare {
                let differ = a.hashes.iter().zip(&b.hashes).filter(|(x, y)| x != y).count();
                ensure!(differ == 0, "{f}: {differ} of {} frames differ", a.hashes.len());
            }
            detail += &format!("{f}: {} frames{}; ", b.hashes.len(), if compare { " identical" } else { " (scaled)" });
        }
        Ok(detail)
    });
}

/// Every picture of `run` against the unlagged decode `reference` (keyed by the AU's bytes):
/// (matching, differing, AUs the reference never published).
fn compare_to_reference(reference: &DecodeRun, run: &DecodeRun) -> (usize, usize, usize) {
    let map: std::collections::HashMap<u64, u64> = reference
        .records
        .iter()
        .map(|&(_, au, pic)| (au, pic))
        .collect();
    let (mut same, mut differ, mut unknown) = (0, 0, 0);
    for &(_, au, pic) in &run.records {
        match map.get(&au) {
            Some(&r) if r == pic => same += 1,
            Some(_) => differ += 1,
            None => unknown += 1,
        }
    }
    (same, differ, unknown)
}

/// Lag scenarios for one parser; `guard` false turns the surface check off to show they catch it.
pub fn decoder_lag_check(o: &Options, own: bool, guard: bool) -> Result<String, String> {
    let file = find_test_data("1080p60_4slice_aud.h264")
        .ok_or("testdata/1080p60_4slice_aud.h264 missing")?;
    let which = if own { "own parser" } else { "CUVID parser" };
    let reference = decode_run(o, &file, own, 30.0, None, |_| {})?;
    let aus: std::collections::HashSet<u64> = reference.records.iter().map(|r| r.1).collect();
    ensure!(
        aus.len() == reference.records.len() && reference.records.len() >= 590,
        "{which}: reference decode published {} frames ({} distinct AUs)",
        reference.records.len(),
        aus.len()
    );
    let mut detail = String::new();
    let mut failed = Vec::new();
    let mut scenario = |r: Result<String, String>| match r {
        Ok(d) => detail += &d,
        Err(e) => failed.push(e),
    };

    // 0. AU bytes overwritten once released: NVDEC must not read them later
    scenario((|| {
        let r = decode_run(o, &file, own, 120.0, None, |x| {
            x.test_scribble_bitstream = true
        })?;
        let (same, differ, unknown) = compare_to_reference(&reference, &r);
        ensure!(
            differ == 0 && unknown == 0 && same == reference.records.len(),
            "{which}, bitstream overwritten after submit: {differ} of {} frames differ ({unknown} unknown)",
            r.records.len()
        );
        Ok(format!(
            "bitstream overwritten after submit: {same} identical; "
        ))
    })());

    // 1. mapper 25 ms late per picture at 120 fps, no catch-up: overtaken pictures are dropped
    scenario((|| {
        let r = decode_run(o, &file, own, 120.0, None, |x| {
            x.test_map_delay_us = 25_000;
            x.test_no_surface_guard = !guard;
        })?;
        let (same, differ, unknown) = compare_to_reference(&reference, &r);
        ensure!(
            differ == 0 && unknown == 0,
            "{which}, mapper behind: {differ} of {} published frames differ from the unlagged decode ({unknown} unknown)",
            r.records.len()
        );
        ensure!(
            r.surface_drops > 0,
            "{which}, mapper behind: no picture was taken back, the scenario did not lag"
        );
        ensure!(
            same + r.surface_drops as usize + r.ring_drops as usize == reference.records.len(),
            "{which}, mapper behind: {same} published + {} dropped != {} frames",
            r.surface_drops + r.ring_drops,
            reference.records.len()
        );
        Ok(format!(
            "mapper behind: {same} frames identical, {} waits for the mapper, {} dropped; ",
            r.surface_waits,
            r.surface_drops + r.ring_drops
        ))
    })());

    // 2. catch-up, mapper holds each picture 150 ms: the decoder waits for the mapped surface
    scenario((|| {
        let r = decode_run(o, &file, own, 120.0, None, |x| {
            x.catch_up = true;
            x.test_map_hold_us = 150_000;
            x.test_no_surface_guard = !guard;
        })?;
        let (same, differ, unknown) = compare_to_reference(&reference, &r);
        ensure!(
            differ == 0 && unknown == 0,
            "{which}, mapper stalls with catch-up: {differ} of {} published frames differ ({unknown} unknown)",
            r.records.len()
        );
        ensure!(
            same >= 10,
            "{which}, mapper stalls with catch-up: only {same} frames published"
        );
        ensure!(
            r.surface_waits > 0,
            "{which}, mapper stalls with catch-up: the decoder never waited, the scenario did not lag"
        );
        Ok(format!(
            "mapper stalls (catch-up): {same} identical, {} waits, {} taken back; ",
            r.surface_waits, r.surface_drops
        ))
    })());

    // 3. decode stalls 3 s at AU 100: the AU ring overflows, decoding resumes at the next IDR
    let idr_au = reference.records[0].1;
    let resumed = move |rec: &[(u64, u64, u64)]| {
        rec.iter().filter(|x| x.1 == idr_au).count() >= 2
            && rec
                .iter()
                .rposition(|x| x.1 == idr_au)
                .is_some_and(|i| rec.len() - i >= 100)
    };
    scenario((|| {
        let r = decode_run(o, &file, own, 120.0, Some(&resumed), |x| {
            x.inline_decode = false;
            x.test_decode_stall = (100, 3000);
            x.test_no_surface_guard = !guard;
        })?;
        let (same, differ, unknown) = compare_to_reference(&reference, &r);
        ensure!(
            differ == 0 && unknown == 0,
            "{which}, decoder stalls: {differ} of {} published frames differ ({unknown} unknown)",
            r.records.len()
        );
        ensure!(
            r.ring_drops > 0 && r.resyncs >= 1,
            "{which}, decoder stalls: {} AUs dropped, {} resyncs",
            r.ring_drops,
            r.resyncs
        );
        let after = r
            .records
            .iter()
            .rposition(|x| x.1 == idr_au)
            .map(|i| r.records.len() - i)
            .unwrap_or(0);
        ensure!(
            r.records.iter().filter(|x| x.1 == idr_au).count() >= 2 && after >= 100,
            "{which}, decoder stalls: decoding did not resume at the next IDR ({after} frames after it)"
        );
        Ok(format!(
            "decoder stalls: {same} identical, {} AUs dropped (ring full) and {} skipped until the IDR, {} resync, {after} frames after it",
            r.ring_drops, r.pre_idr_drops, r.resyncs
        ))
    })());
    if failed.is_empty() {
        Ok(detail)
    } else {
        Err(failed.join("; "))
    }
}

pub fn test_decoder_lag(o: &Options) {
    for own in [true, false] {
        let name = if own {
            "lagging decoder, own H.264 parser: output frames correct, drops counted, resync"
        } else {
            "lagging decoder, CUVID parser: output frames correct, drops counted, resync"
        };
        if find_test_data("1080p60_4slice_aud.h264").is_none() {
            record(name, R::Skip, "testdata/1080p60_4slice_aud.h264 missing");
            continue;
        }
        check(name, || decoder_lag_check(o, own, true));
    }
}

pub fn test_shm_round_trip(o: &Options) {
    let name = "shared memory round trip: receiver -> independent reader process (cf_test_reader)";
    let Some(file) = find_test_data("1080p60_4slice_aud.h264") else {
        record(name, R::Skip, "testdata missing");
        return;
    };
    check(name, || {
        let p = start_replay(o, &file, true, false, None)?;
        // the reader runs in this process, on its own thread
        let r = crate::camera::out::capture(|| {
            match crate::camera::tools::test_reader::parse(&["--frames".into(), "360".into()]) {
                Some(a) => crate::camera::tools::test_reader::run(&a),
                None => 2,
            }
        });
        p.stop();
        let (code, out) = r?;
        ensure!(code == 0, "cf_test_reader failed: {out}");
        let mut summary = String::new();
        for key in ["publish->wake", "publish->copied", "seqlock retries"] {
            if let Some(i) = out.find(key) {
                summary += out[i..].lines().next().unwrap_or("");
                summary += "; ";
            }
        }
        Ok(summary)
    });
}

pub fn test_mf_source_in_process(o: &Options) {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::IClassFactory;
    use windows::Win32::System::LibraryLoader::*;
    use windows::core::{GUID, Interface};
    let name =
        "MF media source in-process (no Frame Server): activate, start, deliver NV12 samples";
    let Some(file) = find_test_data("1080p60_4slice_aud.h264") else {
        record(name, R::Skip, "testdata missing");
        return;
    };
    let dll_path = exe_dir().join("camerafy_mf.dll");
    let wp = camera_ipc::names::wide(&dll_path.to_string_lossy());
    let Ok(dll) = (unsafe {
        LoadLibraryExW(
            windows::core::PCWSTR(wp.as_ptr()),
            None,
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    }) else {
        record(name, R::Skip, "camerafy_mf.dll not next to camera.exe");
        return;
    };
    unsafe { std::env::set_var("CAMERAFY_MF_LOCAL_TEST", "1") };
    check(name, || {
        let p = start_replay(o, &file, false, true, None)?;
        type GetClassObject = unsafe extern "system" fn(
            *const GUID,
            *const GUID,
            *mut *mut std::ffi::c_void,
        ) -> windows::core::HRESULT;
        let mut w = 0u32;
        let mut h = 0u32;
        let (mut frames, mut bytes, mut gaps) = (0u32, 0u32, 0u32);
        let mut act_ms = 0.0;
        let r = (|| -> windows::core::Result<()> {
            unsafe {
                MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
                let gco = GetProcAddress(dll, windows::core::s!("DllGetClassObject")).ok_or(
                    windows::core::Error::from(windows::Win32::Foundation::E_NOINTERFACE),
                )?;
                let gco: GetClassObject = std::mem::transmute(gco);
                let mut cf: *mut std::ffi::c_void = std::ptr::null_mut();
                gco(&vcam::MF_SOURCE_GUID, &IClassFactory::IID, &mut cf).ok()?;
                let cf = IClassFactory::from_raw(cf);
                let act: IMFActivate = cf.CreateInstance(None)?;
                let ta = qpc::now();
                let src: IMFMediaSource = act.ActivateObject()?;
                act_ms = qpc::ticks_to_us((qpc::now() - ta) as i64) / 1000.0;
                // the Frame Server releases the activator right after activation; so do we
                drop(act);
                let rd = MFCreateSourceReaderFromMediaSource(&src, None)?;
                if let Ok(mt) = rd.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                {
                    let v = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                    w = (v >> 32) as u32;
                    h = v as u32;
                }
                let t = qpc::now();
                let mut last_ts = -1i64;
                let mut res = Ok(());
                while frames < 120 && secs_since(t) < 10.0 {
                    let mut flags = 0u32;
                    let mut ts = 0i64;
                    let mut s = None;
                    if let Err(e) = rd.ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut s),
                    ) {
                        res = Err(e);
                        break;
                    }
                    if let Some(s) = s {
                        bytes = s.GetTotalLength().unwrap_or(0);
                        if last_ts >= 0 && ts <= last_ts {
                            gaps += 1;
                        }
                        last_ts = ts;
                        frames += 1;
                    }
                }
                drop(rd);
                let _ = src.Shutdown();
                res
            }
        })();
        let t0 = frames;
        p.stop();
        let cons50 = p
            .telemetry
            .summaries()
            .into_iter()
            .find(|s| s.name == "published -> MF delivered")
            .map(|s| s.p50)
            .unwrap_or(f64::NAN);
        r.map_err(|e| format!("MF call chain: {}", camera_windows::log::hr_text(e.code().0)))?;
        ensure!(
            w == 1920 && h == 1080,
            "source advertised {w}x{h} (the receiver's format did not reach the source)"
        );
        ensure!(frames >= 120, "only {frames} samples");
        ensure!(bytes >= 1920 * 1080 * 3 / 2, "sample size {bytes}");
        ensure!(gaps == 0, "{gaps} non-increasing sample times");
        Ok(format!(
            "{t0} samples {w}x{h}, activation {act_ms:.1} ms, published->sample queued p50 {cons50:.0} us"
        ))
    });
    unsafe { std::env::remove_var("CAMERAFY_MF_LOCAL_TEST") };
}

#[derive(Default, Debug)]
struct GpuCase {
    samples: u32,
    dxgi: u32,
    compared: u32,
    mismatched: u32,
    state: u32,
    reason: u32,
    gpu_frames: u64,
    skipped: u64,
    first_diff: String,
}

fn nv12_diff(got: &[u8], want: &[u8], w: usize, h: usize) -> String {
    let n = got.len().min(want.len());
    let ydiff = (0..w * h).filter(|&i| i < n && got[i] != want[i]).count();
    let uvdiff = (w * h..n).filter(|&i| got[i] != want[i]).count();
    let first = (0..n).find(|&i| got[i] != want[i]).unwrap_or(n);
    format!(
        "Y {ydiff} bytes differ, UV {uvdiff}; first at row {} col {}",
        first / w,
        first % w
    )
}

unsafe fn activate_local_source(
    dll: windows::Win32::Foundation::HMODULE,
) -> windows::core::Result<windows::Win32::Media::MediaFoundation::IMFMediaSource> {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::IClassFactory;
    use windows::Win32::System::LibraryLoader::GetProcAddress;
    use windows::core::{GUID, Interface};
    type GetClassObject = unsafe extern "system" fn(
        *const GUID,
        *const GUID,
        *mut *mut std::ffi::c_void,
    ) -> windows::core::HRESULT;
    unsafe {
        let gco = GetProcAddress(dll, windows::core::s!("DllGetClassObject")).ok_or(
            windows::core::Error::from(windows::Win32::Foundation::E_NOINTERFACE),
        )?;
        let gco: GetClassObject = std::mem::transmute(gco);
        let mut cf: *mut std::ffi::c_void = std::ptr::null_mut();
        gco(&vcam::MF_SOURCE_GUID, &IClassFactory::IID, &mut cf).ok()?;
        let cf = IClassFactory::from_raw(cf);
        let act: IMFActivate = cf.CreateInstance(None)?;
        act.ActivateObject()
    }
}

fn mf_gpu_case(
    o: &Options,
    file: &Path,
    reff: Option<&Path>,
    dll: windows::Win32::Foundation::HMODULE,
    adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
) -> Result<GpuCase, String> {
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::core::Interface;
    let mut o = o.clone();
    o.mf_gpu = true;
    o.replay_fps = 6.0; // frames 1 to 40 (the reference) arrive while the test reads
    let p = start_replay(&o, file, false, true, None)?;
    let (w, h) = (1920usize, 1080usize);
    let fb = w * h * 3 / 2;
    let refdata = reff.and_then(|r| std::fs::read(r).ok()).unwrap_or_default();
    let mut c = GpuCase::default();
    let r = (|| -> windows::core::Result<()> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let mut dev = None;
            let mut ctx = None;
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
            let _ = dev
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&dev, token)?;
            let src = activate_local_source(dll)?;
            // what the Frame Server does with its own device
            src.cast::<IMFMediaSourceEx>()?.SetD3DManager(&mgr)?;
            let rd = MFCreateSourceReaderFromMediaSource(&src, None)?;
            let sd = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            dev.CreateTexture2D(&sd, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            let mut img = vec![0u8; fb];
            let t = qpc::now();
            while secs_since(t) < 7.0 {
                let mut flags = 0u32;
                let mut s = None;
                rd.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut s),
                )?;
                let Some(s) = s else { continue };
                c.samples += 1;
                let id = s.GetUINT64(&camera_ipc::SAMPLE_FRAME_ID).unwrap_or(0) as usize;
                let buf = s.GetBufferByIndex(0)?;
                let want = ((1..=40).contains(&id) && refdata.len() >= id * fb)
                    .then(|| &refdata[(id - 1) * fb..id * fb]);
                if let Ok(db) = buf.cast::<IMFDXGIBuffer>() {
                    c.dxgi += 1;
                    let Some(want) = want else { continue };
                    let mut tex: Option<ID3D11Texture2D> = None;
                    db.GetResource(
                        &ID3D11Texture2D::IID,
                        &mut tex as *mut _ as *mut *mut std::ffi::c_void,
                    )?;
                    let sub = db.GetSubresourceIndex()?;
                    let bx = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: w as u32,
                        bottom: h as u32,
                        back: 1,
                    };
                    ctx.CopySubresourceRegion(
                        &staging,
                        0,
                        0,
                        0,
                        0,
                        tex.as_ref().unwrap(),
                        sub,
                        Some(&bx),
                    );
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                    let base = m.pData as *const u8;
                    let pitch = m.RowPitch as usize;
                    for y in 0..h {
                        std::ptr::copy_nonoverlapping(
                            base.add(y * pitch),
                            img.as_mut_ptr().add(y * w),
                            w,
                        );
                    }
                    for y in 0..h / 2 {
                        std::ptr::copy_nonoverlapping(
                            base.add((h + y) * pitch),
                            img.as_mut_ptr().add(w * h + y * w),
                            w,
                        );
                    }
                    ctx.Unmap(&staging, 0);
                    c.compared += 1;
                    if img != want {
                        c.mismatched += 1;
                        if c.first_diff.is_empty() {
                            let mut td = D3D11_TEXTURE2D_DESC::default();
                            tex.as_ref().unwrap().GetDesc(&mut td);
                            c.first_diff = format!(
                                "frame {id} (DXGI, from the GPU path {}, texture {}x{} format {}): {}",
                                s.GetUINT32(&camera_ipc::SAMPLE_FROM_GPU).unwrap_or(0),
                                td.Width,
                                td.Height,
                                td.Format.0,
                                nv12_diff(&img, want, w, h)
                            );
                        }
                    }
                } else if let Some(want) = want {
                    let mut ptr = std::ptr::null_mut();
                    let mut len = 0u32;
                    buf.Lock(&mut ptr, None, Some(&mut len))?;
                    let got = std::slice::from_raw_parts(ptr, (len as usize).min(fb));
                    c.compared += 1;
                    if got != want {
                        c.mismatched += 1;
                        if c.first_diff.is_empty() {
                            c.first_diff = format!(
                                "frame {id} (system memory): {}",
                                nv12_diff(got, want, w, h)
                            );
                        }
                    }
                    buf.Unlock()?;
                }
            }
            let mf = p.publisher.mf();
            if mf.hdr().is_some() {
                let b = camera_ipc::gpu_block(mf.base());
                c.state = b.state.load(Relaxed);
                c.reason = b.reason.load(Relaxed);
            }
            drop(rd);
            let _ = src.Shutdown();
            Ok(())
        }
    })();
    p.stop();
    c.gpu_frames = p.decoder.stats().mf_gpu_frames.load(Relaxed);
    c.skipped = p.decoder.stats().mf_readback_skipped.load(Relaxed);
    r.map_err(|e| format!("MF call chain: {}", camera_windows::log::hr_text(e.code().0)))?;
    Ok(c)
}

pub fn test_mf_gpu_in_process(o: &Options) {
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::System::LibraryLoader::*;
    let name = "MF GPU texture samples in-process (--mf-gpu): DXGI on the NVIDIA adapter, system memory on another";
    let (Some(file), reff) = (
        find_test_data("1080p60_4slice_aud.h264"),
        find_test_data("1080p60_ref.nv12"),
    ) else {
        record(name, R::Skip, "testdata missing");
        return;
    };
    let dll_path = exe_dir().join("camerafy_mf.dll");
    let wp = camera_ipc::names::wide(&dll_path.to_string_lossy());
    let Ok(dll) = (unsafe {
        LoadLibraryExW(
            windows::core::PCWSTR(wp.as_ptr()),
            None,
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    }) else {
        record(name, R::Skip, "camerafy_mf.dll not next to camera.exe");
        return;
    };
    let Some(cuda_luid) = camera_windows::mf_gpu::device_luid(o.gpu_ordinal) else {
        record(name, R::Skip, "no CUDA device with external memory interop");
        return;
    };
    let mut nvidia = None;
    let mut other = None;
    unsafe {
        if let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut i = 0;
            while let Ok(a) = f.EnumAdapters1(i) {
                i += 1;
                let Ok(d) = a.GetDesc1() else { continue };
                if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let l =
                    d.AdapterLuid.LowPart as u64 | ((d.AdapterLuid.HighPart as u32 as u64) << 32);
                let n = String::from_utf16_lossy(&d.Description)
                    .trim_end_matches('\0')
                    .to_string();
                if l == cuda_luid {
                    nvidia.get_or_insert((a, n));
                } else {
                    other.get_or_insert((a, n));
                }
            }
        }
    }
    let Some((nv, nv_name)) = nvidia else {
        record(name, R::Skip, "no DXGI adapter has the CUDA device's LUID");
        return;
    };
    unsafe { std::env::set_var("CAMERAFY_MF_LOCAL_TEST", "1") };
    check(name, || {
        let a = mf_gpu_case(o, &file, reff.as_deref(), dll, &nv)?;
        ensure!(
            a.state == camera_ipc::GPU_ACCEPTED,
            "{nv_name}: textures not accepted (state {}, reason {}): {a:?}",
            a.state,
            a.reason
        );
        ensure!(
            a.dxgi >= 10 && a.dxgi + 3 >= a.samples,
            "{nv_name}: only {} of {} samples were DXGI textures",
            a.dxgi,
            a.samples
        );
        ensure!(
            a.gpu_frames > 0 && a.skipped > 0,
            "{nv_name}: the mapper wrote {} texture frames, skipped {} readbacks",
            a.gpu_frames,
            a.skipped
        );
        ensure!(
            a.mismatched == 0,
            "{nv_name}: {} of {} frames differ from the reference decode ({})",
            a.mismatched,
            a.compared,
            a.first_diff
        );
        ensure!(
            reff.is_none() || a.compared >= 5,
            "{nv_name}: only {} frames compared with the reference",
            a.compared
        );
        let mut d = format!(
            "{nv_name}: {} of {} samples DXGI, {} compared identical, {} readbacks skipped",
            a.dxgi, a.samples, a.compared, a.skipped
        );
        if let Some((oa, on)) = &other {
            let b = mf_gpu_case(o, &file, reff.as_deref(), dll, oa)?;
            ensure!(
                b.dxgi == 0,
                "{on}: {} DXGI samples from another adapter",
                b.dxgi
            );
            ensure!(
                b.state == camera_ipc::GPU_SOURCE_DECLINED
                    && b.reason == camera_ipc::GPU_REASON_ADAPTER,
                "{on}: state {} reason {} (want declined, adapter)",
                b.state,
                b.reason
            );
            ensure!(
                b.samples >= 10 && b.mismatched == 0 && b.gpu_frames == 0,
                "{on}: {b:?}"
            );
            d += &format!(
                "; {on}: declined (other adapter), {} system-memory samples, {} compared identical",
                b.samples, b.compared
            );
        } else {
            d += "; no second adapter to try";
        }
        Ok(d)
    });
    unsafe { std::env::remove_var("CAMERAFY_MF_LOCAL_TEST") };
}

pub fn test_mf_camera(o: &Options) {
    use windows::Win32::Media::MediaFoundation::*;
    let name =
        "MF virtual camera registers, enumerates as a video capture source, delivers NV12 frames";
    let reg = query_com_server(MF_SOURCE_CLSID, KEY_WOW64_64KEY);
    if !reg.present {
        record(
            name,
            R::Skip,
            "camerafy_mf.dll not registered (run `camera install` elevated)",
        );
        return;
    }
    // the Frame Server loads the registered copy; an older build would never get a frame
    let installed = std::fs::read(&reg.path).unwrap_or_default();
    let built = std::fs::read(exe_dir().join("camerafy_mf.dll")).unwrap_or_default();
    if !built.is_empty() && installed != built {
        record(
            name,
            R::Fail,
            &format!(
                "the registered {} differs from this build's camerafy_mf.dll: re-run `camera install` elevated",
                reg.path
            ),
        );
        return;
    }
    let Some(file) = find_test_data("1080p60_4slice_aud.h264") else {
        record(name, R::Skip, "testdata missing");
        return;
    };
    check(name, || {
        let p = start_replay(o, &file, false, true, None)?;
        let mut cam = MfCamera::default();
        if let Err(e) = cam.create(&format!("camerafy-selftest{MF_SUFFIX}")) {
            p.stop();
            return Err(e);
        }
        let r = (|| -> Result<(u32, u32, String), String> {
            unsafe {
                let mut a = None;
                MFCreateAttributes(&mut a, 1).map_err(|e| e.to_string())?;
                let a = a.unwrap();
                let _ = a.SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                );
                let mut devs: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count = 0u32;
                MFEnumDeviceSources(&a, &mut devs, &mut count).map_err(|e| e.to_string())?;
                let mut mine = None;
                let mut link = String::new();
                for i in 0..count as usize {
                    let d = (*devs.add(i)).take();
                    if let Some(d) = d {
                        let mut s = windows::core::PWSTR::null();
                        let mut l = 0;
                        if d.GetAllocatedString(
                            &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                            &mut s,
                            &mut l,
                        )
                        .is_ok()
                        {
                            if s.to_string()
                                .unwrap_or_default()
                                .contains("camerafy-selftest")
                                && mine.is_none()
                            {
                                let mut ls = windows::core::PWSTR::null();
                                if d.GetAllocatedString(
                                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                                    &mut ls,
                                    &mut l,
                                )
                                .is_ok()
                                {
                                    link = ls.to_string().unwrap_or_default();
                                    windows::Win32::System::Com::CoTaskMemFree(Some(
                                        ls.0 as *const _,
                                    ));
                                }
                                mine = Some(d);
                            }
                            windows::Win32::System::Com::CoTaskMemFree(Some(s.0 as *const _));
                        }
                    }
                }
                windows::Win32::System::Com::CoTaskMemFree(Some(devs as *const _));
                let mine = mine.ok_or("MFEnumDeviceSources did not list the camera")?;
                let src: IMFMediaSource = mine.ActivateObject().map_err(|e| e.to_string())?;
                let rd =
                    MFCreateSourceReaderFromMediaSource(&src, None).map_err(|e| e.to_string())?;
                let (mut frames, mut bytes) = (0u32, 0u32);
                let t = qpc::now();
                while frames < 60 && secs_since(t) < 10.0 {
                    let mut s = None;
                    rd.ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        None,
                        None,
                        Some(&mut s),
                    )
                    .map_err(|e| format!("ReadSample: {}", camera_windows::log::hr_text(e.code().0)))?;
                    if let Some(s) = s {
                        bytes = s.GetTotalLength().unwrap_or(0);
                        frames += 1;
                    }
                }
                drop(rd);
                let _ = src.Shutdown();
                Ok((frames, bytes, link))
            }
        })();
        cam.remove();
        p.stop();
        let (frames, bytes, link) = r?;
        ensure!(frames >= 60, "only {frames} frames");
        ensure!(bytes >= 1920 * 1080 * 3 / 2, "sample size {bytes}");
        Ok(format!(
            "{frames} frames; symbolic link {}",
            &link[..link.len().min(60)]
        ))
    });
}

pub fn test_ds_filter(o: &Options) {
    let name64 = "DirectShow filter (x64) registers and delivers frames to a DirectShow graph";
    let _ = (
        query_com_server(DS_FILTER_CLSID, KEY_WOW64_64KEY),
        query_com_server(DS_FILTER_CLSID, KEY_WOW64_32KEY),
    );
    let Some(file) = find_test_data("1080p60_4slice_aud.h264") else {
        record(name64, R::Skip, "testdata missing");
        return;
    };
    let p = match start_replay(o, &file, true, false, None) {
        Ok(p) => p,
        Err(e) => {
            record(name64, R::Fail, &e);
            return;
        }
    };
    let friendly = format!("camerafy-selftest{DS_SUFFIX}");
    let mut cam = DsCamera::default();
    if let Err(e) = cam.create(&friendly, true) {
        p.stop();
        record(name64, R::Fail, &e);
        return;
    }
    // the x64 probe runs in this process; a 32-bit graph check would need a separate x86 exe
    let probe = |name: &str| {
        let args: Vec<String> = ["--capture", friendly.as_str(), "--seconds", "3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        match crate::camera::out::capture(move || crate::camera::tools::ds_probe::run(&args)) {
            Ok((code, out)) => {
                let line = out
                    .lines()
                    .find(|l| l.starts_with("PASS") || l.starts_with("FAIL"))
                    .unwrap_or(&out[..out.len().min(200)])
                    .to_string();
                let sw = out.contains(&format!(
                    "@device_sw_{}\\{}",
                    vcam::VIDEO_INPUT_CATEGORY,
                    DS_FILTER_CLSID
                ));
                if code == 0 {
                    record(
                        name,
                        R::Pass,
                        &format!(
                            "{line}{}",
                            if sw {
                                "; enumerates as @device_sw_"
                            } else {
                                ""
                            }
                        ),
                    );
                } else {
                    record(name, R::Fail, &line);
                }
            }
            Err(e) => record(name, R::Fail, &e),
        }
    };
    probe(name64);
    cam.remove();
    p.stop();
}

pub fn test_device(o: &Options) {
    let name = "usbmux connect to a real device (USB) and Hello on the sideband";
    let devs = match usbmux::CLIENT.list_devices() {
        Ok(d) => d,
        Err(e) => {
            record(name, R::Skip, &format!("AMDS not reachable: {e}"));
            return;
        }
    };
    let d = match usbmux::CLIENT.choose_device(&devs, &o.udid, None) {
        Ok(d) => d,
        Err(e) => {
            record(name, R::Skip, &e);
            return;
        }
    };
    check(name, || {
        let _ = d;
        super::link_up().map_err(|e| format!("the data link did not come up on the cable: {e}"))?;
        let s = camera_windows::link::open_sideband().map_err(|e| camera_windows::link::open_error_text(&e))?;
        let sb = Sideband::new();
        let h = sb.handshake(Box::new(s), 5000);
        let snap = net_guard::snapshot(&usbmux::net_policy());
        sb.stop();
        let h = h?;
        ensure!(
            snap.map(|s| s.violations.is_empty()).unwrap_or(false),
            "non-loopback socket held"
        );
        Ok(format!("\"{}\" {}x{}", h.device_name, h.width, h.height))
    });
}

pub fn test_no_network_sockets() {
    check(
        "socket self-check: process holds only 127.0.0.1 -> 127.0.0.1:27016 sockets",
        || {
            let s = net_guard::snapshot(&usbmux::net_policy())?;
            ensure!(s.violations.is_empty(), "{}", s.violations[0]);
            Ok(format!("{} socket(s) held", s.sockets.len()))
        },
    );
}

/// `allow_process_env` false skips the in-process MF test (it sets a process environment variable).
pub fn run(o: &Options, allow_process_env: bool) -> i32 {
    RESULTS.lock().unwrap().clear();
    let no_devices = std::env::var_os("CAMERAFY_SELFTEST_NO_DEVICES").is_some();
    // test hook: CAMERAFY_SELFTEST_ONLY=<word> runs only integration tests whose name contains it
    let only = std::env::var("CAMERAFY_SELFTEST_ONLY").unwrap_or_default();
    let want = |n: &str| only.is_empty() || n.contains(only.as_str());
    info!("camera self-test\n\nUnit:");
    if only.is_empty() {
        unit_all();
    }
    info!("\nIntegration:");
    if want("test_decode_vs_reference") {
        test_decode_vs_reference(o);
    }
    if want("test_own_parser_vs_cuvid") {
        test_own_parser_vs_cuvid(o);
    }
    if want("test_decoder_lag") {
        test_decoder_lag(o);
    }
    if want("test_shm_round_trip") {
        test_shm_round_trip(o);
    }
    if allow_process_env {
        if want("test_mf_source_in_process") {
            test_mf_source_in_process(o);
        }
        if want("test_mf_gpu_in_process") {
            test_mf_gpu_in_process(o);
        }
    } else {
        record(
            "MF media source in-process (no Frame Server): activate, start, deliver NV12 samples",
            R::Skip,
            "sets a process environment variable; run camera.exe --self-test",
        );
    }
    if no_devices {
        for n in [
            "MF virtual camera registers, enumerates as a video capture source, delivers NV12 frames",
            "DirectShow filter (x64/x86) registers and delivers frames to a DirectShow graph",
            "usbmux connect to a real device (USB) and Hello on the sideband",
        ] {
            record(n, R::Skip, "CAMERAFY_SELFTEST_NO_DEVICES");
        }
    } else {
        test_mf_camera(o);
        test_ds_filter(o);
        test_device(o);
    }
    test_no_network_sockets();
    info!("\nEnd-to-end with the phone (run manually):");
    for e in [
        "ffmpeg -list_devices true -f dshow -i dummy lists both devices (@device_pnp_ / @device_sw_)",
        "Windows Camera app shows live video from the MF camera",
        "ffplay -f dshow -i video=\"<name> Webcam (Tether fast)\" shows live video",
        "Chrome getUserMedia lists and displays both",
        "OBS lists and displays both",
        "network-disabled run (camera --verify-no-network with every adapter disabled)",
        "latency with per-stage breakdown (camera --stats)",
        "sustained 10-minute run",
    ] {
        record(e, R::Skip, "manual");
    }
    let res = RESULTS.lock().unwrap();
    let (p, f, s) = res.iter().fold((0, 0, 0), |a, r| match r.1 {
        R::Pass => (a.0 + 1, a.1, a.2),
        R::Fail => (a.0, a.1 + 1, a.2),
        R::Skip => (a.0, a.1, a.2 + 1),
    });
    info!("\n{p} passed, {f} failed, {s} skipped");
    if f != 0 { 1 } else { 0 }
}
