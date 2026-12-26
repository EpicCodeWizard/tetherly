//! The cable: every usbmux connection the PC opens to the phone goes through [`Shaper::wrap`],
//! which delays each direction, keeps the shared bandwidth of one cable, stalls now and then and
//! cuts connections, as [`Shape`] says. The shape is read live, so a change applies at once.

use crate::config::Shape;
use crate::stats::Stats;
use rand::Rng;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// What one read takes off a connection.
const CHUNK: usize = 64 * 1024;
/// Bytes queued in one direction's delay line before the reader waits (back pressure).
const IN_FLIGHT_CHUNKS: usize = 64;
const PIPE: usize = 256 * 1024;

/// Waits until `due` to well under a millisecond: the timer for the bulk of it (1 ms resolution
/// with [`timer_1ms`]), then yields for the rest. Windows' default 15.6 ms tick would turn a
/// 0.25 ms cable into a 31 ms round trip.
pub async fn until(due: Instant) {
    loop {
        let now = Instant::now();
        if now >= due {
            return;
        }
        let left = due - now;
        if left > Duration::from_millis(2) {
            tokio::time::sleep(left - Duration::from_millis(1)).await;
        } else {
            tokio::task::yield_now().await;
        }
    }
}

/// The process's timer at 1 ms while the mock runs (released at exit).
pub fn timer_1ms() {
    #[cfg(windows)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            windows::Win32::Media::timeBeginPeriod(1);
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// PC to phone.
    Up,
    /// Phone to PC.
    Down,
}

/// Bytes a second shared by every connection in one direction.
struct Bucket {
    st: Mutex<(f64, Instant)>,
}

impl Bucket {
    fn new() -> Bucket {
        Bucket { st: Mutex::new((0.0, Instant::now())) }
    }

    /// Waits until `n` bytes may go at `mbps` (0: at once).
    async fn take(&self, n: usize, mbps: f64) {
        if mbps <= 0.0 {
            return;
        }
        let rate = mbps * 125_000.0;
        // 4 ms of burst: a cable moves packets, not single bytes
        let cap = (rate * 0.004).max(CHUNK as f64);
        let wait = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let refill = now.duration_since(st.1).as_secs_f64() * rate;
            st.0 = (st.0 + refill).min(cap);
            st.1 = now;
            st.0 -= n as f64;
            if st.0 >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-st.0 / rate) }
        };
        if !wait.is_zero() {
            until(Instant::now() + wait).await;
        }
    }
}

pub struct Shaper {
    pub shape: RwLock<Shape>,
    up: Bucket,
    down: Bucket,
    stats: Arc<Stats>,
}

impl Shaper {
    pub fn new(shape: Shape, stats: Arc<Stats>) -> Arc<Shaper> {
        Arc::new(Shaper { shape: RwLock::new(shape), up: Bucket::new(), down: Bucket::new(), stats })
    }

    pub fn get(&self) -> Shape {
        *self.shape.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set(&self, s: Shape) {
        *self.shape.write().unwrap_or_else(|e| e.into_inner()) = s;
    }

    /// The phone's end of `pc`: what the PC writes arrives here shaped, and what is written here
    /// reaches the PC shaped. Both ends close when `kill` fires (a cable pull) or after the
    /// shape's `drop_after_ms`.
    pub fn wrap<S>(self: &Arc<Self>, pc: S, kill: CancellationToken) -> DuplexStream
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (phone, mine) = tokio::io::duplex(PIPE);
        let me = self.clone();
        let shape = self.get();
        let cut = kill.child_token();
        if shape.drop_after_ms > 0 {
            let c = cut.clone();
            let ms = shape.drop_after_ms as f64 * rand::thread_rng().gen_range(0.5..1.5);
            let stats = self.stats.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs_f64(ms / 1000.0)) => {
                        stats.add(&stats.cuts, 1);
                        c.cancel();
                    }
                    _ = c.cancelled() => {}
                }
            });
        }
        let (pr, pw) = tokio::io::split(pc);
        let (mr, mw) = tokio::io::split(mine);
        let (a, b) = (me.clone(), me);
        let (c1, c2) = (cut.clone(), cut.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = a.pump(pr, mw, Dir::Up) => {}
                _ = c1.cancelled() => {}
            }
        });
        tokio::spawn(async move {
            tokio::select! {
                _ = b.pump(mr, pw, Dir::Down) => {}
                _ = c2.cancelled() => {}
            }
        });
        phone
    }

    async fn pump<R, W>(&self, mut r: R, mut w: W, dir: Dir)
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let counter = match dir {
            Dir::Up => &self.stats.bytes_up,
            Dir::Down => &self.stats.bytes_down,
        };
        // the delay line: (due, bytes), in order
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(IN_FLIGHT_CHUNKS);
        let reader = async {
            let mut last = Instant::now();
            loop {
                let mut buf = vec![0u8; CHUNK];
                let n = match r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.truncate(n);
                let s = self.get();
                let mut d = Duration::from_micros(s.latency_us);
                if s.jitter_us > 0 {
                    d += Duration::from_micros(rand::thread_rng().gen_range(0..=s.jitter_us));
                }
                if s.stall_prob > 0.0 && rand::thread_rng().gen_bool(s.stall_prob.min(1.0)) {
                    d += Duration::from_millis(s.stall_ms);
                    self.stats.add(&self.stats.stalls, 1);
                }
                let due = (Instant::now() + d).max(last);
                last = due;
                if tx.send((due, buf)).await.is_err() {
                    break;
                }
            }
            drop(tx);
        };
        let writer = async {
            while let Some((due, buf)) = rx.recv().await {
                until(due).await;
                let s = self.get();
                let mbps = if dir == Dir::Up { s.up_mbps } else { s.down_mbps };
                let bucket = if dir == Dir::Up { &self.up } else { &self.down };
                // in pieces, so two connections share the cable fairly
                for piece in buf.chunks(16 * 1024) {
                    bucket.take(piece.len(), mbps).await;
                    if w.write_all(piece).await.is_err() {
                        return;
                    }
                    self.stats.add(counter, piece.len() as u64);
                }
            }
            let _ = w.shutdown().await;
        };
        tokio::join!(reader, writer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn through(shape: Shape, bytes: usize) -> (Duration, Duration) {
        let s = Shaper::new(shape, Arc::new(Stats::default()));
        let (pc, cable) = tokio::io::duplex(1 << 20);
        let mut phone = s.wrap(cable, CancellationToken::new());
        let (mut pr, mut pw) = tokio::io::split(pc);
        // first byte latency
        let t = Instant::now();
        pw.write_all(&[1]).await.unwrap();
        let mut b = [0u8; 1];
        phone.read_exact(&mut b).await.unwrap();
        let first = t.elapsed();
        // throughput, PC to phone
        let t = Instant::now();
        let w = tokio::spawn(async move {
            pw.write_all(&vec![7u8; bytes]).await.unwrap();
            pw
        });
        let mut got = 0;
        let mut buf = vec![0u8; 64 * 1024];
        while got < bytes {
            got += phone.read(&mut buf).await.unwrap();
        }
        let _ = w.await;
        let _ = pr.read(&mut []).await;
        (first, t.elapsed())
    }

    #[tokio::test]
    async fn latency_and_bandwidth_hold() {
        let (first, _) = through(Shape { latency_us: 20_000, ..Default::default() }, 1024).await;
        assert!(first >= Duration::from_millis(19), "{first:?}");
        // 2 MB at 80 Mbit/s: about 200 ms
        let (_, t) = through(Shape { up_mbps: 80.0, ..Default::default() }, 2 << 20).await;
        assert!(t >= Duration::from_millis(170) && t < Duration::from_millis(600), "{t:?}");
        let (first, t) = through(Shape::default(), 2 << 20).await;
        assert!(first < Duration::from_millis(20) && t < Duration::from_millis(200), "{first:?} {t:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fast_cable_reaches_its_rate() {
        timer_1ms();
        // 8 MB at 280 Mbit/s (35 MB/s): about 240 ms
        let (_, t) = through(Shape { latency_us: 250, jitter_us: 100, up_mbps: 280.0, down_mbps: 280.0, ..Default::default() }, 8 << 20).await;
        eprintln!("8 MB at 280 Mbit/s took {t:?}");
        assert!(t < Duration::from_millis(400), "{t:?}");
    }

    #[tokio::test]
    async fn a_cut_ends_both_ends() {
        let s = Shaper::new(Shape::default(), Arc::new(Stats::default()));
        let (mut pc, cable) = tokio::io::duplex(1024);
        let kill = CancellationToken::new();
        let mut phone = s.wrap(cable, kill.clone());
        kill.cancel();
        let mut b = [0u8; 8];
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), phone.read(&mut b)).await.unwrap().unwrap_or(0), 0);
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), pc.read(&mut b)).await.unwrap().unwrap_or(0), 0);
    }
}
