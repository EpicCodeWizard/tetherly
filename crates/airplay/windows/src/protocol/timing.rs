//! NTP-style timing (`timingProtocol` "NTP"): the receiver is the client.
//!
//! 32-byte packets, big endian: `80 d2 00 07 | 0 | origin | receive | transmit` for a request,
//! `80 d3 ...` for the reply; times are NTP format (seconds << 32 | fraction). Our clock is QPC
//! microseconds; only differences matter. An unanswered exchange makes iOS tear the session
//! down, so the requests keep going for as long as the session lives.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

pub const REQUEST: u8 = 0xd2;
pub const REPLY: u8 = 0xd3;
/// UxPlay's schedule: a burst of 8 every 250 ms, then one every 3 s.
pub const BURST: u32 = 8;
pub const BURST_PERIOD: Duration = Duration::from_millis(250);
pub const PERIOD: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimingPacket {
    pub kind: u8,
    pub seq: u16,
    pub origin: u64,
    pub receive: u64,
    pub transmit: u64,
}

impl TimingPacket {
    pub fn request(transmit: u64) -> TimingPacket {
        TimingPacket { kind: REQUEST, seq: 7, origin: 0, receive: 0, transmit }
    }

    pub fn encode(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0] = 0x80;
        b[1] = self.kind;
        b[2..4].copy_from_slice(&self.seq.to_be_bytes());
        b[8..16].copy_from_slice(&self.origin.to_be_bytes());
        b[16..24].copy_from_slice(&self.receive.to_be_bytes());
        b[24..32].copy_from_slice(&self.transmit.to_be_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Option<TimingPacket> {
        if b.len() < 32 || b[0] & 0xc0 != 0x80 {
            return None;
        }
        let u = |o: usize| u64::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7]]);
        Some(TimingPacket { kind: b[1] | 0x80, seq: u16::from_be_bytes([b[2], b[3]]), origin: u(8), receive: u(16), transmit: u(24) })
    }
}

pub fn us_to_ntp(us: i64) -> u64 {
    let us = us.max(0) as u64;
    let secs = us / 1_000_000;
    let frac = ((us % 1_000_000) << 32) / 1_000_000;
    (secs << 32) | frac
}

pub fn ntp_to_us(ntp: u64) -> i64 {
    let secs = ntp >> 32;
    let frac = ntp & 0xffff_ffff;
    (secs.wrapping_mul(1_000_000).wrapping_add((frac * 1_000_000) >> 32)) as i64
}

/// Our clock in microseconds (QPC).
pub fn now_us() -> i64 {
    tetherly_windows::qpc::ticks_to_us(tetherly_windows::qpc::qpc() as i64) as i64
}

/// One exchange: `offset_us` is the sender clock minus ours.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimingSample {
    pub offset_us: i64,
    pub rtt_us: i64,
}

/// Offset and delay from t1 (our send), t2/t3 (sender receive/transmit) and t4 (our receive).
pub fn sample(reply: &TimingPacket, t4_us: i64) -> TimingSample {
    let t1 = ntp_to_us(reply.origin);
    let t2 = ntp_to_us(reply.receive);
    let t3 = ntp_to_us(reply.transmit);
    TimingSample { offset_us: ((t2 - t1) + (t3 - t4_us)) / 2, rtt_us: (t4_us - t1) - (t3 - t2) }
}

/// Samples kept for the best-delay pick.
pub const WINDOW: usize = 8;
/// A sample older than the window's span (eight requests at the steady period) is dropped, so a
/// stale low-delay sample cannot pin the offset after the clocks drifted.
pub const WINDOW_AGE: Duration = Duration::from_secs(PERIOD.as_secs() * WINDOW as u64);
/// UxPlay's `-reset` default: this many timing requests in a row without a reply means the
/// phone is gone (15 at 3 s each after the burst).
pub const MAX_MISSES: u32 = 15;

/// The last eight samples, each with the time it arrived; the one with the smallest delay
/// among those younger than [`WINDOW_AGE`] gives the offset.
#[derive(Default, Clone)]
pub struct Window {
    s: [Option<(Instant, TimingSample)>; WINDOW],
    n: usize,
}

impl Window {
    pub fn add(&mut self, s: TimingSample, at: Instant) {
        self.s[self.n % WINDOW] = Some((at, s));
        self.n += 1;
    }
    pub fn best(&self, now: Instant) -> Option<TimingSample> {
        self.s
            .iter()
            .flatten()
            .filter(|(at, s)| s.rtt_us >= 0 && now.saturating_duration_since(*at) <= WINDOW_AGE)
            .min_by_key(|(_, s)| s.rtt_us)
            .map(|(_, s)| *s)
    }
}

/// When to send and when to give up. Pure: the caller passes the time.
#[derive(Clone, Debug)]
pub struct Schedule {
    next: Instant,
    sent: u32,
    /// Requests sent since the last reply.
    unanswered: u32,
}

impl Schedule {
    pub fn new(now: Instant) -> Schedule {
        Schedule { next: now, sent: 0, unanswered: 0 }
    }
    pub fn due(&self, now: Instant) -> bool {
        now >= self.next
    }
    /// A request went out at `now`. The next is a period after this one, not after when this one
    /// was due: a stalled loop sends one request, never a catch-up burst.
    pub fn sent(&mut self, now: Instant) {
        self.sent += 1;
        self.unanswered += 1;
        self.next = now + if self.sent < BURST { BURST_PERIOD } else { PERIOD };
    }
    pub fn answered(&mut self) {
        self.unanswered = 0;
    }
    pub fn unanswered(&self) -> u32 {
        self.unanswered
    }
    /// [`MAX_MISSES`] requests in a row went unanswered, the last for a full period.
    pub fn dead(&self, now: Instant) -> bool {
        self.unanswered >= MAX_MISSES && self.due(now)
    }
}

/// Why [`run_client`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientEnd {
    Done,
    /// This many requests in a row got no reply.
    NoReplies(u32),
}

/// Requests on UxPlay's schedule until `done`; `on_sample` gets the best offset after each reply.
pub fn run_client(sock: &UdpSocket, peer: SocketAddr, done: &dyn Fn() -> bool, on_sample: &mut dyn FnMut(TimingSample)) -> ClientEnd {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let mut sched = Schedule::new(Instant::now());
    let mut win = Window::default();
    let mut buf = [0u8; 128];
    while !done() {
        let now = Instant::now();
        if sched.dead(now) {
            return ClientEnd::NoReplies(sched.unanswered());
        }
        if sched.due(now) {
            let p = TimingPacket::request(us_to_ntp(now_us()));
            let _ = sock.send_to(&p.encode(), peer);
            sched.sent(now);
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            let t4 = now_us();
            if from.ip() == peer.ip()
                && let Some(r) = TimingPacket::decode(&buf[..n])
                && r.kind == REPLY
            {
                sched.answered();
                let at = Instant::now();
                win.add(sample(&r, t4), at);
                if let Some(b) = win.best(at) {
                    on_sample(b);
                }
            }
        }
    }
    ClientEnd::Done
}

/// Answers one timing request like a sender (tests).
pub fn answer_one(sock: &UdpSocket, clock_offset_us: i64, stop: &dyn Fn() -> bool) -> bool {
    let mut buf = [0u8; 128];
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    while !stop() {
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            let t2 = now_us() + clock_offset_us;
            if let Some(q) = TimingPacket::decode(&buf[..n])
                && q.kind == REQUEST
            {
                let r = TimingPacket { kind: REPLY, seq: q.seq, origin: q.transmit, receive: us_to_ntp(t2), transmit: us_to_ntp(now_us() + clock_offset_us) };
                let _ = sock.send_to(&r.encode(), from);
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode() {
        let p = TimingPacket { kind: REPLY, seq: 7, origin: 1, receive: 0x1234_5678_9abc_def0, transmit: u64::MAX };
        let b = p.encode();
        assert_eq!(&b[..4], &[0x80, 0xd3, 0, 7]);
        assert_eq!(TimingPacket::decode(&b), Some(p));
        assert_eq!(TimingPacket::decode(&b[..31]), None);
    }

    #[test]
    fn ntp_round_trip_and_offset() {
        for us in [0i64, 1, 999_999, 1_000_000, 123_456_789_012] {
            assert!((ntp_to_us(us_to_ntp(us)) - us).abs() <= 1);
        }
        let r = TimingPacket { kind: REPLY, seq: 7, origin: us_to_ntp(1_000_000), receive: us_to_ntp(5_000_500), transmit: us_to_ntp(5_000_600) };
        let s = sample(&r, 1_001_100);
        assert_eq!(s.rtt_us, 1_000);
        assert!((s.offset_us - 4_000_000).abs() <= 1);
        let t = Instant::now();
        let mut w = Window::default();
        w.add(TimingSample { offset_us: 10, rtt_us: 900 }, t);
        w.add(TimingSample { offset_us: 20, rtt_us: 300 }, t);
        assert_eq!(w.best(t).unwrap().offset_us, 20);
    }

    #[test]
    fn window_ages_samples_out() {
        let t = Instant::now();
        let mut w = Window::default();
        w.add(TimingSample { offset_us: 1, rtt_us: 100 }, t);
        w.add(TimingSample { offset_us: 2, rtt_us: 900 }, t + Duration::from_secs(10));
        assert_eq!(w.best(t + WINDOW_AGE).unwrap().offset_us, 1);
        // the low-delay sample is older than the window now; the later one still counts
        assert_eq!(w.best(t + WINDOW_AGE + Duration::from_millis(1)).unwrap().offset_us, 2);
        assert_eq!(w.best(t + Duration::from_secs(10) + WINDOW_AGE + Duration::from_millis(1)), None);
        // the ninth sample overwrites the first
        for i in 0..WINDOW as i64 {
            w.add(TimingSample { offset_us: 100 + i, rtt_us: 500 + i }, t);
        }
        assert_eq!(w.best(t).unwrap().offset_us, 100);
    }

    #[test]
    fn schedule_has_no_catch_up_burst() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        let mut now = t0;
        for _ in 0..BURST {
            assert!(s.due(now));
            s.sent(now);
            assert!(!s.due(now));
            now += if s.sent < BURST { BURST_PERIOD } else { PERIOD };
        }
        // steady state: a loop stalled for 20 s sends one request, then waits a full period
        let late = now + Duration::from_secs(20);
        assert!(s.due(late));
        s.sent(late);
        assert!(!s.due(late));
        assert!(!s.due(late + PERIOD - Duration::from_millis(1)));
        assert!(s.due(late + PERIOD));
    }

    #[test]
    fn misses_end_the_session_after_the_limit() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        let mut now = t0;
        for i in 1..=MAX_MISSES {
            assert!(!s.dead(now), "dead after {} misses", i - 1);
            s.sent(now);
            now += PERIOD;
            if i == 5 {
                // a reply resets the count
                s.answered();
            }
        }
        assert_eq!(s.unanswered(), MAX_MISSES - 5);
        for _ in 0..5 {
            assert!(!s.dead(now));
            s.sent(now);
            assert!(!s.dead(now), "the last request gets its full period");
            now += PERIOD;
        }
        assert_eq!(s.unanswered(), MAX_MISSES);
        assert!(s.dead(now));
        s.answered();
        assert!(!s.dead(now));
    }
}
