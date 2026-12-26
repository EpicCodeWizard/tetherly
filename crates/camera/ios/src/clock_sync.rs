//! NTP-style clock correlation between the phone and Windows over the sideband.
//!   offset (phone - windows) = ((t2 - t1) + (t3 - t4)) / 2,  rtt = (t4 - t1) - (t3 - t2)
//! The minimum-RTT sample in a sliding window wins; its error is bounded by rtt/2.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockSample {
    pub offset_us: i64,
    pub rtt_us: i64,
}

pub fn ntp_sample(t1: i64, t2: i64, t3: i64, t4: i64) -> ClockSample {
    ClockSample {
        offset_us: ((t2 - t1) + (t3 - t4)) / 2,
        rtt_us: (t4 - t1) - (t3 - t2),
    }
}

pub const WINDOW: usize = 32;

#[derive(Default)]
pub struct MinRttFilter {
    buf: [ClockSample; WINDOW],
    n: usize,
}

impl MinRttFilter {
    pub fn add(&mut self, s: ClockSample) {
        self.buf[self.n % WINDOW] = s;
        self.n += 1;
    }
    pub fn best(&self) -> Option<ClockSample> {
        let count = self.n.min(WINDOW);
        if count == 0 {
            return None;
        }
        let mut out = self.buf[0];
        for s in &self.buf[1..count] {
            if s.rtt_us < out.rtt_us {
                out = *s;
            }
        }
        Some(out)
    }
}
