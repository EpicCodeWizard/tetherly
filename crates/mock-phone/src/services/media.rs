//! The streaming services. `camera` (CameraWire): the interactive channel gets the camera's
//! Hello, the realtime one the H.264 clip cut at each access unit delimiter, one piece per
//! frame, looped. `microphone` (MicrophoneWire): the interactive sideband gets Hello (16-bit
//! PCM, 48 kHz, mono) and answers clock pings; the realtime channel gets a 440 Hz tone in 5 ms
//! packets with the phone's capture clock.

use crate::link::Accepted;
use crate::MockPhone;
use datalink::Priority;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn camera_hello(name: &str, w: u32, h: u32, fps: u32) -> Vec<u8> {
    let name = name.as_bytes();
    let mut b = vec![0u8; 44 + name.len()];
    let n = (b.len() - 4) as u32;
    b[0..4].copy_from_slice(&n.to_le_bytes());
    b[4] = 1; // Hello
    b[8] = 1; // protocol 1
    b[10] = 1; // H.264
    b[12] = 1; // constrained baseline
    b[14] = 42; // level 4.2
    for (o, v) in [(16, w), (20, h), (24, fps), (28, 1), (32, 4), (40, name.len() as u32)] {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    b[44..].copy_from_slice(name);
    b
}

/// The clip's pieces: cut right after every AUD (00 00 00 01 09 xx), as the phone sends it.
fn pieces(file: &[u8]) -> Vec<(usize, usize)> {
    let mut cuts: Vec<usize> = file.windows(5).enumerate().filter(|(_, w)| *w == [0, 0, 0, 1, 9]).map(|(i, _)| i + 6).filter(|&i| i <= file.len()).collect();
    if cuts.first() != Some(&0) {
        cuts.insert(0, 0);
    }
    cuts.push(file.len());
    cuts.dedup();
    cuts.windows(2).map(|w| (w[0], w[1])).collect()
}

pub fn camera(m: Arc<MockPhone>, clip: Arc<Vec<u8>>) -> impl Fn(Accepted) + Send + Sync {
    let cuts = Arc::new(pieces(&clip));
    move |a: Accepted| {
        let (m, clip, cuts) = (m.clone(), clip.clone(), cuts.clone());
        tokio::spawn(async move {
            let (mut rd, mut wr) = tokio::io::split(a.io);
            if a.priority == Priority::Realtime {
                let frame = Duration::from_micros(16_667);
                let mut next = tokio::time::Instant::now();
                loop {
                    for &(s, e) in cuts.iter() {
                        next += frame;
                        tokio::time::sleep_until(next).await;
                        if wr.write_all(&clip[s..e]).await.is_err() {
                            return;
                        }
                    }
                }
            }
            if wr.write_all(&camera_hello(&m.device_name(), 1920, 1080, 60)).await.is_err() {
                return;
            }
            let mut sink = [0u8; 256];
            while matches!(rd.read(&mut sink).await, Ok(n) if n > 0) {}
        });
    }
}

// microphone wire (microphone_ios::wire, version 1)
const HELLO: u16 = 1;
const CLOCK_PING: u16 = 3;
const CLOCK_PONG: u16 = 4;
const HELLO_FIXED: usize = 40;
const PONG_SIZE: usize = 40;
const PACKET_MAGIC: u32 = 0x3141_4D43;
const HEADER_SIZE: usize = 64;
const S16: u8 = 1;
const RATE: u32 = 48_000;
const FRAMES: u32 = 240;

fn mic_hello(device: &str, input: &str) -> Vec<u8> {
    let mut m = vec![0u8; HELLO_FIXED + device.len() + input.len()];
    let n = m.len() as u32 - 4;
    m[0..4].copy_from_slice(&n.to_le_bytes());
    m[4..6].copy_from_slice(&HELLO.to_le_bytes());
    m[8..10].copy_from_slice(&1u16.to_le_bytes()); // protocol
    m[10..12].copy_from_slice(&(S16 as u16).to_le_bytes());
    m[12..16].copy_from_slice(&RATE.to_le_bytes());
    m[16..18].copy_from_slice(&1u16.to_le_bytes()); // mono
    m[18..20].copy_from_slice(&1u16.to_le_bytes()); // voice processing
    m[20..24].copy_from_slice(&FRAMES.to_le_bytes());
    m[24..28].copy_from_slice(&5000u32.to_le_bytes()); // input latency, us
    // codec 0 (PCM), codec frames 0
    m[32..36].copy_from_slice(&(device.len() as u32).to_le_bytes());
    m[36..40].copy_from_slice(&(input.len() as u32).to_le_bytes());
    m[HELLO_FIXED..HELLO_FIXED + device.len()].copy_from_slice(device.as_bytes());
    m[HELLO_FIXED + device.len()..].copy_from_slice(input.as_bytes());
    m
}

fn clock() -> u64 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    // the phone's own monotonic clock, in microseconds
    T0.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1_000_000_000
}

pub fn microphone(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let m = m.clone();
        tokio::spawn(async move {
            let (mut rd, mut wr) = tokio::io::split(a.io);
            if a.priority == Priority::Realtime {
                let mut next = tokio::time::Instant::now();
                let (mut seq, mut sample) = (0u32, 0u64);
                let payload = FRAMES as usize * 2;
                loop {
                    next += Duration::from_micros(5000);
                    tokio::time::sleep_until(next).await;
                    let mut p = vec![0u8; HEADER_SIZE + payload];
                    let now = clock();
                    p[0..4].copy_from_slice(&PACKET_MAGIC.to_le_bytes());
                    p[4..6].copy_from_slice(&(HEADER_SIZE as u16).to_le_bytes());
                    p[8..12].copy_from_slice(&(payload as u32).to_le_bytes());
                    p[12..16].copy_from_slice(&seq.to_le_bytes());
                    p[16..20].copy_from_slice(&FRAMES.to_le_bytes());
                    p[20..24].copy_from_slice(&RATE.to_le_bytes());
                    p[24] = 1;
                    p[25] = S16;
                    p[32..40].copy_from_slice(&sample.to_le_bytes());
                    p[40..48].copy_from_slice(&(now - 5000).to_le_bytes());
                    p[48..56].copy_from_slice(&(now - 300).to_le_bytes());
                    p[56..64].copy_from_slice(&now.to_le_bytes());
                    for i in 0..FRAMES as usize {
                        let t = (sample + i as u64) as f32 / RATE as f32;
                        let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 6000.0) as i16;
                        p[HEADER_SIZE + i * 2..HEADER_SIZE + i * 2 + 2].copy_from_slice(&v.to_le_bytes());
                    }
                    if wr.write_all(&p).await.is_err() {
                        return;
                    }
                    seq = seq.wrapping_add(1);
                    sample += FRAMES as u64;
                }
            }
            if wr.write_all(&mic_hello(&m.device_name(), "iPhone Microphone")).await.is_err() {
                return;
            }
            // the PC's messages: the codec request (PCM it is) and clock pings
            let mut buf = vec![0u8; 4096];
            loop {
                if rd.read_exact(&mut buf[..8]).await.is_err() {
                    return;
                }
                let len = u32::from_le_bytes(buf[0..4].try_into().unwrap_or_default()) as usize;
                if !(4..=4092).contains(&len) {
                    return;
                }
                let ty = u16::from_le_bytes([buf[4], buf[5]]);
                if rd.read_exact(&mut buf[8..len + 4]).await.is_err() {
                    return;
                }
                if ty == CLOCK_PING && len + 4 >= 24 {
                    let t2 = clock();
                    let mut pong = [0u8; PONG_SIZE];
                    pong[0..4].copy_from_slice(&(PONG_SIZE as u32 - 4).to_le_bytes());
                    pong[4..6].copy_from_slice(&CLOCK_PONG.to_le_bytes());
                    pong[8..12].copy_from_slice(&buf[8..12]);
                    pong[16..24].copy_from_slice(&buf[16..24]);
                    pong[24..32].copy_from_slice(&t2.to_le_bytes());
                    pong[32..40].copy_from_slice(&clock().to_le_bytes());
                    if wr.write_all(&pong).await.is_err() {
                        return;
                    }
                }
            }
        });
    }
}
