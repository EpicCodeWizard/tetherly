//! Echo round-trip benchmark (`--ams-bench N`): TogglePlayPause until a PlaybackInfo
//! with the flipped state arrives. Leaves the player in its starting state.

use super::client::AmsHub;
use super::latency::Metric;
use super::model::{ChangeSet, ConnParams, LinkState, Snapshot};
use super::protocol::{PlaybackState, RemoteCommand};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub iterations: u32,
    /// Give up on one echo after this long.
    pub echo_timeout: Duration,
    /// Let the player settle between iterations.
    pub gap: Duration,
    /// How long to wait for AMS to become ready with a player.
    pub ready_timeout: Duration,
}

impl BenchConfig {
    pub fn new(iterations: u32) -> Self {
        BenchConfig {
            iterations,
            echo_timeout: Duration::from_secs(3),
            gap: Duration::from_millis(300),
            ready_timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BenchResult {
    pub completed: u32,
    pub timeouts: u32,
    pub conn: Option<ConnParams>,
    pub low_latency: bool,
}

fn playing(s: &Snapshot) -> Option<bool> {
    match s.player.state? {
        PlaybackState::Playing | PlaybackState::FastForwarding | PlaybackState::Rewinding => {
            Some(true)
        }
        PlaybackState::Paused => Some(false),
        PlaybackState::Unknown(_) => None,
    }
}

fn ready(s: &Snapshot) -> bool {
    s.link.state == LinkState::Ready
        && playing(s).is_some()
        && AmsHub::is_supported(s, RemoteCommand::TogglePlayPause)
}

async fn wait_until(hub: &AmsHub, timeout: Duration, pred: impl Fn(&Snapshot) -> bool) -> bool {
    let mut w = hub.watch();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred(&hub.snapshot()) {
            return true;
        }
        match tokio::time::timeout_at(deadline, w.changed()).await {
            Ok(Ok(())) => {}
            _ => return pred(&hub.snapshot()),
        }
    }
}

pub async fn run(hub: &AmsHub, cfg: &BenchConfig) -> Result<BenchResult, String> {
    if !wait_until(hub, cfg.ready_timeout, ready).await {
        return Err(
            "media not ready: open a player on the iPhone (Music, Podcasts, …) and retry".into(),
        );
    }
    hub.latency().reset(Metric::EchoRtt);
    let start_state = playing(&hub.snapshot());
    let mut completed = 0;
    let mut timeouts = 0;
    for i in 0..cfg.iterations {
        let Some(before) = playing(&hub.snapshot()) else {
            return Err("player state became unknown".into());
        };
        let mut rx = hub.subscribe_deltas();
        let t0 = Instant::now();
        hub.send_at(RemoteCommand::TogglePlayPause, t0)
            .map_err(|e| format!("iteration {i}: {e}"))?;
        let deadline = tokio::time::Instant::now() + cfg.echo_timeout;
        let mut echoed = false;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(d)) => {
                    if d.changes.intersects(ChangeSet::PLAYBACK_STATE)
                        && playing(&d.snapshot) == Some(!before)
                    {
                        // Use the notification's own receive instant.
                        let rx_at = d.snapshot.rx_at.unwrap_or_else(Instant::now);
                        hub.latency()
                            .record(Metric::EchoRtt, rx_at.saturating_duration_since(t0));
                        echoed = true;
                        break;
                    }
                }
                Ok(Err(RecvError::Lagged(_))) => continue,
                _ => break,
            }
        }
        if echoed {
            completed += 1;
        } else {
            timeouts += 1;
            tracing::warn!(iteration = i, "no echo within {:?}", cfg.echo_timeout);
        }
        tokio::time::sleep(cfg.gap).await;
    }
    // Leave the player as we found it.
    if let (Some(a), Some(b)) = (start_state, playing(&hub.snapshot())) {
        if a != b {
            let _ = hub.send(RemoteCommand::TogglePlayPause);
        }
    }
    let s = hub.snapshot();
    Ok(BenchResult {
        completed,
        timeouts,
        conn: s.link.conn,
        low_latency: s.link.low_latency,
    })
}

pub fn format_result(hub: &AmsHub, r: &BenchResult) -> String {
    let rtt = hub
        .latency()
        .report()
        .into_iter()
        .find(|m| m.name == "echo_rtt");
    let mut out = format!(
        "AMS echo benchmark: {} completed, {} timed out\n",
        r.completed, r.timeouts
    );
    match r.conn {
        Some(c) => out.push_str(&format!(
            "connection interval {:.2} ms, latency {}, timeout {} ms, ThroughputOptimized requested: {}\n",
            c.interval_ms, c.latency, c.timeout_ms, r.low_latency
        )),
        None => out.push_str("connection parameters unavailable (requires Windows 11)\n"),
    }
    if let Some(m) = rtt {
        out.push_str(&format!(
            "echo RTT (ms): p50 {:.1}  p90 {:.1}  p99 {:.1}  max {:.1}\n",
            m.p50_us as f64 / 1000.0,
            m.p90_us as f64 / 1000.0,
            m.p99_us as f64 / 1000.0,
            m.max_us as f64 / 1000.0
        ));
        if let Some(c) = r.conn {
            let budget = 4.0 * c.interval_ms + 20.0;
            out.push_str(&format!(
                "target p50 <= 4 x interval + 20 ms = {budget:.1} ms → {}\n",
                if (m.p50_us as f64 / 1000.0) <= budget {
                    "met"
                } else {
                    "NOT met"
                }
            ));
        }
    }
    out.push_str(&hub.latency().format_report());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::client::{AmsChar, Characteristics, HubConfig};
    use crate::ams::fake::FakeTransport;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bench_against_echoing_fake() {
        let hub = AmsHub::new(HubConfig::default());
        let fake = Arc::new(FakeTransport::new(Characteristics::all()));
        let h = hub.clone();
        let state = Arc::new(std::sync::Mutex::new(false));
        let st = state.clone();
        *fake.on_write.lock().unwrap() = Some(Box::new(move |ch, data| {
            if ch == AmsChar::RemoteCommand && data == [2] {
                let mut p = st.lock().unwrap();
                *p = !*p;
                let v = if *p { "1,1.0,1" } else { "0,0.0,1" };
                let mut pdu = vec![0, 1, 0];
                pdu.extend_from_slice(v.as_bytes());
                h.on_notify(AmsChar::EntityUpdate, &pdu, Instant::now());
            }
        }));
        let epoch = hub.begin_connection();
        hub.attach(fake, None, epoch).unwrap();
        hub.on_notify(AmsChar::RemoteCommand, &[0, 1, 2], Instant::now());
        hub.on_notify(
            AmsChar::EntityUpdate,
            b"\x00\x01\x000,0.0,1",
            Instant::now(),
        );
        let cfg = BenchConfig {
            iterations: 5,
            echo_timeout: Duration::from_secs(2),
            gap: Duration::from_millis(1),
            ready_timeout: Duration::from_secs(2),
        };
        let r = run(&hub, &cfg).await.unwrap();
        assert_eq!(r.completed, 5);
        assert_eq!(r.timeouts, 0);
        let text = format_result(&hub, &r);
        assert!(text.contains("5 completed"), "{text}");
        // Odd number of toggles → restored to paused.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!*state.lock().unwrap());
        hub.shutdown();
    }

    #[tokio::test]
    async fn bench_requires_a_player() {
        let hub = AmsHub::new_manual(HubConfig::default());
        let cfg = BenchConfig {
            ready_timeout: Duration::from_millis(50),
            ..BenchConfig::new(1)
        };
        assert!(run(&hub, &cfg).await.is_err());
    }
}
