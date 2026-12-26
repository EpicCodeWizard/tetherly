//! Per-second latency stages for the host's `latency` event. Recording never allocates.

use crate::latency;

/// Per second per stage. A 7.5 ms interval gives at most about 133 reports a second.
const CAP: usize = 4096;

pub struct Stage {
    pub name: &'static str,
    samples: Vec<u64>,
    n: u64,
    max: u64,
}

impl Stage {
    pub fn new(name: &'static str) -> Self {
        Self { name, samples: Vec::with_capacity(CAP), n: 0, max: 0 }
    }

    pub fn record(&mut self, us: u64) {
        self.n += 1;
        self.max = self.max.max(us);
        if self.samples.len() < CAP {
            self.samples.push(us);
        }
    }

    /// Ends the window. Count and max cover every sample, even past `CAP`.
    pub fn take(&mut self) -> Option<latency::Stage> {
        if self.n == 0 {
            return None;
        }
        let mut s = latency::Stage::from_samples(self.name, &mut self.samples);
        s.max_us = self.max;
        s.n = self.n;
        self.samples.clear();
        self.n = 0;
        self.max = 0;
        Some(s)
    }
}

/// The latency event for the stages that saw samples, or `None`.
pub fn latency_json(feature: &str, stages: &mut [&mut Stage]) -> Option<String> {
    let parts: Vec<latency::Stage> = stages.iter_mut().filter_map(|st| st.take()).collect();
    if parts.is_empty() {
        return None;
    }
    Some(latency::json(feature, &parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_and_reset() {
        let mut s = Stage::new("x");
        assert!(s.take().is_none());
        for v in 1..=100 {
            s.record(v);
        }
        let sum = s.take().unwrap();
        assert_eq!((sum.p50_us, sum.p99_us, sum.max_us, sum.n), (50, 99, 100, 100));
        assert!(s.take().is_none());
    }

    #[test]
    fn overflow_keeps_count_and_max() {
        let mut s = Stage::new("x");
        for _ in 0..(CAP + 10) {
            s.record(5);
        }
        s.record(9_000);
        let sum = s.take().unwrap();
        assert_eq!(sum.n as usize, CAP + 11);
        assert_eq!(sum.max_us, 9_000);
    }

    #[test]
    fn json_shape() {
        let mut a = Stage::new("input to notify call");
        let mut b = Stage::new("notify call");
        a.record(1500);
        assert_eq!(
            latency_json("remote-control", &mut [&mut a, &mut b]).unwrap(),
            r#"{"feature":"remote-control","stages":[{"name":"input to notify call","p50_us":1500,"p99_us":1500,"max_us":1500,"n":1}]}"#
        );
        assert!(latency_json("remote-control", &mut [&mut a, &mut b]).is_none());
    }
}
