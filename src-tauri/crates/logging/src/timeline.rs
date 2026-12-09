//! Per-item stage timelines for `latency` events: a notification's first ANCS byte to the
//! toast call, split into the Control Point exchanges. Clock-injected.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exchange {
    /// Write to the last Data Source fragment.
    Attributes,
    AppName,
}

impl Exchange {
    fn name(self) -> &'static str {
        match self {
            Exchange::Attributes => "attributes exchange",
            Exchange::AppName => "app name exchange",
        }
    }
}

struct Timeline {
    first_byte: Instant,
    first_write: Option<Instant>,
    exchanges: Vec<(Exchange, Duration)>,
}

/// Filtered or vanished notifications never reach a toast, so cap open ones.
const MAX_OPEN: usize = 64;

#[derive(Default)]
pub struct Tracker {
    open: HashMap<u32, Timeline>,
    in_flight: Option<(u32, Exchange, Instant)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub uid: u32,
    pub stages: Vec<(&'static str, Duration)>,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Added or Modified; a repeat keeps the first timestamp.
    pub fn source(&mut self, uid: u32, at: Instant) {
        if self.open.len() >= MAX_OPEN && !self.open.contains_key(&uid) {
            if let Some(oldest) = self
                .open
                .iter()
                .min_by_key(|(_, t)| t.first_byte)
                .map(|(k, _)| *k)
            {
                self.open.remove(&oldest);
            }
        }
        self.open.entry(uid).or_insert(Timeline {
            first_byte: at,
            first_write: None,
            exchanges: Vec::new(),
        });
    }

    pub fn write_started(&mut self, uid: u32, ex: Exchange, at: Instant) {
        if let Some(t) = self.open.get_mut(&uid) {
            t.first_write.get_or_insert(at);
            self.in_flight = Some((uid, ex, at));
        } else {
            self.in_flight = None;
        }
    }

    /// Also called when the command failed.
    pub fn response_done(&mut self, at: Instant) {
        if let Some((uid, ex, start)) = self.in_flight.take() {
            if let Some(t) = self.open.get_mut(&uid) {
                t.exchanges.push((ex, at.saturating_duration_since(start)));
            }
        }
    }

    pub fn abandon(&mut self, uid: u32) {
        self.open.remove(&uid);
        if matches!(self.in_flight, Some((u, _, _)) if u == uid) {
            self.in_flight = None;
        }
    }

    /// Closes the timeline and forgets the notification.
    pub fn toast(&mut self, uid: u32, call_start: Instant, call_end: Instant) -> Option<Report> {
        let t = self.open.remove(&uid)?;
        let mut stages = vec![(
            "first byte to toast",
            call_start.saturating_duration_since(t.first_byte),
        )];
        if let Some(w) = t.first_write {
            stages.push(("queue wait", w.saturating_duration_since(t.first_byte)));
        }
        for (ex, d) in t.exchanges {
            stages.push((ex.name(), d));
        }
        stages.push(("toast call", call_end.saturating_duration_since(call_start)));
        Some(Report { uid, stages })
    }

    #[cfg(test)]
    fn open_len(&self) -> usize {
        self.open.len()
    }
}

impl Report {
    /// One sample per stage, so p50, p99 and max are equal.
    pub fn to_json(&self) -> String {
        let mut s = format!(
            "{{\"feature\":\"notifications\",\"uid\":{},\"stages\":[",
            self.uid
        );
        for (i, (name, d)) in self.stages.iter().enumerate() {
            let us = d.as_micros().min(u64::MAX as u128) as u64;
            if i > 0 {
                s.push(',');
            }
            let _ = write!(
                s,
                "{{\"name\":\"{name}\",\"p50_us\":{us},\"p99_us\":{us},\"max_us\":{us},\"n\":1}}"
            );
        }
        s.push_str("]}");
        s
    }
}

pub fn conn_json(interval_ms: f64, latency: u16, timeout_ms: u32, fast_held: bool) -> String {
    format!(
        "{{\"feature\":\"notifications\",\"conn_interval_ms\":{interval_ms:.2},\"conn_latency\":{latency},\"supervision_timeout_ms\":{timeout_ms},\"fast_params_held\":{fast_held},\"stages\":[]}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn full_timeline_with_app_name() {
        let t0 = Instant::now();
        let mut tr = Tracker::new();
        tr.source(7, t0);
        tr.write_started(7, Exchange::Attributes, t0 + ms(1));
        tr.response_done(t0 + ms(31));
        tr.write_started(7, Exchange::AppName, t0 + ms(32));
        tr.response_done(t0 + ms(47));
        let r = tr.toast(7, t0 + ms(48), t0 + ms(50)).unwrap();
        assert_eq!(
            r.stages,
            vec![
                ("first byte to toast", ms(48)),
                ("queue wait", ms(1)),
                ("attributes exchange", ms(30)),
                ("app name exchange", ms(15)),
                ("toast call", ms(2)),
            ]
        );
        assert_eq!(tr.open_len(), 0);
        let j: serde_json::Value = serde_json::from_str(&r.to_json()).unwrap();
        assert_eq!(j["feature"], "notifications");
        assert_eq!(j["stages"][0]["p50_us"], 48_000);
        assert_eq!(j["stages"][2]["n"], 1);
    }

    #[test]
    fn modified_event_keeps_first_byte_and_unknown_uid_is_ignored() {
        let t0 = Instant::now();
        let mut tr = Tracker::new();
        tr.source(1, t0);
        tr.source(1, t0 + ms(5));
        tr.write_started(2, Exchange::Attributes, t0);
        tr.response_done(t0 + ms(9));
        assert!(tr.toast(2, t0, t0).is_none());
        let r = tr.toast(1, t0 + ms(10), t0 + ms(10)).unwrap();
        assert_eq!(r.stages[0].1, ms(10));
        assert_eq!(r.stages.len(), 2);
    }

    #[test]
    fn abandon_and_cap() {
        let t0 = Instant::now();
        let mut tr = Tracker::new();
        tr.source(1, t0);
        tr.write_started(1, Exchange::Attributes, t0);
        tr.abandon(1);
        tr.response_done(t0 + ms(1));
        assert!(tr.toast(1, t0, t0).is_none());
        for uid in 0..200 {
            tr.source(uid, t0 + ms(uid as u64));
        }
        assert_eq!(tr.open_len(), MAX_OPEN);
        assert!(tr.toast(0, t0, t0).is_none());
        assert!(tr.toast(199, t0, t0).is_some());
    }

    #[test]
    fn conn_json_parses() {
        let j: serde_json::Value = serde_json::from_str(&conn_json(15.0, 0, 2000, true)).unwrap();
        assert_eq!(j["conn_interval_ms"], 15.0);
        assert_eq!(j["fast_params_held"], true);
    }
}
