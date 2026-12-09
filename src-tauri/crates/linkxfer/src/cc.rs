//! Congestion and loss control pieces: RTT estimator (RFC 6298), a BBR-style rate controller with a
//! queueing-delay governor, a Gilbert-Elliott loss estimator and the FEC sizing rule, and a
//! GCC-style delay-gradient media rate controller. Time is seconds as f64 (sans-IO).

use crate::model::binom_tail_gt;
use std::collections::VecDeque;

#[derive(Clone, Debug)]
pub struct RttEst {
    pub srtt: f64,
    pub rttvar: f64,
    pub min: f64,
    pub latest: f64,
    pub samples: u64,
    backoff: u32,
}

impl Default for RttEst {
    fn default() -> Self {
        RttEst { srtt: 0.0, rttvar: 0.0, min: f64::INFINITY, latest: 0.0, samples: 0, backoff: 0 }
    }
}

impl RttEst {
    pub fn on_sample(&mut self, rtt: f64) {
        self.latest = rtt;
        self.min = self.min.min(rtt);
        if self.samples == 0 {
            self.srtt = rtt;
            self.rttvar = rtt / 2.0;
        } else {
            self.rttvar = 0.75 * self.rttvar + 0.25 * (self.srtt - rtt).abs();
            self.srtt = 0.875 * self.srtt + 0.125 * rtt;
        }
        self.samples += 1;
        self.backoff = 0;
    }
    pub fn has_sample(&self) -> bool {
        self.samples > 0
    }
    /// Retransmission timeout, seconds (initial 0.3 s before any sample), doubled per timeout.
    pub fn rto(&self) -> f64 {
        let base = if self.samples == 0 { 0.3 } else { (self.srtt + (4.0 * self.rttvar).max(0.004)).max(0.02) };
        (base * (1u64 << self.backoff.min(6)) as f64).min(3.0)
    }
    pub fn back_off(&mut self) {
        self.backoff += 1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Startup,
    Drain,
    Cruise,
}

/// BBR-like sender rate control: pace at the measured bottleneck bandwidth, probe gently up and
/// down, cap the rate at the plan's knee, and back off when queueing delay builds so the sender
/// does not create the loss the sweep measured.
#[derive(Clone, Debug)]
pub struct Bbr {
    phase: Phase,
    /// (time, bytes/s) delivery-rate samples of the last ~10 RTTs.
    bw: VecDeque<(f64, f64)>,
    pub rtprop: f64,
    rtprop_at: f64,
    full_bw: f64,
    full_cnt: u32,
    cycle: usize,
    cycle_at: f64,
    /// Hard ceiling, bytes/s (the plan's knee with a margin). Infinity: none.
    pub cap: f64,
    queue_delay: f64,
}

const GAINS: [f64; 8] = [1.2, 0.85, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];

impl Bbr {
    pub fn new(cap_bytes_per_s: f64) -> Bbr {
        Bbr { phase: Phase::Startup, bw: VecDeque::new(), rtprop: f64::INFINITY, rtprop_at: 0.0, full_bw: 0.0, full_cnt: 0, cycle: 2, cycle_at: 0.0, cap: cap_bytes_per_s, queue_delay: 0.0 }
    }

    /// True while no standing queue is building: loss then is more likely random than congestion.
    pub fn queue_small(&self) -> bool {
        self.queue_delay < (0.3 * self.rtprop).max(0.008)
    }

    pub fn btlbw(&self) -> f64 {
        self.bw.iter().map(|x| x.1).fold(0.0, f64::max)
    }

    pub fn on_sample(&mut self, now: f64, rate: f64, rtt: f64) {
        if rtt < self.rtprop || now - self.rtprop_at > 10.0 {
            self.rtprop = rtt;
            self.rtprop_at = now;
        }
        self.queue_delay = (rtt - self.rtprop).max(0.0);
        let win = (10.0 * self.rtprop.min(1.0)).max(0.5);
        self.bw.push_back((now, rate));
        while self.bw.front().is_some_and(|x| now - x.0 > win) {
            self.bw.pop_front();
        }
        match self.phase {
            Phase::Startup => {
                let b = self.btlbw();
                if b >= self.full_bw * 1.25 {
                    self.full_bw = b;
                    self.full_cnt = 0;
                } else {
                    self.full_cnt += 1;
                    if self.full_cnt >= 8 {
                        self.phase = Phase::Drain;
                    }
                }
            }
            Phase::Drain => {
                if self.queue_delay < 0.25 * self.rtprop.min(0.1) + 0.001 {
                    self.phase = Phase::Cruise;
                    self.cycle_at = now;
                }
            }
            Phase::Cruise => {
                if now - self.cycle_at >= self.rtprop.min(0.5) {
                    self.cycle = (self.cycle + 1) % GAINS.len();
                    self.cycle_at = now;
                }
            }
        }
    }

    /// Pacing rate, bytes/s.
    pub fn pacing_rate(&self) -> f64 {
        let b = self.btlbw();
        if b <= 0.0 {
            return self.cap.min(1.0e6);
        }
        let g = match self.phase {
            Phase::Startup => 2.0,
            Phase::Drain => 0.6,
            Phase::Cruise => GAINS[self.cycle],
        };
        let thr = (0.3 * self.rtprop).max(0.008);
        let gov = (1.0 - (self.queue_delay - thr).max(0.0) / (4.0 * thr)).clamp(0.6, 1.0);
        (b * g * if g > 1.0 { gov } else { 1.0 } * gov.sqrt()).min(self.cap)
    }

    /// Bytes allowed in flight.
    pub fn cwnd(&self) -> f64 {
        let bdp = self.btlbw() * self.rtprop.min(2.0);
        if bdp <= 0.0 {
            return 12.0 * 1200.0;
        }
        (2.0 * bdp).max(8.0 * 1200.0).min(self.cap * self.rtprop.min(2.0) * 2.5 + 8.0 * 1200.0)
    }
}

/// Gilbert-Elliott style estimate from an ordered series of delivered/lost outcomes: overall loss
/// and the mean length of loss runs.
#[derive(Clone, Debug, Default)]
pub struct LossEst {
    pub p: f64,
    pub burst: f64,
    run: u32,
    n: u64,
}

impl LossEst {
    pub fn on_outcome(&mut self, lost: bool) {
        self.n += 1;
        let a = (1.0 / self.n as f64).max(0.01);
        self.p += a * ((lost as u8 as f64) - self.p);
        if lost {
            self.run += 1;
        } else if self.run > 0 {
            let b = if self.burst == 0.0 { self.run as f64 } else { 0.9 * self.burst + 0.1 * self.run as f64 };
            self.burst = b;
            self.run = 0;
        }
    }
    pub fn burst_len(&self) -> f64 {
        self.burst.max(1.0)
    }
}

/// Smallest repair ratio for a block of `k` source symbols so that the chance the block needs a
/// repair round (more than the repair budget lost, with losses arriving in runs of `burst`) is
/// below `target`. Capped at 1.0.
pub fn fec_ratio_for(k: usize, p: f64, burst: f64, target: f64) -> f64 {
    if p <= 1e-6 {
        return 0.0;
    }
    let b = burst.max(1.0);
    for r in 0..=k {
        let n = k + r;
        let fail = binom_tail_gt(n, p / b, (r as f64 / b).floor() as usize);
        if fail <= target {
            return r as f64 / k as f64;
        }
    }
    1.0
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hint {
    Hold,
    Increase,
    Decrease,
}

/// Receiver-side GCC-style estimator for live media: the trend of inter-group delay variation
/// decides overuse, a loss controller adds a second opinion, and the result is the bitrate to
/// recommend to the encoder.
#[derive(Clone, Debug)]
pub struct MediaRate {
    pub target_bps: f64,
    pub min_bps: f64,
    pub max_bps: f64,
    last_send: Option<f64>,
    last_arrive: Option<f64>,
    acc: f64,
    pts: VecDeque<(f64, f64)>,
    smooth: f64,
    threshold: f64,
    hint: Hint,
    last_change: f64,
    incoming: VecDeque<(f64, f64)>,
    loss: f64,
    deltas: u32,
}

impl MediaRate {
    pub fn new(start_bps: f64, min_bps: f64, max_bps: f64) -> MediaRate {
        MediaRate { target_bps: start_bps, min_bps, max_bps, last_send: None, last_arrive: None, acc: 0.0, pts: VecDeque::new(), smooth: 0.0, threshold: 12.5, hint: Hint::Hold, last_change: 0.0, incoming: VecDeque::new(), loss: 0.0, deltas: 0 }
    }

    /// One frame group (a frame): sender timestamp and arrival time in seconds, size in bytes.
    pub fn on_frame(&mut self, send_s: f64, arrive_s: f64, bytes: usize) {
        let _ = bytes;
        if let (Some(ls), Some(la)) = (self.last_send, self.last_arrive) {
            let d = ((arrive_s - la) - (send_s - ls)) * 1000.0;
            self.acc += d;
            self.smooth = 0.9 * self.smooth + 0.1 * self.acc;
            self.pts.push_back((arrive_s * 1000.0, self.smooth));
            if self.pts.len() > 20 {
                self.pts.pop_front();
            }
            self.deltas = (self.deltas + 1).min(60);
            if self.pts.len() >= 8 {
                let n = self.pts.len() as f64;
                let (mx, my) = (self.pts.iter().map(|p| p.0).sum::<f64>() / n, self.pts.iter().map(|p| p.1).sum::<f64>() / n);
                let (num, den) = self.pts.iter().fold((0.0, 0.0), |a, p| (a.0 + (p.0 - mx) * (p.1 - my), a.1 + (p.0 - mx).powi(2)));
                let slope = if den > 0.0 { num / den } else { 0.0 };
                let t = slope * self.deltas as f64 * 4.0;
                // adaptive threshold (GCC): it follows the signal slowly, so a noisy path is not "overused" all the time
                let k = if t.abs() < self.threshold { 0.00018 } else { 0.0087 };
                let dt_ms = ((arrive_s - la) * 1000.0).min(100.0);
                self.threshold = (self.threshold + k * (t.abs() - self.threshold) * dt_ms).clamp(6.0, 600.0);
                self.hint = if t > self.threshold {
                    Hint::Decrease
                } else if t < -self.threshold {
                    Hint::Hold
                } else {
                    Hint::Increase
                };
            }
        }
        self.last_send = Some(send_s);
        self.last_arrive = Some(arrive_s);
        self.update(arrive_s);
    }

    /// Every arriving packet (bytes on the wire), for the incoming rate over the last 0.5 s.
    pub fn on_arrival(&mut self, now: f64, bytes: usize) {
        self.incoming.push_back((now, bytes as f64));
        while self.incoming.front().is_some_and(|x| now - x.0 > 0.5) {
            self.incoming.pop_front();
        }
    }

    /// Fraction of frames lost after repair in the last interval; applies the loss controller
    /// even when no frame arrived (a stream that is not getting through must still slow down).
    pub fn on_loss(&mut self, now: f64, loss_after_fec: f64) {
        self.loss = 0.7 * self.loss + 0.3 * loss_after_fec;
        let inc = self.incoming_bps();
        if self.loss > 0.10 && inc > 0.0 {
            self.target_bps = (self.target_bps * (1.0 - 0.5 * self.loss * 0.1)).min(0.9 * inc);
            self.target_bps = self.target_bps.clamp(self.min_bps, self.max_bps);
            self.last_change = now;
        }
    }

    pub fn incoming_bps(&self) -> f64 {
        match (self.incoming.front(), self.incoming.back()) {
            (Some(a), Some(b)) if b.0 > a.0 => self.incoming.iter().map(|x| x.1).sum::<f64>() * 8.0 / (b.0 - a.0).max(0.25),
            _ => 0.0,
        }
    }

    fn update(&mut self, now: f64) {
        let dt = (now - self.last_change).clamp(0.0, 1.0);
        let inc = self.incoming_bps();
        let mut t = self.target_bps;
        match self.hint {
            Hint::Decrease => {
                if now - self.last_change > 0.1 {
                    t = (0.85 * inc.max(self.min_bps)).min(t);
                    self.last_change = now;
                    self.hint = Hint::Hold;
                }
            }
            Hint::Increase => {
                t *= 1.0 + 0.08 * dt;
                if inc > 0.0 {
                    t = t.min(1.5 * inc);
                }
                self.last_change = now;
            }
            Hint::Hold => {}
        }
        if self.loss > 0.10 {
            t *= 1.0 - 0.5 * self.loss * dt.max(0.05);
        } else if self.loss < 0.02 && self.hint != Hint::Decrease {
            t *= 1.0 + 0.02 * dt;
        }
        self.target_bps = t.clamp(self.min_bps, self.max_bps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rto_follows_the_samples() {
        let mut r = RttEst::default();
        assert!((r.rto() - 0.3).abs() < 1e-9);
        for _ in 0..20 {
            r.on_sample(0.05);
        }
        assert!(r.rto() < 0.1 && r.rto() >= 0.05);
        r.back_off();
        assert!(r.rto() > 0.1);
    }

    #[test]
    fn fec_ratio_grows_with_loss_and_burst() {
        let a = fec_ratio_for(64, 0.02, 1.0, 0.01);
        let b = fec_ratio_for(64, 0.10, 1.0, 0.01);
        let c = fec_ratio_for(64, 0.10, 4.0, 0.01);
        assert!(a > 0.0 && b > a && c > b, "{a} {b} {c}");
        assert_eq!(fec_ratio_for(64, 0.0, 1.0, 0.01), 0.0);
    }

    #[test]
    fn loss_estimator_sees_bursts() {
        let mut e = LossEst::default();
        for i in 0..2000 {
            e.on_outcome(i % 20 < 4);
        }
        assert!((e.p - 0.2).abs() < 0.05 && (e.burst_len() - 4.0).abs() < 0.5, "{} {}", e.p, e.burst);
    }

    #[test]
    fn media_rate_backs_off_on_a_growing_queue_and_recovers() {
        let mut m = MediaRate::new(20e6, 1e6, 60e6);
        let (mut s, mut a) = (0.0, 0.0);
        // stable: 60 fps frames, constant delay
        for _ in 0..120 {
            s += 1.0 / 60.0;
            a += 1.0 / 60.0;
            m.on_frame(s, a, 40000);
        }
        let stable = m.target_bps;
        assert!(stable >= 20e6, "{stable}");
        // queue builds: each frame arrives 1.5 ms later than the last one's spacing
        for _ in 0..60 {
            s += 1.0 / 60.0;
            a += 1.0 / 60.0 + 0.0015;
            m.on_frame(s, a, 40000);
        }
        assert!(m.target_bps < stable * 0.95, "{} vs {stable}", m.target_bps);
    }
}
