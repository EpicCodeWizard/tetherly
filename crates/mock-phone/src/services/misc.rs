//! The small services: `_speed` (the link's speed test, as `SpeedTest` in DataLinkCore),
//! `_probe` (echoes each line), `_pair` (takes setup's lines), `assistive` (AssistiveTouch is
//! off) and `status` (the app's status line, used over Wi-Fi only).

use crate::link::Accepted;
use crate::MockPhone;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Counts 2.5 s from the first byte and reports it, then sends for 2.5 s.
pub fn speed(a: Accepted) {
    tokio::spawn(async move {
        let window = Duration::from_millis(2500);
        let (io, report) = a.into_parts();
        let (mut rd, mut wr) = tokio::io::split(io);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel::<Instant>();
        let total = Arc::new(AtomicU64::new(0));
        let t2 = total.clone();
        // drains for the whole test so the PC's last bytes never block the stream
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let mut first = Some(first_tx);
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        t2.fetch_add(n as u64, Ordering::Relaxed);
                        if let Some(f) = first.take() {
                            let _ = f.send(Instant::now());
                        }
                    }
                }
            }
        });
        let Ok(first) = first_rx.await else { return };
        tokio::time::sleep_until((first + window).into()).await;
        report.up(total.load(Ordering::Relaxed), first.elapsed().as_millis() as u64);
        let block = vec![0u8; 64 * 1024];
        let stop = Instant::now() + window;
        while Instant::now() < stop {
            if wr.write_all(&block).await.is_err() {
                return;
            }
        }
        let _ = wr.shutdown().await;
    });
}

/// One line in, the same line back.
pub fn probe(a: Accepted) {
    tokio::spawn(async move {
        let (rd, mut wr) = tokio::io::split(a.io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if wr.write_all(format!("{l}\n").as_bytes()).await.is_err() {
                return;
            }
        }
    });
}

/// Setup's newline JSON: logged, never answered (setup is complete on the mock).
pub fn pair(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let m = m.clone();
        tokio::spawn(async move {
            let (rd, _wr) = tokio::io::split(a.io);
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                m.stats.note(format!("_pair: {l}"));
            }
        });
    }
}

/// `{"type":"assistive","on":false}` at once; the PC's `remote` lines are logged.
pub fn assistive(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let m = m.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = tokio::io::split(a.io);
            if wr.write_all(b"{\"type\":\"assistive\",\"on\":false}\n").await.is_err() {
                return;
            }
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                m.stats.note(format!("assistive: {l}"));
            }
        });
    }
}

/// The app's status line once a second (`StatusModel.snapshot()`), as long as the channel is
/// open. The PC reads it over Wi-Fi only; on the cable lockdown answers.
pub fn status(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        let m = m.clone();
        tokio::spawn(async move {
            let (mut rd, mut wr) = tokio::io::split(a.io);
            let reader = async {
                let mut b = [0u8; 256];
                while matches!(rd.read(&mut b).await, Ok(n) if n > 0) {}
            };
            let writer = async {
                loop {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
                    let low = m.battery.load(Ordering::Relaxed) < 20;
                    let line = format!("{{\"hour24\":false,\"lowPower\":{low},\"thermal\":\"nominal\",\"time\":{now:.4},\"timePattern\":\"h:mm\",\"tzOffset\":-18000,\"v\":2}}\n");
                    if wr.write_all(line.as_bytes()).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            };
            tokio::select! {
                _ = reader => {}
                _ = writer => {}
            }
        });
    }
}
