//! Backoff for auto-reconnect. Default: 1, 2, 4, 8 s and so on, capped at 30 s, at most 10 attempts.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// `attempt` is 0-based: attempt 0 is the first retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backoff {
    pub base_ms: u64,
    pub factor: u64,
    pub cap_ms: u64,
    pub max_attempts: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff {
            base_ms: 1_000,
            factor: 2,
            cap_ms: 30_000,
            max_attempts: 10,
        }
    }
}

impl Backoff {
    /// `None` once `attempt >= max_attempts` (give up).
    pub fn delay(&self, attempt: u32) -> Option<Duration> {
        if attempt >= self.max_attempts {
            return None;
        }
        // base * factor^attempt, saturating, then capped.
        let mut ms = self.base_ms;
        for _ in 0..attempt {
            ms = ms.saturating_mul(self.factor);
            if ms >= self.cap_ms {
                ms = self.cap_ms;
                break;
            }
        }
        Some(Duration::from_millis(ms.min(self.cap_ms)))
    }

    pub fn schedule(&self) -> Vec<Duration> {
        (0..self.max_attempts)
            .filter_map(|a| self.delay(a))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(d: Duration) -> u64 {
        d.as_millis() as u64
    }

    #[test]
    fn default_schedule_matches() {
        let b = Backoff::default();
        let got: Vec<u64> = b.schedule().iter().map(|d| ms(*d)).collect();
        assert_eq!(
            got,
            vec![1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000, 30000, 30000]
        );
    }

    #[test]
    fn gives_up_after_max_attempts() {
        let b = Backoff::default();
        assert!(b.delay(9).is_some());
        assert!(b.delay(10).is_none());
        assert!(b.delay(999).is_none());
    }

    #[test]
    fn respects_custom_params_and_cap() {
        let b = Backoff {
            base_ms: 500,
            factor: 3,
            cap_ms: 5_000,
            max_attempts: 6,
        };
        let got: Vec<u64> = b.schedule().iter().map(|d| ms(*d)).collect();
        assert_eq!(got, vec![500, 1500, 4500, 5000, 5000, 5000]);
    }

    #[test]
    fn zero_attempts_means_no_retries() {
        let b = Backoff {
            max_attempts: 0,
            ..Backoff::default()
        };
        assert!(b.delay(0).is_none());
        assert!(b.schedule().is_empty());
    }
}
