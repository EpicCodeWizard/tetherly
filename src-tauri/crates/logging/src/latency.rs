//! The one latency event format, sent once a second from the stats thread (never a frame path):
//!
//! ```ignore
//! ctx.event(latency::KIND, &latency::json("camera", &[latency::Stage::from_samples("last byte to publish", &mut us)]));
//! ```
//!
//! ```json
//! {"feature":"camera","stages":[{"name":"last byte to publish","p50_us":1812,"p99_us":2455,"max_us":3568,"n":60}]}
//! ```

use std::fmt::Write as _;

/// `ctx.event` kind of a latency event.
pub const KIND: &str = "latency";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stage {
    /// Short, lower case, stable.
    pub name: String,
    pub p50_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub n: u64,
}

impl Stage {
    pub fn new(name: &str, p50_us: u64, p99_us: u64, max_us: u64, n: u64) -> Self {
        Stage {
            name: name.to_string(),
            p50_us,
            p99_us,
            max_us,
            n,
        }
    }

    /// Nearest-rank percentiles of the last interval's samples (sorts `us` in place).
    pub fn from_samples(name: &str, us: &mut [u64]) -> Self {
        if us.is_empty() {
            return Stage::new(name, 0, 0, 0, 0);
        }
        us.sort_unstable();
        let at = |q: f64| us[((q * us.len() as f64).ceil() as usize).clamp(1, us.len()) - 1];
        Stage::new(name, at(0.50), at(0.99), us[us.len() - 1], us.len() as u64)
    }
}

fn push_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The event JSON for `feature` and its stages.
pub fn json(feature: &str, stages: &[Stage]) -> String {
    let mut out = String::with_capacity(48 + stages.len() * 80);
    out.push_str("{\"feature\":");
    push_str(&mut out, feature);
    out.push_str(",\"stages\":[");
    for (i, s) in stages.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        push_str(&mut out, &s.name);
        let _ = write!(
            out,
            ",\"p50_us\":{},\"p99_us\":{},\"max_us\":{},\"n\":{}}}",
            s.p50_us, s.p99_us, s.max_us, s.n
        );
    }
    out.push_str("]}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_matches_the_brief() {
        let j = json(
            "camera",
            &[Stage::new("last byte to publish", 1812, 2455, 3568, 60)],
        );
        assert_eq!(
            j,
            r#"{"feature":"camera","stages":[{"name":"last byte to publish","p50_us":1812,"p99_us":2455,"max_us":3568,"n":60}]}"#
        );
        assert_eq!(json("a\"b", &[]), r#"{"feature":"a\"b","stages":[]}"#);
    }

    #[test]
    fn percentiles_are_nearest_rank() {
        let mut v: Vec<u64> = (1..=100).rev().collect();
        let s = Stage::from_samples("x", &mut v);
        assert_eq!((s.p50_us, s.p99_us, s.max_us, s.n), (50, 99, 100, 100));
        assert_eq!(Stage::from_samples("x", &mut []).n, 0);
        assert_eq!(Stage::from_samples("x", &mut [7]).p99_us, 7);
    }
}
