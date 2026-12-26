//! A deterministic network simulator for the tests: a bottleneck with capacity, a drop-tail queue,
//! base delay with jitter, random and bursty (Gilbert-Elliott) loss, reordering, loss above a knee
//! (a policer), blackouts, and a lossy ack path. Used by the Rust tests and by the model checks.

use crate::bulk::Endpoint;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Clone, Debug)]
pub struct SimCfg {
    /// Bottleneck capacity, Mbit/s.
    pub rate_mbps: f64,
    pub queue_ms: f64,
    /// One-way base delay and uniform jitter, ms.
    pub delay_ms: f64,
    pub jitter_ms: f64,
    /// Independent loss probability.
    pub loss: f64,
    /// Gilbert-Elliott: (P good to bad, P bad to good, loss in bad). Replaces `loss` when set.
    pub ge: Option<(f64, f64, f64)>,
    pub reorder: f64,
    pub reorder_extra_ms: f64,
    /// Loss above this offered rate (policer): drop probability 1 - knee / rate over 50 ms windows.
    pub knee_mbps: Option<f64>,
    pub ack_loss: f64,
    /// (start s, length s) all packets dropped.
    pub blackout: Option<(f64, f64)>,
    pub seed: u64,
}

impl Default for SimCfg {
    fn default() -> Self {
        SimCfg { rate_mbps: 100.0, queue_ms: 20.0, delay_ms: 5.0, jitter_ms: 0.5, loss: 0.0, ge: None, reorder: 0.0, reorder_extra_ms: 3.0, knee_mbps: None, ack_loss: 0.0, blackout: None, seed: 1 }
    }
}

pub struct Rng(pub u64);
impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn f(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

pub fn random_data(n: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed);
    (0..n).map(|_| r.next_u64() as u8).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Dir {
    Fwd,
    Rev,
}

/// (arrival time in microseconds, sequence, direction, bytes)
type Event = (u64, u64, Dir, Vec<u8>);

pub struct Sim {
    pub cfg: SimCfg,
    pub now: f64,
    rng: Rng,
    ev: BinaryHeap<Reverse<Event>>,
    seq: u64,
    busy_until: f64,
    bad: bool,
    win_start: f64,
    win_bytes: f64,
    win_drop: f64,
    pub fwd_packets: u64,
    pub fwd_dropped: u64,
    pub fwd_bytes: u64,
}

fn us(t: f64) -> u64 {
    (t.max(0.0) * 1e6).round() as u64
}

impl Sim {
    pub fn new(cfg: SimCfg) -> Sim {
        let seed = cfg.seed;
        Sim { cfg, now: 0.0, rng: Rng(seed), ev: BinaryHeap::new(), seq: 0, busy_until: 0.0, bad: false, win_start: 0.0, win_bytes: 0.0, win_drop: 0.0, fwd_packets: 0, fwd_dropped: 0, fwd_bytes: 0 }
    }

    fn lossy(&mut self) -> bool {
        match self.cfg.ge {
            Some((gb, bg, lb)) => {
                if self.bad {
                    if self.rng.f() < bg {
                        self.bad = false;
                    }
                } else if self.rng.f() < gb {
                    self.bad = true;
                }
                self.bad && self.rng.f() < lb
            }
            None => self.rng.f() < self.cfg.loss,
        }
    }

    pub fn send(&mut self, dir: Dir, d: Vec<u8>) {
        let now = self.now;
        let mut arrive = now + self.cfg.delay_ms / 1000.0 + self.rng.f() * self.cfg.jitter_ms / 1000.0;
        if dir == Dir::Fwd {
            self.fwd_packets += 1;
            self.fwd_bytes += d.len() as u64;
            if let Some((s, l)) = self.cfg.blackout {
                if now >= s && now < s + l {
                    self.fwd_dropped += 1;
                    return;
                }
            }
            // policer window
            if now - self.win_start >= 0.05 {
                let rate = self.win_bytes * 8.0 / 1e6 / (now - self.win_start).max(1e-3);
                self.win_drop = self.cfg.knee_mbps.map_or(0.0, |k| if rate > k { 1.0 - k / rate } else { 0.0 });
                self.win_start = now;
                self.win_bytes = 0.0;
            }
            self.win_bytes += d.len() as f64;
            let cap = self.cfg.rate_mbps * 1e6 / 8.0;
            let backlog = (self.busy_until - now).max(0.0);
            if backlog * 1000.0 > self.cfg.queue_ms {
                self.fwd_dropped += 1;
                return;
            }
            let start = self.busy_until.max(now);
            self.busy_until = start + d.len() as f64 / cap;
            arrive += self.busy_until - now;
            if self.lossy() || self.rng.f() < self.win_drop {
                self.fwd_dropped += 1;
                return;
            }
            if self.rng.f() < self.cfg.reorder {
                arrive += self.cfg.reorder_extra_ms / 1000.0 * (0.5 + self.rng.f());
            }
        } else if self.rng.f() < self.cfg.ack_loss {
            return;
        }
        self.seq += 1;
        self.ev.push(Reverse((us(arrive), self.seq, dir, d)));
    }

    fn next_event(&self) -> Option<f64> {
        self.ev.peek().map(|Reverse((t, ..))| *t as f64 / 1e6)
    }

    fn pop_due(&mut self) -> Option<(Dir, Vec<u8>)> {
        let Reverse((t, ..)) = self.ev.peek()?;
        if *t as f64 / 1e6 <= self.now + 1e-9 {
            let Reverse((_, _, d, b)) = self.ev.pop()?;
            Some((d, b))
        } else {
            None
        }
    }
}

/// Runs endpoint `a` (sender side, forward direction) and `b` against the simulator until
/// `done(a, b)` or `limit` seconds of simulated time. `hook` runs after every step with the clock.
pub fn run_pair<A: Endpoint, B: Endpoint>(sim: &mut Sim, a: &mut A, b: &mut B, limit: f64, done: impl Fn(&A, &B) -> bool, mut hook: impl FnMut(f64, &mut A, &mut B)) -> f64 {
    let mut stuck = 0;
    loop {
        let now = sim.now;
        let mut progress = false;
        while let Some((dir, d)) = sim.pop_due() {
            progress = true;
            match dir {
                Dir::Fwd => b.on_datagram(now, &d),
                Dir::Rev => a.on_datagram(now, &d),
            }
        }
        a.on_timeout(now);
        b.on_timeout(now);
        for _ in 0..10_000 {
            let mut any = false;
            if let Some(d) = a.poll_transmit(now) {
                sim.send(Dir::Fwd, d);
                any = true;
            }
            if let Some(d) = b.poll_transmit(now) {
                sim.send(Dir::Rev, d);
                any = true;
            }
            if !any {
                break;
            }
            progress = true;
        }
        hook(now, a, b);
        if done(a, b) || now >= limit {
            return now;
        }
        let mut next: Option<f64> = sim.next_event();
        for w in [a.next_wakeup(now), b.next_wakeup(now)].into_iter().flatten() {
            next = Some(next.map_or(w, |n| n.min(w)));
        }
        let Some(mut t) = next else { return now };
        if t <= now {
            stuck = if progress { 0 } else { stuck + 1 };
            t = now + if stuck > 2 { 0.001 } else { 1e-6 };
        } else {
            stuck = 0;
        }
        sim.now = t.min(limit + 1e-3);
    }
}
