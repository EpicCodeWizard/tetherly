//! The speed test of one transport's real data path: service `_speed`, PC to phone for 2 s, then
//! phone to PC for 2 s, both counted by the receiver. The slower direction is the transport's rank.

use crate::session::Session;
use crate::wire::{self, Priority, Speed, SpeedDir};
use serde::Serialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const PHASE: Duration = Duration::from_secs(2);
/// How long either phase may take before the test gives up (a slow start, a lost report).
const PHASE_LIMIT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct SpeedResult {
    pub up_mbps: f64,
    pub down_mbps: f64,
    /// The slower direction.
    pub mbps: f64,
}

fn mbps(bytes: u64, ms: u64) -> f64 {
    if ms == 0 { 0.0 } else { bytes as f64 * 8.0 / (ms as f64 * 1000.0) }
}

pub async fn run(s: &Arc<Session>) -> Result<SpeedResult, String> {
    let (mut ch, rx) = s.open(wire::SPEED_SERVICE, Priority::Bulk, true).await.map_err(|e| e.to_string())?;
    let mut rx = rx.ok_or("no speed reports")?;
    // up: send until the phone reports what it took in its 2 s window
    let block = vec![0x5Au8; 64 * 1024];
    let up = {
        let send = async {
            loop {
                if ch.write_all(&block).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        let report = async {
            loop {
                match rx.recv().await {
                    Some(Speed { dir: SpeedDir::Up, bytes, ms }) => return Some((bytes, ms)),
                    Some(_) => {}
                    None => return None,
                }
            }
        };
        tokio::select! {
            r = tokio::time::timeout(PHASE_LIMIT, report) => r.ok().flatten().ok_or("the phone sent no upload report")?,
            _ = send => unreachable!(),
        }
    };
    // down: count 2 s from the first byte the phone sends
    let mut buf = vec![0u8; 64 * 1024];
    let deadline = Instant::now() + PHASE_LIMIT;
    let mut first: Option<Instant> = None;
    let mut bytes = 0u64;
    loop {
        let until = first.map(|t| t + PHASE).unwrap_or(deadline).min(deadline);
        let now = Instant::now();
        if now >= until {
            break;
        }
        match tokio::time::timeout(until - now, ch.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => {
                first.get_or_insert_with(Instant::now);
                bytes += n as u64;
            }
        }
    }
    let ms = first.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
    s.send_speed(ch.id, Speed { dir: SpeedDir::Down, bytes, ms });
    drop(ch);
    let (u, d) = (mbps(up.0, up.1), mbps(bytes, ms));
    if first.is_none() {
        return Err("the phone sent nothing in the download phase".into());
    }
    Ok(SpeedResult { up_mbps: u, down_mbps: d, mbps: u.min(d) })
}
