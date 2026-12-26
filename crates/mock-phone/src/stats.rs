//! Counters of what the PC did to the mock phone, for tests and the control port's `stats`.

use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[derive(Default)]
pub struct Stats {
    pub usbmux_requests: AtomicU64,
    pub listens: AtomicU64,
    pub connects: AtomicU64,
    pub refused: AtomicU64,
    pub lockdown_sessions: AtomicU64,
    pub carriers: AtomicU64,
    pub streams: AtomicU64,
    pub pings: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
    pub stalls: AtomicU64,
    pub cuts: AtomicU64,
    pub plugs: AtomicU64,
    pub unplugs: AtomicU64,
    pub opens: Mutex<BTreeMap<String, u64>>,
    /// usbmux `Connect` requests per phone port.
    pub connect_ports: Mutex<BTreeMap<u16, u64>>,
    pub log: Mutex<Vec<String>>,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub usbmux_requests: u64,
    pub listens: u64,
    pub connects: u64,
    pub refused: u64,
    pub lockdown_sessions: u64,
    pub carriers: u64,
    pub streams: u64,
    pub pings: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub stalls: u64,
    pub cuts: u64,
    pub plugs: u64,
    pub unplugs: u64,
    pub opens: BTreeMap<String, u64>,
    pub connect_ports: BTreeMap<u16, u64>,
}

impl Stats {
    pub fn add(&self, c: &AtomicU64, n: u64) {
        c.fetch_add(n, Ordering::Relaxed);
    }

    pub fn opened(&self, service: &str) {
        *self.opens.lock().unwrap_or_else(|e| e.into_inner()).entry(service.into()).or_default() += 1;
    }

    pub fn opens_of(&self, service: &str) -> u64 {
        self.opens.lock().unwrap_or_else(|e| e.into_inner()).get(service).copied().unwrap_or(0)
    }

    /// One line of what happened (kept, last 2000).
    pub fn note(&self, line: impl Into<String>) {
        let line = line.into();
        if std::env::var_os("TETHERLY_MOCK_VERBOSE").is_some() {
            eprintln!("mock-phone: {line}");
        }
        let mut l = self.log.lock().unwrap_or_else(|e| e.into_inner());
        if l.len() >= 2000 {
            l.drain(..500);
        }
        l.push(line);
    }

    pub fn snapshot(&self) -> Snapshot {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Snapshot {
            usbmux_requests: g(&self.usbmux_requests),
            listens: g(&self.listens),
            connects: g(&self.connects),
            refused: g(&self.refused),
            lockdown_sessions: g(&self.lockdown_sessions),
            carriers: g(&self.carriers),
            streams: g(&self.streams),
            pings: g(&self.pings),
            bytes_up: g(&self.bytes_up),
            bytes_down: g(&self.bytes_down),
            stalls: g(&self.stalls),
            cuts: g(&self.cuts),
            plugs: g(&self.plugs),
            unplugs: g(&self.unplugs),
            opens: self.opens.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            connect_ports: self.connect_ports.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }
}
