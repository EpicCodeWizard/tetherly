//! Live media over the simulator: deadline delivery against the model, NACK feasibility,
//! keyframe requests and the bitrate recommendation.

use linkxfer::bulk::Endpoint;
use linkxfer::live::{LiveConfig, LiveEvent, LiveReceiver, LiveSender};
use linkxfer::model::{evaluate, Class, PathModel, Rtt, Spec};
use linkxfer::sim::{run_pair, Sim, SimCfg};

/// A camera: produces a frame every 1/fps seconds at the sender's current bitrate target.
struct Cam {
    tx: LiveSender,
    next: f64,
    fps: f64,
    bitrate: f64,
    follow: bool,
    sent_bits: f64,
    key_every: u32,
    n: u32,
    end: f64,
}

impl Endpoint for Cam {
    fn poll_transmit(&mut self, now: f64) -> Option<Vec<u8>> {
        while now >= self.next && self.next < self.end {
            if self.follow {
                self.bitrate = self.tx.recommended_bitrate();
            }
            let key = self.n.is_multiple_of(self.key_every) || self.tx.take_keyframe_request();
            let bytes = ((self.bitrate / self.fps / 8.0) * if key { 1.5 } else { 1.0 }) as usize;
            let data: Vec<u8> = (0..bytes).map(|i| (i as u32 ^ self.n) as u8).collect();
            self.sent_bits += bytes as f64 * 8.0;
            self.tx.send_frame(now, &data, key);
            self.n += 1;
            self.next += 1.0 / self.fps;
        }
        self.tx.poll_transmit(now)
    }
    fn on_datagram(&mut self, now: f64, d: &[u8]) {
        self.tx.on_datagram(now, d)
    }
    fn next_wakeup(&self, now: f64) -> Option<f64> {
        let a = (self.next < self.end).then_some(self.next);
        [a, self.tx.next_wakeup(now)].into_iter().flatten().reduce(f64::min)
    }
    fn on_timeout(&mut self, now: f64) {
        self.tx.on_timeout(now)
    }
}

struct Res {
    sent: u32,
    on_time: u32,
    p99_ms: f64,
    nacks: u64,
    keyreqs: u64,
    cam: Cam,
    events: Vec<(f64, LiveEvent)>,
}

fn run(simcfg: SimCfg, lc: LiveConfig, bitrate: f64, secs: f64, follow: bool) -> Res {
    let mut sim = Sim::new(simcfg);
    let cam_tx = LiveSender::new(lc.clone());
    let mut cam = Cam { tx: cam_tx, next: 0.2, fps: 60.0, bitrate, follow, sent_bits: 0.0, key_every: 120, n: 0, end: secs };
    let mut rx = LiveReceiver::new(lc);
    let mut events = Vec::new();
    run_pair(&mut sim, &mut cam, &mut rx, secs + 0.5, |_, _| false, |now, _, b| {
        for e in b.pop_events() {
            events.push((now, e));
        }
    });
    let sent = cam.n;
    let lat: Vec<f64> = events.iter().filter_map(|(_, e)| if let LiveEvent::Frame { latency_ms, .. } = e { Some(*latency_ms) } else { None }).collect();
    let p99 = linkxfer::stats::percentile(&lat, 0.99).unwrap_or(f64::NAN);
    Res { sent, on_time: lat.len() as u32, p99_ms: p99, nacks: rx.stats.nacks_sent, keyreqs: rx.stats.keyreqs, cam, events }
}

fn model_for(cap: f64, rtt: f64, loss: f64) -> PathModel {
    let mut p = PathModel::new(false, cap, Rtt { n: 400, p50: rtt, p99: rtt * 1.15, jitter: 0.4, ..Default::default() });
    p.loss = loss;
    p.conf = 0.95;
    p.matched = true;
    p
}

#[test]
fn on_time_delivery_matches_the_model() {
    let spec = Spec { bitrate_mbps: 20.0, deadline_ms: 60.0, ..Spec::default_for(Class::LiveVideo) };
    for (delay, loss) in [(5.0, 0.01), (5.0, 0.05), (5.0, 0.12), (45.0, 0.05)] {
        let p = model_for(40.0, 2.0 * delay + 1.0, loss);
        let e = evaluate(&p, &spec);
        let rec = &e.recovery;
        let lc = LiveConfig {
            deadline_ms: 60,
            fec_ratio: rec.fec_ratio,
            adapt_fec: false,
            nack: rec.nack,
            start_bps: rec.bitrate_mbps * 1e6,
            ..Default::default()
        };
        let r = run(SimCfg { rate_mbps: 40.0, delay_ms: delay, jitter_ms: 0.8, loss, seed: 4, ..Default::default() }, lc, rec.bitrate_mbps * 1e6, 8.0, false);
        let frac = r.on_time as f64 / r.sent as f64;
        println!("delay {delay} loss {loss}: sim {:.3} model {:.3} (fec {:.2} nack {} p99 {:.1} ms, nacks {})", frac, e.p_ok, rec.fec_ratio, rec.nack, r.p99_ms, r.nacks);
        assert!((frac - e.p_ok).abs() < 0.08, "sim {frac:.3} vs model {:.3}", e.p_ok);
        assert!(r.p99_ms < 60.0);
    }
}

#[test]
fn nack_is_used_only_when_the_repair_fits_the_deadline() {
    let mk = |delay: f64| {
        let lc = LiveConfig { deadline_ms: 60, fec_ratio: 0.0, adapt_fec: false, nack: true, ..Default::default() };
        run(SimCfg { rate_mbps: 100.0, delay_ms: delay, loss: 0.03, seed: 6, ..Default::default() }, lc, 8e6, 6.0, false)
    };
    let near = mk(6.0);
    let far = mk(50.0);
    println!("near: {}/{} nacks {}; far: {}/{} nacks {}", near.on_time, near.sent, near.nacks, far.on_time, far.sent, far.nacks);
    assert!(near.nacks > 10 && (near.on_time as f64) > 0.97 * near.sent as f64);
    assert_eq!(far.nacks, 0, "an RTT of 100 ms cannot fit a repair in 60 ms");
    assert!((far.on_time as f64) < 0.95 * far.sent as f64);
}

#[test]
fn unrecoverable_loss_asks_for_a_keyframe_and_stale_frames_are_dropped() {
    let lc = LiveConfig { deadline_ms: 60, fec_ratio: 0.1, ..Default::default() };
    let r = run(SimCfg { rate_mbps: 100.0, delay_ms: 5.0, blackout: Some((2.0, 0.15)), seed: 8, ..Default::default() }, lc, 10e6, 5.0, false);
    let dropped = r.events.iter().filter(|(_, e)| matches!(e, LiveEvent::Dropped { .. })).count();
    println!("blackout: dropped {dropped}, keyreqs {}, frames {}", r.keyreqs, r.on_time);
    assert!(dropped >= 5 && r.keyreqs >= 1);
    // no frame arrives after its deadline
    for (_, e) in &r.events {
        if let LiveEvent::Frame { latency_ms, .. } = e {
            assert!(*latency_ms <= 60.5, "{latency_ms}");
        }
    }
    // after the blackout the stream is back
    assert!(r.events.iter().any(|(t, e)| *t > 3.0 && matches!(e, LiveEvent::Frame { .. })));
}

#[test]
fn bitrate_recommendation_tracks_a_bottleneck() {
    // the camera wants 40 Mbit/s over a 20 Mbit/s link with a small queue
    let lc = LiveConfig { deadline_ms: 80, start_bps: 40e6, max_bps: 60e6, fec_ratio: 0.05, ..Default::default() };
    let r = run(SimCfg { rate_mbps: 20.0, queue_ms: 30.0, delay_ms: 8.0, jitter_ms: 0.3, seed: 12, ..Default::default() }, lc, 40e6, 14.0, true);
    let last: Vec<&(f64, LiveEvent)> = r.events.iter().filter(|(t, _)| *t > 9.0).collect();
    let ok = last.iter().filter(|(_, e)| matches!(e, LiveEvent::Frame { .. })).count();
    let rate = r.cam.tx.recommended_bitrate() / 1e6;
    println!("end recommendation {:.1} Mbit/s; last 5 s delivered {}/{}", rate, ok, last.len());
    assert!(rate < 24.0 && rate > 8.0, "{rate}");
    assert!(ok as f64 > 0.85 * last.len() as f64);
}
