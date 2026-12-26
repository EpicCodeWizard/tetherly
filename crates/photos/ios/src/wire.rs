//! Frame: type u8, length u32 BE, payload. Type 1 is one JSON object, type 2 raw bytes that
//! belong to the JSON message before it. Same as `Sources/PhotosWire` in tetherly-ios.

use serde_json::Value;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt};

pub const JSON: u8 = 1;
pub const DATA: u8 = 2;
pub const HEADER: usize = 5;
/// Bigger is a broken peer; the phone's data chunks are 256 KiB at most.
pub const MAX_PAYLOAD: usize = 4 << 20;
/// What the PC puts in one data frame.
pub const CHUNK: usize = 256 * 1024;

#[derive(Debug, PartialEq)]
pub enum Frame {
    Json(Value),
    Data(Vec<u8>),
}

pub fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER + payload.len());
    v.push(ty);
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn json(v: &Value) -> Vec<u8> {
    frame(JSON, &serde_json::to_vec(v).unwrap_or_default())
}

pub fn data(b: &[u8]) -> Vec<u8> {
    frame(DATA, b)
}

/// The next frame; None on a clean end before a header.
pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut h = [0u8; HEADER];
    let mut got = 0;
    while got < HEADER {
        let n = r.read(&mut h[got..]).await?;
        if n == 0 {
            return if got == 0 { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
        }
        got += n;
    }
    let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("photos frame of {len} bytes")));
    }
    let mut p = vec![0u8; len];
    r.read_exact(&mut p).await?;
    match h[0] {
        JSON => serde_json::from_slice(&p).map(|v| Some(Frame::Json(v))).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        DATA => Ok(Some(Frame::Data(p))),
        t => Err(io::Error::new(io::ErrorKind::InvalidData, format!("photos frame type {t}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn round_trip() {
        let mut b = json(&json!({"t": "thumb", "rid": 3}));
        b.extend(data(&[9, 8, 7]));
        let mut r = &b[..];
        assert_eq!(read(&mut r).await.unwrap(), Some(Frame::Json(json!({"t": "thumb", "rid": 3}))));
        assert_eq!(read(&mut r).await.unwrap(), Some(Frame::Data(vec![9, 8, 7])));
        assert_eq!(read(&mut r).await.unwrap(), None);
    }

    #[tokio::test]
    async fn refuses_huge_and_torn_frames() {
        let mut r = &[DATA, 0x7f, 0, 0, 0][..];
        assert!(read(&mut r).await.is_err());
        let mut r = &[JSON, 0][..];
        assert!(read(&mut r).await.is_err());
    }
}
