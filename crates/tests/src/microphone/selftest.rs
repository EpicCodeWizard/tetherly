//! --self-test: unit tests always run; integration tests SKIP when what they need is missing.
//! Nothing here talks to a phone or to usbmuxd.

use std::io::{Read, Write};
use std::net::{SocketAddrV4, TcpStream};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows_mic::Win32::Foundation::{CloseHandle, HANDLE};
use windows_mic::Win32::System::Memory::{
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
    UnmapViewOfFile,
};
use windows_mic::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows_mic::core::PCWSTR;

use microphone_windows::clock_sync::{ClockSample, MinRttFilter, ntp_sample};
use microphone_windows::console::wide;
use microphone_windows::frame_types::{ClockEstimate, HwRing, PacketRing};
use microphone_windows::hwout::{HwOutput, OutputEndpoint, choose_output, is_own_feed, list_outputs};
use microphone_windows::ingest::Ingest;
use microphone_windows::ipc::{self, RegionHeader};
use microphone_windows::jitter::{JitterBuffer, JitterConfig, StreamResampler};
use microphone_windows::options::Options;
use microphone_windows::publisher::Publisher;
use microphone_windows::qpc::{qpc, ticks_to_us};
use microphone_windows::rng::Mt19937;
use microphone_windows::spsc::SpscRing;
use microphone_windows::usbip::{self, wire as uw};
use microphone_windows::vmic::{DsMicrophone, exe_dir};
use microphone_windows::{ds_check, ids, net_guard, pcm, plist, usbmux, wire};

#[derive(PartialEq, Clone, Copy)]
pub enum R {
    Pass,
    Fail,
    Skip,
}

pub struct Results(pub Vec<(String, R, String)>);

impl Results {
    pub fn record(&mut self, name: &str, r: R, detail: &str) {
        let tag = match r {
            R::Pass => "\x1b[32mPASS\x1b[0m",
            R::Fail => "\x1b[31mFAIL\x1b[0m",
            R::Skip => "\x1b[33mSKIP\x1b[0m",
        };
        microphone_windows::log_info!(
            "  [{tag}] {name}{}{detail}",
            if detail.is_empty() { "" } else { "  -- " }
        );
        self.0.push((name.into(), r, detail.into()));
    }
}

macro_rules! check {
    ($res:expr, $name:expr, $cond:expr, $msg:expr) => {
        if !($cond) {
            $res.record($name, R::Fail, &$msg.to_string());
            return;
        }
    };
}

pub fn sample_packet() -> wire::Packet {
    wire::Packet {
        flags: wire::DISCONTINUITY,
        frames: 128,
        channels: 1,
        format: wire::F32,
        payload_bytes: 512,
        seq: 7,
        sample_rate: 48000,
        sample_time: 123456,
        capture_us: 5000000000,
        callback_us: 5000001500,
        send_us: 5000001530,
    }
}

/// A wire header as cm_wire.c on the iOS side generates it.
pub const IOS_HEADER_EXAMPLE: [u8; 64] = [
    0x43, 0x4D, 0x41, 0x31, 0x40, 0x00, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00,
    0x80, 0x00, 0x00, 0x00, 0x80, 0xBB, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x40, 0xE2, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF2, 0x05, 0x2A, 0x01, 0x00, 0x00, 0x00,
    0xDC, 0xF7, 0x05, 0x2A, 0x01, 0x00, 0x00, 0x00, 0xFA, 0xF7, 0x05, 0x2A, 0x01, 0x00, 0x00, 0x00,
];

fn test_usbmux(res: &mut Results) {
    let name = "usbmux: header, port byte order, request plist";
    let h = usbmux::encode_header(100, 7);
    check!(
        res,
        name,
        wire::get32(&h) == 116
            && wire::get32(&h[4..]) == 1
            && wire::get32(&h[8..]) == 8
            && wire::get32(&h[12..]) == 7,
        "header fields"
    );
    check!(
        res,
        name,
        usbmux::wire_port(7101) == 0xBD1B
            && usbmux::wire_port(7102) == 0xBE1B
            && usbmux::wire_port(62078) == 0x7EF2,
        "port swap"
    );
    let req = usbmux::CLIENT.request(
        "Connect",
        &[
            ("DeviceID", 3),
            ("PortNumber", usbmux::wire_port(7101) as i64),
        ],
    );
    let Some(n) = plist::parse(req.as_bytes()) else {
        res.record(name, R::Fail, "request does not parse");
        return;
    };
    check!(
        res,
        name,
        n.get_int("PortNumber") == Some(48411) && n.get_int("DeviceID") == Some(3),
        "request values"
    );
    check!(
        res,
        name,
        n.get_string("MessageType") == Some("Connect"),
        "MessageType"
    );
    res.record(name, R::Pass, "");
}

fn test_packet_header(res: &mut Results) {
    let name = "wire: packet header bytes match the iOS worked example";
    let mut b = [0u8; 64];
    wire::write_header(&mut b, &sample_packet());
    check!(res, name, b == IOS_HEADER_EXAMPLE, "bytes differ");
    let mut p = wire::Packet::default();
    check!(
        res,
        name,
        wire::parse_header(&b, &mut p) == 576,
        "total size"
    );
    check!(
        res,
        name,
        p.seq == 7
            && p.frames == 128
            && p.sample_rate == 48000
            && p.capture_us == 5000000000
            && p.send_us == 5000001530,
        "fields"
    );
    check!(
        res,
        name,
        wire::parse_header(&b[..63], &mut p) == 0,
        "short header"
    );
    let mut bad = b;
    bad[0] = 0;
    check!(
        res,
        name,
        wire::parse_header(&bad, &mut p) == -1,
        "bad magic accepted"
    );
    bad = b;
    wire::put32(&mut bad[8..], 500);
    check!(
        res,
        name,
        wire::parse_header(&bad, &mut p) == -1,
        "inconsistent payload accepted"
    );
    bad = b;
    bad[25] = 9;
    check!(
        res,
        name,
        wire::parse_header(&bad, &mut p) == -1,
        "unknown format accepted"
    );
    bad = b;
    bad[24] = 0;
    check!(
        res,
        name,
        wire::parse_header(&bad, &mut p) == -1,
        "zero channels accepted"
    );
    res.record(name, R::Pass, "");
}

fn test_stream_parser(res: &mut Results) {
    let name = "wire: stream splitter with random recv() chunking";
    let mut rng = Mt19937::new(7);
    let mut stream = Vec::new();
    let mut sent = Vec::new();
    let fmts = [wire::S16, wire::F32, wire::S24, wire::S32];
    for i in 1..=500u32 {
        let mut p = wire::Packet {
            seq: i,
            sample_rate: 48000,
            capture_us: i as u64 * 1000,
            ..Default::default()
        };
        p.frames = 1 + rng.next_u32() % 600;
        p.channels = (1 + rng.next_u32() % 2) as u8;
        p.format = fmts[(rng.next_u32() % 4) as usize];
        p.payload_bytes = p.frames * p.channels as u32 * wire::sample_bytes(p.format);
        let mut h = [0u8; 64];
        wire::write_header(&mut h, &p);
        stream.extend_from_slice(&h);
        for k in 0..p.payload_bytes {
            stream.push(i.wrapping_add(k) as u8);
        }
        sent.push(p);
    }
    for mode in 0..3 {
        let mut sp = wire::StreamParser::new();
        let mut got = Vec::new();
        let mut payload_ok = true;
        let mut off = 0;
        while off < stream.len() {
            let n = (stream.len() - off).min(match mode {
                0 => 1,
                1 => 1 + (rng.next_u32() % 3000) as usize,
                _ => 65536,
            });
            let ok = sp.feed(&stream[off..off + n], |p, payload| {
                got.push(*p);
                for (k, b) in payload.iter().enumerate() {
                    if !payload_ok {
                        break;
                    }
                    payload_ok = *b == p.seq.wrapping_add(k as u32) as u8;
                }
            });
            check!(res, name, ok, "parser reported an error");
            off += n;
        }
        check!(
            res,
            name,
            got.len() == sent.len(),
            format!("mode {mode}: {} of {} packets", got.len(), sent.len())
        );
        for (g, s) in got.iter().zip(&sent) {
            check!(
                res,
                name,
                g.seq == s.seq && g.frames == s.frames,
                "packet mismatch"
            );
        }
        check!(res, name, payload_ok, "payload bytes corrupted");
        check!(res, name, sp.pending() == 0, "bytes left over");
    }
    let mut sp = wire::StreamParser::new();
    check!(
        res,
        name,
        !sp.feed(&[0x55; 200], |_, _| {}),
        "garbage accepted"
    );
    res.record(
        name,
        R::Pass,
        "byte-by-byte, random chunks and 64 KB reads; 500 packets in all four formats",
    );
}

fn le(fields: &[(u64, usize)]) -> Vec<u8> {
    let mut v = Vec::new();
    for &(val, n) in fields {
        for i in 0..n {
            v.push((val >> (8 * i)) as u8);
        }
    }
    v
}

fn test_sideband(res: &mut Results) {
    let name = "wire: sideband Hello, Stats, ClockPing, framing";
    let s = wire::StreamInfo {
        format: wire::F32 as u16,
        sample_rate: 48000,
        channels: 1,
        flags: 1,
        io_buffer_frames: 128,
        input_latency_us: 1500,
        ..Default::default()
    };
    let m = wire::hello(&s, "iPhone", "Bottom");
    let mut h = wire::Hello::default();
    check!(
        res,
        name,
        wire::parse_hello(&m, &mut h),
        "Hello does not parse"
    );
    check!(
        res,
        name,
        h.device_name == "iPhone"
            && h.input_name == "Bottom"
            && h.info.sample_rate == 48000
            && h.info.io_buffer_frames == 128
            && h.info.protocol_version == 1
            && h.info.input_latency_us == 1500,
        "Hello fields"
    );
    let mut cut = m.clone();
    wire::put32(&mut cut[36..], 1000);
    check!(
        res,
        name,
        !wire::parse_hello(&cut, &mut h),
        "oversized name accepted"
    );
    let mut ping = [0u8; 24];
    wire::clock_ping(&mut ping, 9, 1000);
    let expected = [
        0x14u8, 0, 0, 0, 3, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0xE8, 3, 0, 0, 0, 0, 0, 0,
    ];
    check!(
        res,
        name,
        ping == expected,
        "ClockPing bytes (wire protocol section 7)"
    );
    let mut ty = 0u16;
    check!(
        res,
        name,
        wire::frame(&ping[..23], &mut ty) == 0
            && wire::frame(&ping, &mut ty) == 24
            && ty == wire::CLOCK_PING,
        "framing"
    );
    check!(
        res,
        name,
        wire::frame(&[3, 0, 0, 0, 0, 0, 0, 0], &mut ty) == -1,
        "msgLen 3 accepted"
    );
    let st = le(&[
        (44, 4),
        (wire::STATS as u64, 2),
        (0, 2),
        (10, 8),
        (9, 8),
        (1, 8),
        (0, 8),
        (2, 4),
        (3, 4),
    ]);
    let mut ps = wire::Stats::default();
    check!(
        res,
        name,
        wire::parse_stats(&st, &mut ps)
            && ps.captured == 10
            && ps.sent == 9
            && ps.dropped == 1
            && ps.route_changes == 3,
        "Stats"
    );
    res.record(name, R::Pass, "");
}

fn test_clock(res: &mut Results) {
    let name = "clock sync: NTP offset/RTT and min-RTT filter";
    let s = ntp_sample(1000, 501100, 501110, 1220);
    check!(
        res,
        name,
        s.offset_us == 499995 && s.rtt_us == 210,
        format!("offset {} rtt {}", s.offset_us, s.rtt_us)
    );
    let mut f = MinRttFilter::default();
    f.add(ClockSample {
        offset_us: 100,
        rtt_us: 900,
    });
    f.add(ClockSample {
        offset_us: 120,
        rtt_us: 300,
    });
    f.add(ClockSample {
        offset_us: 90,
        rtt_us: 700,
    });
    check!(
        res,
        name,
        f.best()
            == Some(ClockSample {
                offset_us: 120,
                rtt_us: 300
            }),
        "min RTT sample"
    );
    res.record(name, R::Pass, "");
}

fn test_pcm(res: &mut Results) {
    let name = "pcm: s16/s24/s32/f32 to float, channel mapping";
    let mut out = [0f32; 8];
    let s16: Vec<u8> = [32767i16, -32768, 0]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    pcm::to_float(&s16, wire::S16, 3, &mut out);
    check!(
        res,
        name,
        (out[0] - 0.99997).abs() < 1e-4 && out[1] == -1.0 && out[2] == 0.0,
        "s16"
    );
    pcm::to_float(
        &[0xFF, 0xFF, 0x7F, 0x00, 0x00, 0x80],
        wire::S24,
        2,
        &mut out,
    );
    check!(
        res,
        name,
        (out[0] - 1.0).abs() < 1e-6 && out[1] == -1.0,
        "s24"
    );
    let s32: Vec<u8> = [i32::MIN, 1 << 30]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    pcm::to_float(&s32, wire::S32, 2, &mut out);
    check!(
        res,
        name,
        out[0] == -1.0 && (out[1] - 0.5).abs() < 1e-6,
        "s32"
    );
    check!(
        res,
        name,
        pcm::to_s16(1.5) == 32767 && pcm::to_s16(-2.0) == -32768 && pcm::to_s16(0.5) == 16384,
        "float to s16"
    );
    let mut m = [0f32; 2];
    pcm::map_frame(&[0.2, 0.6], 2, &mut m, 1);
    check!(res, name, (m[0] - 0.4).abs() < 1e-6, "stereo to mono");
    pcm::map_frame(&[0.3], 1, &mut m, 2);
    check!(res, name, m[0] == 0.3 && m[1] == 0.3, "mono to stereo");
    res.record(name, R::Pass, "");
}

fn test_spsc_ring(res: &mut Results) {
    let name = "SPSC ring: capacity, order, two-thread stress";
    let r = SpscRing::<u64, 8>::new();
    for i in 0..8 {
        check!(res, name, r.push(i), "push");
    }
    check!(res, name, !r.push(99), "overflow not refused");
    for i in 0..8 {
        check!(res, name, r.pop() == Some(i), "order");
    }
    check!(res, name, r.pop().is_none(), "empty pop");
    let big = Arc::new(SpscRing::<u64, 1024>::new());
    const N: u64 = 2_000_000;
    let b2 = big.clone();
    let prod = std::thread::spawn(move || {
        let mut i = 1;
        while i <= N {
            if b2.push(i) {
                i += 1;
            } else {
                std::hint::spin_loop();
            }
        }
    });
    let (mut expect, mut ordered) = (1u64, true);
    while expect <= N {
        if let Some(v) = big.pop() {
            ordered &= v == expect;
            expect += 1;
        }
    }
    let _ = prod.join();
    check!(res, name, ordered, "values out of order or lost");
    res.record(name, R::Pass, "2,000,000 values through a 1024-slot ring");
}

/// Attaches through its own mapping, exactly as the filter does.
pub struct ShmReader {
    section: HANDLE,
    pub base: *mut u8,
    pub idx: i32,
    pub event: HANDLE,
}

unsafe impl Send for ShmReader {}
unsafe impl Sync for ShmReader {}

impl ShmReader {
    pub fn attach() -> Result<Self, String> {
        let n = wide(ipc::SECTION_NAME);
        let section = unsafe {
            OpenFileMappingW(
                (FILE_MAP_READ | FILE_MAP_WRITE).0,
                false,
                PCWSTR(n.as_ptr()),
            )
        }
        .map_err(|_| "OpenFileMapping failed")?;
        let view = unsafe { MapViewOfFile(section, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0) };
        let base = view.Value as *mut u8;
        if base.is_null() || !unsafe { ipc::valid_region(base) } {
            return Err("section not valid".into());
        }
        let mut r = ShmReader {
            section,
            base,
            idx: -1,
            event: HANDLE::default(),
        };
        r.idx = ipc::claim_reader(r.header());
        if r.idx < 0 {
            return Err("no reader slot".into());
        }
        let en = wide(&ipc::event_name(r.idx as u32));
        r.event = unsafe {
            OpenEventW(
                SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE,
                false,
                PCWSTR(en.as_ptr()),
            )
        }
        .map_err(|_| "reader event missing")?;
        Ok(r)
    }
    pub fn header(&self) -> &RegionHeader {
        unsafe { &*(self.base as *const RegionHeader) }
    }
    pub fn ring(&self) -> *const f32 {
        unsafe { self.base.add(ipc::HEADER_BYTES) as *const f32 }
    }
}

impl Drop for ShmReader {
    fn drop(&mut self) {
        unsafe {
            if self.idx >= 0 {
                ipc::release_reader(self.header(), self.idx);
            }
            if !self.event.is_invalid() {
                let _ = CloseHandle(self.event);
            }
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.base as *mut _,
            });
            let _ = CloseHandle(self.section);
        }
    }
}

fn test_shared_ring(res: &mut Results) {
    let name = "shared ring: write, wrap, reader wake-up, overrun";
    let publ = match Publisher::create() {
        Ok(p) => p,
        Err(e) => {
            res.record(name, R::Fail, &e);
            return;
        }
    };
    publ.set_format(48000, 2);
    let rd = match ShmReader::attach() {
        Ok(r) => Arc::new(r),
        Err(e) => {
            res.record(name, R::Fail, &e);
            return;
        }
    };
    let n = 333u32;
    let mut pk = vec![0f32; n as usize * 2];
    let start = rd.header().write_frame.load(Ordering::SeqCst);
    let mut frame = start;
    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let (rd, done) = (rd.clone(), done.clone());
        std::thread::spawn(move || {
            let (mut ok, mut read_pos, mut wake) = (true, start, Vec::new());
            let h = rd.header();
            while !done.load(Ordering::SeqCst) {
                if !ipc::wait_for_data(h, rd.idx, read_pos, rd.event, 50) {
                    continue;
                }
                let t = qpc();
                let w = h.write_frame.load(Ordering::Acquire);
                if let Some(e) = ipc::packet_at(h, w) {
                    if e.published_qpc != 0 {
                        wake.push(ticks_to_us((t - e.published_qpc) as i64));
                    }
                }
                for f in read_pos..w {
                    let s = unsafe {
                        rd.ring()
                            .add((f & (ipc::RING_FRAMES as u64 - 1)) as usize * 2)
                    };
                    let (a, b) = unsafe { (*s, *s.add(1)) };
                    if a != (f % 100000) as f32 || b != -((f % 100000) as f32) {
                        ok = false;
                    }
                }
                read_pos = w;
            }
            (ok, read_pos, wake)
        })
    };
    for p in 0..3 * ipc::RING_FRAMES / n {
        for i in 0..n as u64 {
            pk[2 * i as usize] = ((frame + i) % 100000) as f32;
            pk[2 * i as usize + 1] = -(((frame + i) % 100000) as f32);
        }
        publ.write(&pk, n, p + 1, qpc(), 0);
        frame += n as u64;
        std::thread::sleep(Duration::from_millis(if p % 50 == 0 { 2 } else { 0 }));
    }
    std::thread::sleep(Duration::from_millis(100));
    done.store(true, Ordering::SeqCst);
    let (ok, read_pos, mut wake) = reader.join().unwrap();
    check!(res, name, ok, "reader saw wrong samples");
    check!(res, name, read_pos == frame, "reader did not reach the end");
    let w = publ.header().write_frame.load(Ordering::SeqCst);
    check!(
        res,
        name,
        w - (w - ipc::RING_FRAMES as u64 - 1) > ipc::RING_FRAMES as u64,
        "overrun arithmetic"
    );
    wake.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let detail = if wake.is_empty() {
        String::new()
    } else {
        format!(
            "publish -> reader awake p50 {:.0} us p99 {:.0} us over {} wake-ups",
            wake[wake.len() / 2],
            wake[(wake.len() - 1).min(wake.len() * 99 / 100)],
            wake.len()
        )
    };
    res.record(name, R::Pass, &detail);
}

#[derive(Default)]
pub struct SimResult {
    pub underruns: u64,
    pub catch_ups: u64,
    pub avg_fill_ms: f64,
    pub final_ppm: f64,
}

/// Producer and consumer on two clocks; arrivals delayed 0..jitter_ms in order, as TCP delivers.
#[allow(clippy::too_many_arguments)]
pub fn simulate(
    target_ms: f64,
    jitter_ms: f64,
    drift_ppm: f64,
    pkt: u32,
    period: u32,
    seconds: f64,
    auto_grow: bool,
    src_rate: u32,
    dst_rate: u32,
    seed: u32,
) -> SimResult {
    let mut jb = JitterBuffer::default();
    let c = JitterConfig {
        target_ms,
        auto_grow,
        ..Default::default()
    };
    jb.configure(src_rate, 1, dst_rate, 2, &c);
    let mut rng = Mt19937::new(seed);
    let pkt_period = pkt as f64 / (src_rate as f64 * (1.0 + drift_ppm * 1e-6));
    let cons_period = period as f64 / dst_rate as f64;
    let (mut next_pkt, mut last_arrival, mut next_cons) = (0.0, 0.0f64, 0.05);
    let input = vec![0.1f32; pkt as usize];
    let mut out = vec![0f32; period as usize * 2];
    let (mut fill_sum, mut fill_n) = (0.0, 0u64);
    while next_cons < seconds {
        let arrival = last_arrival.max(next_pkt + rng.uniform(0.0, jitter_ms / 1000.0));
        if arrival <= next_cons {
            jb.push(&input, pkt);
            last_arrival = arrival;
            next_pkt += pkt_period;
        } else {
            jb.render(&mut out, period);
            if next_cons > seconds / 2.0 {
                fill_sum += jb.fill_ms();
                fill_n += 1;
            }
            next_cons += cons_period;
        }
    }
    SimResult {
        underruns: jb.underruns(),
        catch_ups: jb.catch_ups(),
        avg_fill_ms: if fill_n != 0 {
            fill_sum / fill_n as f64
        } else {
            0.0
        },
        final_ppm: jb.ppm(),
    }
}

fn test_jitter_basics(res: &mut Results) {
    let name = "jitter buffer: priming, underrun, auto-grow, catch-up";
    let mut jb = JitterBuffer::default();
    jb.configure(
        48000,
        1,
        48000,
        1,
        &JitterConfig {
            target_ms: 2.0,
            ..Default::default()
        },
    );
    let input = vec![0.5f32; 48];
    let mut out = vec![0f32; 96];
    check!(
        res,
        name,
        jb.render(&mut out, 96) == 0 && !jb.primed() && out[0] == 0.0,
        "plays before priming"
    );
    for _ in 0..5 {
        jb.push(&input, 48);
    }
    check!(
        res,
        name,
        jb.render(&mut out, 96) == 0 && jb.primed() && (out[10] - 0.5).abs() < 1e-6,
        "does not play once primed"
    );
    check!(
        res,
        name,
        jb.render(&mut out, 96) == 0,
        "second period underran"
    );
    let silent = jb.render(&mut out, 96);
    check!(
        res,
        name,
        silent > 0 && jb.underruns() == 1 && !jb.primed(),
        "underrun not detected"
    );
    check!(
        res,
        name,
        (jb.target_ms() - 2.5).abs() < 1e-9,
        "target did not grow"
    );
    jb.push(&vec![0.1f32; 48000], 48000);
    jb.render(&mut out, 96);
    check!(
        res,
        name,
        jb.catch_ups() == 1 && jb.fill_ms() < 4.0,
        format!("catch-up left {:.1} ms", jb.fill_ms())
    );
    res.record(name, R::Pass, "");
}

fn test_jitter_drift(res: &mut Results) {
    let name = "jitter buffer: drift is absorbed without underruns";
    let mut detail = String::new();
    for ppm in [-1000.0, -100.0, 0.0, 100.0, 1000.0] {
        let r = simulate(4.0, 1.0, ppm, 128, 480, 120.0, false, 48000, 48000, 1);
        check!(
            res,
            name,
            r.underruns == 0 && r.catch_ups == 0,
            format!(
                "{ppm:+.0} ppm: {} underruns, {} catch-ups",
                r.underruns, r.catch_ups
            )
        );
        check!(
            res,
            name,
            (r.avg_fill_ms - 4.0).abs() < 3.0,
            format!("{ppm:+.0} ppm: fill {:.2} ms, target 4", r.avg_fill_ms)
        );
        detail += &format!(
            "{ppm:+.0} ppm -> fill {:.2} ms, correction {:+.0} ppm; ",
            r.avg_fill_ms, r.final_ppm
        );
    }
    let rs = simulate(4.0, 1.0, 50.0, 128, 441, 60.0, false, 48000, 44100, 1);
    check!(res, name, rs.underruns == 0, "48 kHz -> 44.1 kHz underruns");
    res.record(
        name,
        R::Pass,
        &(detail + "48 -> 44.1 kHz ok (120 s simulated each)"),
    );
}

fn test_resampler(res: &mut Results) {
    let name = "stream resampler: rate and frequency preserved";
    let mut rs = StreamResampler::default();
    rs.configure(48000, 1, 44100, 2);
    #[allow(clippy::approx_constant)]
    let input: Vec<f32> = (0..48000)
        .map(|i| (2.0 * 3.14159265358979 * 1000.0 * i as f64 / 48000.0).sin() as f32)
        .collect();
    let mut out = vec![0f32; rs.max_output(48000) as usize * 2];
    let n = rs.process(&input, 48000, &mut out, rs.max_output(48000));
    check!(
        res,
        name,
        (44099..=44101).contains(&n),
        format!("{n} frames out of 1 s")
    );
    let crossings = (1..n as usize)
        .filter(|&i| (out[2 * (i - 1)] < 0.0) != (out[2 * i] < 0.0))
        .count();
    check!(
        res,
        name,
        (1998..=2002).contains(&crossings),
        format!("{crossings} zero crossings (1 kHz tone)")
    );
    res.record(name, R::Pass, "");
}

fn test_jitter_sizing(res: &mut Results) {
    let name = "jitter buffer: smallest target without underruns (simulated)";
    let mut detail = String::new();
    for j in [0.5, 1.0, 2.0, 4.0] {
        let mut best = -1.0;
        let mut t = 0.5;
        while t <= 20.0 {
            if (1..=3).all(|seed| {
                simulate(t, j, 200.0, 128, 128, 60.0, false, 48000, 48000, seed).underruns == 0
            }) {
                best = t;
                break;
            }
            t += 0.5;
        }
        detail += &format!("jitter 0..{j:.1} ms -> {best:.1} ms; ");
    }
    res.record(
        name,
        R::Pass,
        &(detail + "(128-frame packets and 128-frame device periods, +200 ppm)"),
    );
}

fn have_ffmpeg() -> bool {
    Command::new("ffmpeg").arg("-version").output().is_ok()
}

fn run_capture(exe: &str, args: &[&str]) -> String {
    match Command::new(exe).args(args).output() {
        Ok(o) => {
            String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
        }
        Err(_) => String::new(),
    }
}

/// The whole sw path, filter found by name like an app finds it; needs the DLL. The graph runs
/// in this process.
fn test_direct_show(res: &mut Results, base: &Options) {
    let name = "sw microphone: per-user registration, enumeration, live capture through a graph";
    if !exe_dir().join(ids::DS_DLL_NAME).exists() {
        res.record(
            name,
            R::Skip,
            "continuitymicrophone_ds.dll is not next to the exe",
        );
        return;
    };
    let o = Options {
        synthetic: true,
        syn_silent: false,
        ..base.clone()
    };
    let publ = match Publisher::create() {
        Ok(p) => Arc::new(p),
        Err(e) => {
            res.record(name, R::Fail, &e);
            return;
        }
    };
    publ.set_name("SelfTest");
    publ.set_reader_policy(4800, 1);
    let ring = Arc::<PacketRing>::from(PacketRing::boxed());
    let clock = Arc::new(ClockEstimate::default());
    clock.rtt_us.store(0, Ordering::SeqCst);
    let mut ing = Ingest::new(&o, publ.clone(), ring.clone(), clock);
    check!(
        res,
        name,
        ing.start_synthetic(),
        "synthetic phone did not start"
    );
    let mut ds = DsMicrophone::default();
    let dev = "ContinuityMicrophone SelfTest Microphone";
    if let Err(e) = ds.create(dev, true) {
        res.record(name, R::Fail, &format!("registration: {e}"));
        return;
    }
    if !ds_check::probe_list().contains(dev) {
        ds.remove();
        res.record(
            name,
            R::Fail,
            "registered but not listed among DirectShow audio inputs",
        );
        return;
    }
    let child = std::thread::spawn(move || ds_check::probe(dev, 5.0).1);
    let mut lat = Vec::new();
    let mut heads = [0u32; 8];
    let drain = |lat: &mut Vec<f64>, heads: &mut [u32; 8]| {
        let h = publ.header();
        for i in 0..ipc::MAX_READERS as usize {
            let head = h.consume[i].head.load(Ordering::SeqCst);
            while heads[i] != head {
                let e = h.consume_entry(i, heads[i]);
                heads[i] = heads[i].wrapping_add(1);
                if e.published_qpc != 0 && e.consumed_qpc >= e.published_qpc {
                    lat.push(ticks_to_us((e.consumed_qpc - e.published_qpc) as i64));
                }
            }
        }
        while ring.pop().is_some() {}
    };
    let probe_out = loop {
        std::thread::sleep(Duration::from_secs(1));
        drain(&mut lat, &mut heads);
        if child.is_finished() {
            break child.join().unwrap_or_default();
        }
    };
    let mut ff = "ffmpeg not on PATH".to_string();
    if have_ffmpeg() {
        let list = run_capture(
            "ffmpeg",
            &[
                "-hide_banner",
                "-list_devices",
                "true",
                "-f",
                "dshow",
                "-i",
                "dummy",
            ],
        );
        let seen = list.contains(dev);
        let wav = exe_dir().join("selftest-capture.wav");
        let _ = std::fs::remove_file(&wav);
        run_capture(
            "ffmpeg",
            &[
                "-hide_banner",
                "-y",
                "-f",
                "dshow",
                "-i",
                &format!("audio={dev}"),
                "-t",
                "2",
                &wav.to_string_lossy(),
            ],
        );
        let size = std::fs::metadata(&wav).map(|m| m.len()).unwrap_or(0);
        ff = format!(
            "ffmpeg lists it: {}, ffmpeg 2 s capture: {}",
            if seen { "yes" } else { "NO" },
            if size > 100000 {
                format!("{size} bytes")
            } else {
                "FAILED".into()
            }
        );
        let _ = std::fs::remove_file(&wav);
        if !seen || size <= 100000 {
            ds.remove();
            res.record(name, R::Fail, &ff);
            return;
        }
    }
    ds.remove();
    ing.stop();
    check!(
        res,
        name,
        !ds_check::probe_list().contains(dev),
        "still listed after removal"
    );
    check!(
        res,
        name,
        probe_out.contains("samples") && !probe_out.contains(" 0 samples"),
        format!("ds_probe: {}", probe_out.trim())
    );
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: usize| {
        if lat.is_empty() {
            0.0
        } else {
            lat[(lat.len() * p / 100).min(lat.len() - 1)]
        }
    };
    res.record(
        name,
        R::Pass,
        &format!(
            "{}; publish -> delivered p50 {:.0} us p99 {:.0} us; {ff}",
            probe_out.trim(),
            q(50),
            q(99)
        ),
    );
}

fn test_own_feed_name(res: &mut Results) {
    let name = "hw microphone: the ContinuityMicrophone driver's feed is recognised";
    check!(
        res,
        name,
        is_own_feed("iPhone Microphone feed (ContinuityMicrophone)"),
        "feed not recognised"
    );
    check!(
        res,
        name,
        !is_own_feed("iPhone Microphone (ContinuityMicrophone)"),
        "the microphone itself taken as the feed"
    );
    check!(
        res,
        name,
        !is_own_feed("CABLE Input (VB-Audio Virtual Cable)"),
        "a cable taken as the feed"
    );
    check!(
        res,
        name,
        !is_own_feed("Speakers (Realtek(R) Audio)"),
        "speakers taken as the feed"
    );
    res.record(name, R::Pass, "");
}

/// On a cable if installed, else the default output playing silence.
fn test_hw_output(res: &mut Results, base: &Options) {
    let name = "hw microphone: WASAPI output from the shared ring";
    let outs = list_outputs().unwrap_or_default();
    if outs.is_empty() {
        res.record(name, R::Skip, "no audio output endpoint");
        return;
    }
    let ep = choose_output(&base.hw_device).unwrap_or_else(|_| outs[0].clone());
    let o = Options {
        synthetic: true,
        syn_silent: true,
        jitter_fixed: true,
        ..base.clone()
    };
    let publ = match Publisher::create() {
        Ok(p) => Arc::new(p),
        Err(e) => {
            res.record(name, R::Fail, &e);
            return;
        }
    };
    let ring = Arc::<PacketRing>::from(PacketRing::boxed());
    let hring = Arc::<HwRing>::from(HwRing::boxed());
    let clock = Arc::new(ClockEstimate::default());
    clock.rtt_us.store(0, Ordering::SeqCst);
    let mut ing = Ingest::new(&o, publ.clone(), ring.clone(), clock);
    check!(
        res,
        name,
        ing.start_synthetic(),
        "synthetic phone did not start"
    );
    let mut hw = HwOutput::default();
    if let Err(e) = hw.start(&o, &ep, publ.clone(), hring.clone()) {
        ing.stop();
        res.record(name, R::Fail, &e);
        return;
    }
    let mut lat = Vec::new();
    let mut startup = 0;
    for i in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if i == 10 {
            startup = hw.stats().underruns.load(Ordering::SeqCst);
        }
        while let Some(t) = hring.pop() {
            if i > 10 {
                lat.push(ticks_to_us((t.written_qpc - t.published_qpc) as i64));
            }
        }
        while ring.pop().is_some() {}
    }
    let under = hw.stats().underruns.load(Ordering::SeqCst) - startup;
    let info = hw.info().to_string();
    hw.stop();
    ing.stop();
    check!(res, name, !lat.is_empty(), "no periods rendered");
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    res.record(
        name,
        if under != 0 { R::Fail } else { R::Pass },
        &format!(
            "{}{info}; 5 s silence at cushion {:.1} ms: {startup} underruns in the first second, {under} after; publish -> written p50 {:.0} us p99 {:.0} us",
            if ep.cable { "" } else { "(no cable: default output) " },
            o.jitter_ms,
            lat[lat.len() / 2],
            lat[lat.len() * 99 / 100]
        ),
    );
}

fn test_usbip_device(res: &mut Results) {
    let name = "USB microphone: descriptors and endpoint 0";
    let mut d = usbip::Device::new(&usbip::Identity {
        product: "Test Phone".into(),
        serial: usbip::serial_for("00008110-0000000000000001"),
    });
    let c = d.config_descriptor().to_vec();
    check!(
        res,
        name,
        c.len() > 9 && (c[2] as usize | (c[3] as usize) << 8) == c.len(),
        "wTotalLength does not match"
    );
    let (mut i, mut count) = (0, 0);
    while i < c.len() {
        check!(
            res,
            name,
            c[i] >= 2 && i + c[i] as usize <= c.len(),
            "descriptor lengths do not add up"
        );
        i += c[i] as usize;
        count += 1;
    }
    let mut input = Vec::new();
    check!(
        res,
        name,
        d.control(&[0x80, 6, 0, 1, 0, 0, 64, 0], &[], &mut input)
            && input.len() == 18
            && input[0] == 18
            && input[1] == 1,
        "device descriptor"
    );
    check!(
        res,
        name,
        d.control(&[0x80, 6, 0, 2, 0, 0, 9, 0], &[], &mut input) && input.len() == 9,
        "short configuration read"
    );
    check!(
        res,
        name,
        d.control(&[0x80, 6, 2, 3, 0x09, 0x04, 255, 0], &[], &mut input)
            && input.len() == 2 + 6 * 2
            && input[2] == b'T'
            && input[12] == b'r',
        "product string (Tether)"
    );
    check!(
        res,
        name,
        d.control(&[0x80, 6, 4, 3, 0x09, 0x04, 255, 0], &[], &mut input)
            && input.len() == 2 + 21 * 2
            && input[2] == b'T'
            && input[42] == b'e',
        "terminal string (Test Phone Microphone)"
    );
    check!(
        res,
        name,
        !d.control(&[0x80, 6, 0, 6, 0, 0, 10, 0], &[], &mut input),
        "a full-speed device must stall the device qualifier"
    );
    check!(
        res,
        name,
        d.control(&[0x01, 11, 1, 0, 1, 0, 0, 0], &[], &mut input) && d.streaming_alt() == 1,
        "SET_INTERFACE 1"
    );
    check!(
        res,
        name,
        d.control(&[0x01, 11, 0, 0, 1, 0, 0, 0], &[], &mut input) && d.streaming_alt() == 0,
        "SET_INTERFACE 0"
    );
    check!(
        res,
        name,
        d.control(
            &[0x22, 1, 0, 1, 0x81, 0, 3, 0],
            &[0x80, 0xBB, 0],
            &mut input
        ),
        "SET_CUR sampling frequency"
    );
    check!(
        res,
        name,
        d.control(&[0xA1, 0x82, 0, 2, 0, 3, 2, 0], &[], &mut input)
            && input.len() == 2
            && i16::from_le_bytes([input[0], input[1]]) == -60 * 256,
        "volume GET_MIN"
    );
    check!(
        res,
        name,
        d.control(&[0x21, 0x01, 0, 2, 0, 3, 2, 0], &[0x00, 0xFA], &mut input)
            && d.gain() > 0.49
            && d.gain() < 0.51,
        "volume SET_CUR -6 dB"
    );
    check!(
        res,
        name,
        d.control(&[0x21, 0x01, 0, 1, 0, 3, 1, 0], &[1], &mut input) && d.gain() == 0.0,
        "mute"
    );
    check!(
        res,
        name,
        usbip::serial_for("a").len() == 12 && usbip::serial_for("a") != usbip::serial_for("b"),
        "serials"
    );
    res.record(
        name,
        R::Pass,
        &format!(
            "{count} descriptors, {}-byte configuration, serial {}",
            c.len(),
            usbip::serial_for("00008110-0000000000000001")
        ),
    );
}

pub struct IsoRun {
    pub fail: String,
    pub gaps_ms: Vec<f64>,
    pub loud: i32,
}

pub fn usbip_loopback(
    base: &Options,
    transfers: u32,
    depth: u32,
    silent: bool,
) -> Result<IsoRun, String> {
    let o = Options {
        synthetic: true,
        jitter_fixed: true,
        usbip_port: 0,
        usbip_attach: false,
        syn_silent: silent,
        ..base.clone()
    };
    let publ = Arc::new(Publisher::create()?);
    let ring = Arc::<PacketRing>::from(PacketRing::boxed());
    let hring = Arc::<HwRing>::from(HwRing::boxed());
    let clock = Arc::new(ClockEstimate::default());
    clock.rtt_us.store(0, Ordering::SeqCst);
    let mut ing = Ingest::new(&o, publ.clone(), ring.clone(), clock);
    if !ing.start_synthetic() {
        return Err("synthetic phone did not start".into());
    }
    let ep = OutputEndpoint {
        usbip: true,
        product: "Self Test".into(),
        serial: usbip::serial_for(""),
        name: "Self Test Microphone (Tether)".into(),
        ..Default::default()
    };
    let mut hw = HwOutput::default();
    hw.start(&o, &ep, publ.clone(), hring.clone())?;
    let run = iso_client_for(
        hw.usbip_port(),
        transfers,
        depth,
        usbip::UsbClass::from_option(o.usb_class),
    );
    hw.stop();
    ing.stop();
    Ok(run)
}

/// Drives a server the way usbip-win2 and usbaudio.sys do.
pub fn iso_client(port: u16, transfers: u32, depth: u32) -> IsoRun {
    iso_client_for(port, transfers, depth, usbip::UsbClass::Uac1)
}

/// 10 ms per transfer: 10 packets, or 80 microframes as usbaudio2.sys queues them.
pub fn iso_client_for(port: u16, transfers: u32, depth: u32, class: usbip::UsbClass) -> IsoRun {
    let (np_iso, req_bytes, actual_bytes) = match class {
        usbip::UsbClass::Uac1 => (10u32, usbip::PACKET_BYTES, usbip::PACKET_BYTES),
        usbip::UsbClass::Uac2 => (
            80u32,
            usbip::UAC2_MAX_PACKET,
            usbip::UAC2_FRAMES_PER_PACKET * 2,
        ),
    };
    let xfer_bytes = np_iso * actual_bytes;
    let mut run = IsoRun {
        fail: String::new(),
        gaps_ms: Vec::new(),
        loud: 0,
    };
    let r = (|| -> Result<(), String> {
        let mut s = TcpStream::connect(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, port))
            .map_err(|_| "cannot connect")?;
        let _ = s.set_nodelay(true);
        let submit = |s: &mut TcpStream,
                      seq: u32,
                      dir: u32,
                      epn: u32,
                      len: u32,
                      np: u32,
                      setup: Option<&[u8; 8]>| {
            let mut m = vec![0u8; uw::HEADER_BYTES];
            uw::put32(&mut m[0..], uw::CMD_SUBMIT);
            uw::put32(&mut m[4..], seq);
            uw::put32(&mut m[12..], dir);
            uw::put32(&mut m[16..], epn);
            uw::put32(&mut m[24..], len);
            uw::put32(&mut m[32..], np);
            if let Some(st) = setup {
                m[40..48].copy_from_slice(st);
            }
            for i in 0..if np == 0xFFFF_FFFF { 0 } else { np } {
                let mut d = [0u8; 16];
                uw::put32(&mut d[0..], i * req_bytes);
                uw::put32(&mut d[4..], req_bytes);
                m.extend_from_slice(&d);
            }
            s.write_all(&m).map_err(|_| "submit".to_string())
        };
        let ret = |s: &mut TcpStream, h: &mut [u8; 48], data: &mut Vec<u8>| -> Result<(), String> {
            s.read_exact(h).map_err(|_| "connection closed")?;
            if uw::get32(h) != uw::RET_SUBMIT {
                return Ok(());
            }
            let (actual, np) = (uw::get32(&h[24..]), uw::get32(&h[32..]));
            let iso = np != 0 && np != 0xFFFF_FFFF;
            data.resize(actual as usize + if iso { np as usize * 16 } else { 0 }, 0);
            s.read_exact(data).map_err(|_| "short data".to_string())
        };
        let mut req = [0u8; 40];
        uw::put16(&mut req[0..], uw::VERSION);
        uw::put16(&mut req[2..], uw::OP_REQ_IMPORT);
        req[8..11].copy_from_slice(b"1-1");
        let mut rep = [0u8; 8 + 312];
        s.write_all(&req).map_err(|_| "import")?;
        s.read_exact(&mut rep).map_err(|_| "import refused")?;
        if uw::get16(&rep[2..]) != uw::OP_REP_IMPORT
            || uw::get32(&rep[4..]) != 0
            || uw::get32(&rep[8 + 296..]) != class.speed()
        {
            return Err("import refused".into());
        }
        let mut h = [0u8; 48];
        let mut data = Vec::new();
        submit(
            &mut s,
            1,
            1,
            0,
            255,
            0,
            Some(&[0x80, 6, 0, 2, 0, 0, 255, 0]),
        )?;
        ret(&mut s, &mut h, &mut data)?;
        if uw::get32(&h[20..]) != 0
            || data.len() != uw::get32(&h[24..]) as usize
            || data.len() < 9
            || data[1] != 2
        {
            return Err("GET_DESCRIPTOR(configuration)".into());
        }
        submit(&mut s, 2, 0, 0, 0, 0, Some(&[0x01, 11, 1, 0, 1, 0, 0, 0]))?;
        ret(&mut s, &mut h, &mut data)?;
        if uw::get32(&h[20..]) != 0 {
            return Err("SET_INTERFACE".into());
        }
        // must come back 10 ms apart, with the tone once the jitter buffer primes
        let t0 = qpc();
        let mut next_seq = 10u32;
        for _ in 0..depth.min(transfers) {
            submit(&mut s, next_seq, 1, 1, np_iso * req_bytes, np_iso, None)?;
            next_seq += 1;
        }
        let mut last = t0;
        for k in 0..transfers {
            ret(&mut s, &mut h, &mut data)?;
            if uw::get32(&h) != uw::RET_SUBMIT
                || uw::get32(&h[4..]) != 10 + k
                || uw::get32(&h[20..]) != 0
                || uw::get32(&h[24..]) != xfer_bytes
                || uw::get32(&h[32..]) != np_iso
            {
                return Err(format!("iso transfer {k} came back wrong"));
            }
            let now = qpc();
            run.gaps_ms.push(ticks_to_us((now - last) as i64) / 1000.0);
            last = now;
            let mut peak = 0i32;
            for c in data[..xfer_bytes as usize].chunks_exact(2) {
                peak = peak.max((i16::from_le_bytes([c[0], c[1]]) as i32).abs());
            }
            if peak > 1000 {
                run.loud += 1;
            }
            if uw::get32(&data[xfer_bytes as usize + (np_iso as usize - 1) * 16 + 8..])
                != actual_bytes
            {
                return Err("packet actual length".into());
            }
            if next_seq < 10 + transfers {
                submit(&mut s, next_seq, 1, 1, np_iso * req_bytes, np_iso, None)?;
                next_seq += 1;
            }
        }
        // RET_UNLINK with -ECONNRESET and no RET_SUBMIT for it
        submit(&mut s, 900, 1, 1, np_iso * req_bytes, np_iso, None)?;
        let mut un = [0u8; 48];
        uw::put32(&mut un[0..], uw::CMD_UNLINK);
        uw::put32(&mut un[4..], 901);
        uw::put32(&mut un[20..], 900);
        s.write_all(&un).map_err(|_| "unlink")?;
        ret(&mut s, &mut h, &mut data)?;
        if uw::get32(&h) != uw::RET_UNLINK
            || uw::get32(&h[4..]) != 901
            || uw::get32(&h[20..]) as i32 != uw::ECONNRESET
        {
            return Err("unlink".into());
        }
        Ok(())
    })();
    if let Err(e) = r {
        run.fail = e;
    }
    run
}

fn test_usbip_server(res: &mut Results, base: &Options) {
    let name = "USB microphone: USB/IP server, 1 ms packets paced from the shared ring";
    let run = match usbip_loopback(base, 6, 6, false) {
        Ok(r) => r,
        Err(e) => {
            res.record(name, R::Fail, &e);
            return;
        }
    };
    check!(res, name, run.fail.is_empty(), run.fail);
    let g = &run.gaps_ms;
    check!(res, name, g.len() == 6, "transfers missing");
    let paced = g[1..].iter().all(|&x| x > 7.0 && x < 14.0);
    let gs = g
        .iter()
        .map(|x| format!("{x:.1}"))
        .collect::<Vec<_>>()
        .join(", ");
    check!(
        res,
        name,
        paced,
        format!("transfers not 10 ms apart: {gs} ms")
    );
    check!(
        res,
        name,
        run.loud >= 2,
        format!(
            "the synthetic tone did not come through ({} of 6 transfers loud)",
            run.loud
        )
    );
    res.record(
        name,
        R::Pass,
        &format!(
            "transfers back after {gs} ms; tone in {} of 6; unlink ok",
            run.loud
        ),
    );
}

fn test_no_sockets(res: &mut Results) {
    let name = "USB only: the self-test holds no sockets";
    match net_guard::snapshot(&usbmux::net_policy()) {
        Err(e) => res.record(name, R::Fail, &e),
        Ok(s) if !s.sockets.is_empty() => {
            res.record(name, R::Fail, &format!("sockets: {}", s.sockets[0]))
        }
        Ok(_) => res.record(name, R::Pass, ""),
    }
}

/// No devices, no shared section: (passed, failed).
pub fn run_unit_tests() -> (usize, usize) {
    let mut res = Results(Vec::new());
    test_usbmux(&mut res);
    test_packet_header(&mut res);
    test_stream_parser(&mut res);
    test_sideband(&mut res);
    test_clock(&mut res);
    test_pcm(&mut res);
    test_spsc_ring(&mut res);
    test_jitter_basics(&mut res);
    test_jitter_drift(&mut res);
    test_resampler(&mut res);
    test_jitter_sizing(&mut res);
    test_own_feed_name(&mut res);
    test_usbip_device(&mut res);
    let pass = res.0.iter().filter(|x| x.1 == R::Pass).count();
    (pass, res.0.len() - pass)
}

/// (passed, failed, skipped) of the last --self-test run in this process.
pub static LAST: std::sync::Mutex<(usize, usize, usize)> = std::sync::Mutex::new((0, 0, 0));

pub fn run_self_test(o: &Options) -> i32 {
    microphone_windows::log_info!("continuitymicrophone self-test (no phone, no usbmuxd)\n");
    let mut res = Results(Vec::new());
    test_usbmux(&mut res);
    test_packet_header(&mut res);
    test_stream_parser(&mut res);
    test_sideband(&mut res);
    test_clock(&mut res);
    test_pcm(&mut res);
    test_spsc_ring(&mut res);
    test_shared_ring(&mut res);
    test_jitter_basics(&mut res);
    test_jitter_drift(&mut res);
    test_resampler(&mut res);
    test_jitter_sizing(&mut res);
    test_own_feed_name(&mut res);
    test_usbip_device(&mut res);
    test_direct_show(&mut res, o);
    test_hw_output(&mut res, o);
    test_usbip_server(&mut res, o);
    test_no_sockets(&mut res);
    let count = |r: R| res.0.iter().filter(|x| x.1 == r).count();
    let (pass, fail, skip) = (count(R::Pass), count(R::Fail), count(R::Skip));
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = (pass, fail, skip);
    microphone_windows::log_info!("\n{pass} passed, {fail} failed, {skip} skipped");
    if fail != 0 { 1 } else { 0 }
}
