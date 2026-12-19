//! The coordination channel over Bluetooth LE, and the choice between it and the cable.
//!
//! The control session is the same newline JSON on both transports; only the byte pipe differs.
//! Over Bluetooth the PC is the GATT peripheral (its link service: a notify characteristic PC to
//! phone, a write-with-response characteristic phone to PC, both encrypted) and the phone app the
//! central, on the bond setup made. The PC's side is supplied by the app through [`BleConnector`]
//! (it lives in the `bluetooth` crate: `bluetooth::coord`, `bluetooth::link_gatt`), so this crate
//! keeps no Bluetooth dependency.
//!
//! Framing, identical on the phone (`BLEFraming.swift`): a segment of the byte stream is
//! `[len_hi, len_lo] + payload` (1..=65535, big endian); segments are cut into chunks of at most
//! `ATT_MTU - 3` bytes (20 at the default MTU 23), one write or notification each. Bulk data
//! (the P2PE/P2PF/P2PM/P2PS/P2PR frames) never travels here: it runs over the methods under test.

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// The PC's link service (`bluetooth::link_gatt` has the same).
pub const SERVICE_UUID: &str = "0000FFF1-0000-1000-8000-00805F9B34FB";
/// Notify, encryption required: PC to phone.
pub const PC_TO_PHONE_UUID: &str = "8B1F5A31-6C2D-4E37-9A41-7D5E0C3B2F10";
/// Write with response, encryption required: phone to PC.
pub const PHONE_TO_PC_UUID: &str = "8B1F5A32-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const MIN_MTU: usize = 23;
pub const ATT_OVERHEAD: usize = 3;
pub const MAX_SEGMENT: usize = 8192;

pub trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}
/// Any byte pipe the control session can run on.
pub type Stream = Box<dyn AsyncStream>;

/// Which transport the user allows. The UI offers two: "Bluetooth" (`Auto`: Bluetooth when the
/// phone is reachable, else the cable) and "Wired only". `Bluetooth` (no fallback) is for tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportChoice {
    #[default]
    Auto,
    Bluetooth,
    Wired,
}

/// The transport a session actually ran on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsedTransport {
    Bluetooth,
    Cable,
    /// A channel of the PC to phone data link (any of its transports, Wi-Fi included), supplied
    /// through [`ProbeOpts::coord`](crate::ProbeOpts::coord).
    DataLink,
}

/// Supplies the coordination stream from outside this crate (the data link's `_probe` channel).
/// Set: [`crate::probe::open`] uses it and nothing else.
pub trait CoordOpener: std::fmt::Debug + Send + Sync {
    fn open(&self) -> BoxFut<Result<Stream, String>>;
}

pub use crate::BoxFut;

/// One write to the phone's PC-to-phone characteristic (write with response: it returns when the
/// phone acknowledged).
pub trait GattWriter: Send + Sync {
    fn write(&self, chunk: Vec<u8>) -> BoxFut<Result<(), String>>;
}

/// An open GATT link: the negotiated ATT MTU, the writer, and the notifications from the phone.
pub struct GattLink {
    pub mtu: usize,
    pub writer: Arc<dyn GattWriter>,
    pub notifications: mpsc::UnboundedReceiver<Vec<u8>>,
}

/// Opens the GATT link to the paired phone (the app implements it with WinRT).
pub trait BleConnector: std::fmt::Debug + Send + Sync {
    fn connect(&self) -> BoxFut<Result<GattLink, String>>;
}

// ---------------------------------------------------------------------- framing

pub fn chunk_size(mtu: usize) -> usize {
    mtu.max(MIN_MTU) - ATT_OVERHEAD
}

/// Frames `bytes` and cuts them into chunks of at most `chunk` bytes.
pub fn frame_chunks(bytes: &[u8], chunk: usize) -> Vec<Vec<u8>> {
    let mut framed = Vec::with_capacity(bytes.len() + 2 * (bytes.len() / MAX_SEGMENT + 1));
    for seg in bytes.chunks(MAX_SEGMENT) {
        framed.extend_from_slice(&(seg.len() as u16).to_be_bytes());
        framed.extend_from_slice(seg);
    }
    framed.chunks(chunk.max(1)).map(<[u8]>::to_vec).collect()
}

/// Rebuilds segments from chunks.
#[derive(Default)]
pub struct Reassembler {
    buf: Vec<u8>,
}

impl Reassembler {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while self.buf.len() >= 2 {
            let n = u16::from_be_bytes([self.buf[0], self.buf[1]]) as usize;
            if n == 0 {
                self.buf.clear();
                break;
            }
            if self.buf.len() < 2 + n {
                break;
            }
            out.push(self.buf[2..2 + n].to_vec());
            self.buf.drain(..2 + n);
        }
        out
    }

    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

/// Turns a GATT link into a byte stream: what is written to the stream is framed, chunked to the
/// MTU and written one chunk at a time (each waits for the phone's response); notifications are
/// reassembled into the stream's read side. Dropping the stream ends both tasks.
pub fn bridge(link: GattLink) -> Stream {
    let GattLink { mtu, writer, mut notifications } = link;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (mut rd, mut wr) = tokio::io::split(b);
    let chunk = chunk_size(mtu);
    let inbound = tokio::spawn(async move {
        let mut re = Reassembler::default();
        while let Some(c) = notifications.recv().await {
            for p in re.push(&c) {
                if wr.write_all(&p).await.is_err() {
                    return;
                }
            }
        }
        let _ = wr.shutdown().await;
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; MAX_SEGMENT];
        loop {
            let n = match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for c in frame_chunks(&buf[..n], chunk) {
                if writer.write(c).await.is_err() {
                    inbound.abort();
                    return;
                }
            }
        }
        inbound.abort();
    });
    Box::new(a)
}

// ---------------------------------------------------------------------- simulated Bluetooth

/// An in-memory Bluetooth LE link for tests: a chosen MTU (20 to 185 bytes of payload, ATT MTU 23
/// to 188), a delay per write (slow radio) and a switch to make the phone unreachable. Each
/// `connect` makes a new link and hands the phone's end, as a [`Stream`], to `phone_streams`.
#[derive(Debug)]
pub struct SimBle {
    mtu: usize,
    write_delay: Duration,
    available: Mutex<bool>,
    to_phone: mpsc::UnboundedSender<Stream>,
    /// Largest chunk each side ever wrote, to prove the MTU was respected.
    pub max_chunk: Arc<Mutex<usize>>,
    pub writes: Arc<Mutex<usize>>,
}

impl SimBle {
    pub fn new(mtu: usize, write_delay: Duration) -> (Arc<SimBle>, mpsc::UnboundedReceiver<Stream>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Arc::new(SimBle { mtu, write_delay, available: Mutex::new(true), to_phone: tx, max_chunk: Arc::default(), writes: Arc::default() }),
            rx,
        )
    }

    pub fn set_available(&self, on: bool) {
        *self.available.lock().unwrap() = on;
    }
}

struct SimWriter {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    delay: Duration,
    max: usize,
    stats: (Arc<Mutex<usize>>, Arc<Mutex<usize>>),
}

impl GattWriter for SimWriter {
    fn write(&self, chunk: Vec<u8>) -> BoxFut<Result<(), String>> {
        let (tx, delay, max, stats) = (self.tx.clone(), self.delay, self.max, self.stats.clone());
        Box::pin(async move {
            if chunk.len() > max {
                return Err(format!("write of {} bytes exceeds the MTU payload {max}", chunk.len()));
            }
            {
                let mut m = stats.0.lock().unwrap();
                *m = (*m).max(chunk.len());
                *stats.1.lock().unwrap() += 1;
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            tx.send(chunk).map_err(|_| "the phone went away".to_string())
        })
    }
}

impl BleConnector for SimBle {
    fn connect(&self) -> BoxFut<Result<GattLink, String>> {
        let up = *self.available.lock().unwrap();
        let (mtu, delay, to_phone) = (self.mtu, self.write_delay, self.to_phone.clone());
        let stats = (self.max_chunk.clone(), self.writes.clone());
        Box::pin(async move {
            if !up {
                return Err("the phone is not reachable over Bluetooth".to_string());
            }
            let (c2p_tx, c2p_rx) = mpsc::unbounded_channel();
            let (p2c_tx, p2c_rx) = mpsc::unbounded_channel();
            let max = chunk_size(mtu);
            let phone = bridge(GattLink {
                mtu,
                writer: Arc::new(SimWriter { tx: p2c_tx, delay: Duration::ZERO, max, stats: stats.clone() }),
                notifications: c2p_rx,
            });
            to_phone.send(phone).map_err(|_| "no phone is listening".to_string())?;
            Ok(GattLink { mtu, writer: Arc::new(SimWriter { tx: c2p_tx, delay, max, stats }), notifications: p2c_rx })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_and_chunks_round_trip_at_every_mtu() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        for mtu in [23usize, 24, 50, 100, 185, 247, 517] {
            let chunks = frame_chunks(&data, chunk_size(mtu));
            assert!(chunks.iter().all(|c| !c.is_empty() && c.len() <= mtu - 3), "mtu {mtu}");
            let mut re = Reassembler::default();
            let mut out = Vec::new();
            for c in &chunks {
                for p in re.push(c) {
                    out.extend(p);
                }
            }
            assert_eq!(out, data, "mtu {mtu}");
            assert_eq!(re.pending(), 0);
        }
    }

    #[test]
    fn matches_the_phones_layout() {
        // the same bytes the Swift test asserts
        assert_eq!(frame_chunks(b"hi\n", 20), vec![vec![0, 3, b'h', b'i', b'\n']]);
        assert_eq!(frame_chunks(b"hello", 3), vec![vec![0, 5, b'h'], vec![b'e', b'l', b'l'], vec![b'o']]);
        let mut re = Reassembler::default();
        assert!(re.push(&[0, 4, 1]).is_empty());
        assert_eq!(re.push(&[2, 3, 4, 0, 1, 9]), vec![vec![1, 2, 3, 4], vec![9]]);
        // a zero-length segment is an error: dropped
        assert!(Reassembler::default().push(&[0, 0, 5]).is_empty());
    }

    #[tokio::test]
    async fn the_stream_carries_lines_over_a_20_byte_link() {
        let (ble, mut phones) = SimBle::new(23, Duration::from_millis(1));
        let link = ble.connect().await.unwrap();
        let mut pc = bridge(link);
        let mut phone = phones.recv().await.unwrap();
        let line = format!("{{\"t\":\"x\",\"pad\":\"{}\"}}\n", "a".repeat(3000));
        pc.write_all(line.as_bytes()).await.unwrap();
        let mut got = vec![0u8; line.len()];
        tokio::time::timeout(Duration::from_secs(20), phone.read_exact(&mut got)).await.unwrap().unwrap();
        assert_eq!(got, line.as_bytes());
        phone.write_all(b"back\n").await.unwrap();
        let mut b = [0u8; 5];
        pc.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"back\n");
        assert!(*ble.max_chunk.lock().unwrap() <= 20);
        assert!(*ble.writes.lock().unwrap() > 100, "chunked to the MTU");
        ble.set_available(false);
        assert!(ble.connect().await.is_err());
    }
}
