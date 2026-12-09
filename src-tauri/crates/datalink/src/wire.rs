//! The wire format of `app/docs/datalink.md`: the preamble, the phone's one-byte answer and the
//! control frames. Same bytes on every transport.

use serde::{Deserialize, Serialize};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: [u8; 4] = *b"TDL1";
/// The phone's data port: over usbmux and on the phone's network addresses.
pub const DATA_PORT: u16 = 47140;
pub const VERSION: u32 = 1;
pub const PREAMBLE_LEN: usize = 4 + 1 + 32 + 8 + 4;
pub const INITIAL_WINDOW: u32 = 256 * 1024;
pub const MAX_FRAME_HIGH: usize = 16 * 1024;
pub const MAX_FRAME_LOW: usize = 4 * 1024;
/// Largest payload accepted; anything bigger is a broken peer.
pub const MAX_PAYLOAD: u32 = 1 << 20;
pub const SPEED_SERVICE: &str = "_speed";

pub const KIND_CONTROL: u8 = 0;
pub const KIND_STREAM: u8 = 1;

pub mod ty {
    pub const HELLO: u8 = 1;
    pub const HELLO_ACK: u8 = 2;
    pub const PING: u8 = 3;
    pub const PONG: u8 = 4;
    pub const BYE: u8 = 5;
    pub const OPEN: u8 = 6;
    pub const OPEN_OK: u8 = 7;
    pub const OPEN_ERR: u8 = 8;
    pub const DATA: u8 = 9;
    pub const CLOSE: u8 = 10;
    pub const CREDIT: u8 = 11;
    pub const SPEED: u8 = 12;
    /// phone to PC: its service list changed after `hello_ack`
    pub const SERVICES: u8 = 13;
    /// PC to phone: the transport's speed figure, at session start and on every change
    pub const LINK: u8 = 14;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Realtime,
    Interactive,
    Bulk,
}

impl Priority {
    /// Scheduler lane; 0 is control.
    pub fn lane(self) -> usize {
        match self {
            Priority::Realtime => 1,
            Priority::Interactive => 2,
            Priority::Bulk => 3,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub v: u32,
    pub pc_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_id: Option<String>,
    pub transport: String,
    pub session: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HelloAck {
    #[serde(default)]
    pub v: u32,
    #[serde(default)]
    pub phone_id: String,
    #[serde(default)]
    pub services: Vec<String>,
}

/// Frame 13: the phone's whole service list, as in `hello_ack`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Services {
    #[serde(default)]
    pub services: Vec<String>,
}

/// Frame 14: what the PC rates the session's transport at.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkFigure {
    pub bytes_per_sec: u64,
    /// false: the saved figure or the class guess, before this session's speed test
    #[serde(default)]
    pub measured: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bye {
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Open {
    pub service: String,
    pub priority: Priority,
    pub stream: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenErr {
    pub code: String,
    #[serde(default)]
    pub msg: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Speed {
    pub dir: SpeedDir,
    pub bytes: u64,
    pub ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpeedDir {
    Up,
    Down,
}

pub struct Frame {
    pub ty: u8,
    pub channel: u32,
    pub payload: Vec<u8>,
}

pub fn encode(ty: u8, channel: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(9 + payload.len());
    b.push(ty);
    b.extend_from_slice(&channel.to_be_bytes());
    b.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    b.extend_from_slice(payload);
    b
}

pub fn encode_json<T: Serialize>(ty: u8, channel: u32, v: &T) -> Vec<u8> {
    encode(ty, channel, &serde_json::to_vec(v).unwrap_or_default())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Frame> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h).await?;
    let channel = u32::from_be_bytes([h[1], h[2], h[3], h[4]]);
    let len = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame of {len} bytes")));
    }
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload).await?;
    Ok(Frame { ty: h[0], channel, payload })
}

pub fn preamble(kind: u8, token: &[u8; 32], session: u64, channel: u32) -> [u8; PREAMBLE_LEN] {
    let mut b = [0u8; PREAMBLE_LEN];
    b[..4].copy_from_slice(&MAGIC);
    b[4] = kind;
    b[5..37].copy_from_slice(token);
    b[37..45].copy_from_slice(&session.to_be_bytes());
    b[45..49].copy_from_slice(&channel.to_be_bytes());
    b
}

/// Sends the preamble and reads the phone's answer byte.
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, kind: u8, token: &[u8; 32], session: u64, channel: u32) -> io::Result<()> {
    s.write_all(&preamble(kind, token, session, channel)).await?;
    s.flush().await?;
    let mut a = [0u8; 1];
    s.read_exact(&mut a).await?;
    let why = match a[0] {
        0 => return Ok(()),
        1 => "the phone refused the token",
        2 => "the phone does not know this session",
        3 => "the phone is busy",
        _ => "the phone gave an unknown answer",
    };
    Err(io::Error::new(io::ErrorKind::ConnectionRefused, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        let p = preamble(KIND_STREAM, &[7; 32], 0x0102030405060708, 9);
        assert_eq!(&p[..5], b"TDL1\x01");
        assert_eq!(&p[37..45], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&p[45..], &[0, 0, 0, 9]);
        assert_eq!(encode(ty::PING, 0, &[1, 2]), vec![3, 0, 0, 0, 0, 0, 0, 0, 2, 1, 2]);
        assert_eq!(serde_json::to_string(&Priority::Realtime).unwrap(), "\"realtime\"");
    }
}
