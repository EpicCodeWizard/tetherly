//! Lock-free ring from feature threads to the host. A full ring drops and counts a line; only
//! `ready` waits for room, since a lost ready would leave the row in Starting.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use logging::ring::Ring;
use tetherly_windows::Stream;

/// How often log lines reach the window or console.
pub const INTERVAL: Duration = Duration::from_millis(100);

/// A feature event (a status snapshot, a pairing code, a call) goes out at once, but batches
/// stay at least this far apart (one frame), so a burst cannot flood the window.
pub const EVENT_GAP: Duration = Duration::from_millis(16);

/// Lines waiting at most. At 4096 a feature can log about 40 000 lines a second before any drop.
pub const CAPACITY: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub id: &'static str,
    pub generation: u64,
}

#[derive(Debug)]
pub enum Msg {
    Log {
        key: Key,
        stream: Stream,
        line: String,
    },
    Ready {
        key: Key,
        detail: String,
    },
    /// `text` is the kind followed by the JSON; `split` is where the JSON starts. One allocation.
    Event {
        key: Key,
        text: String,
        split: usize,
    },
}

impl Msg {
    pub fn event(key: Key, kind: &str, json: &str) -> Msg {
        let mut text = String::with_capacity(kind.len() + json.len());
        text.push_str(kind);
        text.push_str(json);
        Msg::Event {
            key,
            text,
            split: kind.len(),
        }
    }

    pub fn key(&self) -> Key {
        match self {
            Msg::Log { key, .. } | Msg::Ready { key, .. } | Msg::Event { key, .. } => *key,
        }
    }
}

pub struct Pipe {
    ring: Ring<Msg>,
    waker: OnceLock<Thread>,
    urgent: OnceLock<Thread>,
    dropped: AtomicU64,
}

impl Default for Pipe {
    fn default() -> Self {
        Pipe::new(CAPACITY)
    }
}

impl Pipe {
    pub fn new(capacity: usize) -> Self {
        Pipe {
            ring: Ring::new(capacity),
            waker: OnceLock::new(),
            urgent: OnceLock::new(),
            dropped: AtomicU64::new(0),
        }
    }

    fn wake(&self) {
        if let Some(t) = self.waker.get() {
            t.unpark();
        }
    }

    fn wake_urgent(&self) {
        match self.urgent.get() {
            Some(t) => t.unpark(),
            None => self.wake(),
        }
    }

    /// Never blocks except for `Ready` on a full ring (up to 5 s). Returns false when dropped.
    pub fn push(&self, m: Msg, dropped: &AtomicU64) -> bool {
        let urgent = matches!(m, Msg::Ready { .. });
        // the window waits for these; latency samples only go to a file
        let prompt = matches!(&m, Msg::Event { text, split, .. } if &text[..*split] != logging::latency::KIND);
        match self.ring.try_push(m) {
            Ok(()) => {
                if urgent {
                    self.wake_urgent();
                } else if prompt || self.ring.len() >= self.ring.capacity() / 2 {
                    self.wake();
                }
                true
            }
            Err(m) if urgent => {
                let mut m = m;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    self.wake_urgent();
                    std::thread::sleep(Duration::from_millis(1));
                    match self.ring.try_push(m) {
                        Ok(()) => {
                            self.wake_urgent();
                            return true;
                        }
                        Err(back) if Instant::now() < deadline => m = back,
                        Err(_) => break,
                    }
                }
                dropped.fetch_add(1, Ordering::Relaxed);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(_) => {
                dropped.fetch_add(1, Ordering::Relaxed);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn pop(&self) -> Option<Msg> {
        self.ring.pop()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}

/// `tick` also runs on a normal-priority thread for each `ready`, so it must be safe from two threads.
/// It returns how long the drain may sleep before the next pass (at most [`INTERVAL`]), or
/// `None` to stop.
pub fn spawn_drain(
    pipe: &Arc<Pipe>,
    name: &str,
    tick: impl Fn() -> Option<Duration> + Send + Sync + 'static,
) -> Option<JoinHandle<()>> {
    let tick = Arc::new(tick);
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let (pipe2, tick2, alive2) = (pipe.clone(), tick.clone(), alive.clone());
        let _ = std::thread::Builder::new()
            .name(format!("{name}-ready"))
            .spawn(move || {
                let _ = pipe2.urgent.set(std::thread::current());
                while alive2.load(Ordering::Acquire) {
                    std::thread::park_timeout(Duration::from_secs(1));
                    if !alive2.load(Ordering::Acquire) || tick2().is_none() {
                        break;
                    }
                }
            });
    }
    let pipe = pipe.clone();
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            crate::tuning::host_background_thread(tetherly_windows::cpu::Role::Logging);
            let _ = pipe.waker.set(std::thread::current());
            let mut nap = INTERVAL;
            loop {
                std::thread::park_timeout(nap);
                match tick() {
                    Some(d) => nap = d.min(INTERVAL),
                    None => break,
                }
            }
            alive.store(false, Ordering::Release);
            if let Some(t) = pipe.urgent.get() {
                t.unpark();
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key {
            id: "a",
            generation: 1,
        }
    }

    #[test]
    fn full_ring_drops_and_counts_but_never_drops_ready() {
        let pipe = Arc::new(Pipe::new(4));
        let mine = AtomicU64::new(0);
        for i in 0..6 {
            pipe.push(
                Msg::Log {
                    key: key(),
                    stream: Stream::Out,
                    line: format!("{i}"),
                },
                &mine,
            );
        }
        assert_eq!(mine.load(Ordering::Relaxed), 2);
        assert_eq!(pipe.dropped(), 2);
        // a ready on a full ring waits for the drain instead of being lost
        let p2 = pipe.clone();
        let drain = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let mut n = 0;
            while n < 5 {
                if p2.pop().is_some() {
                    n += 1;
                }
            }
        });
        assert!(pipe.push(
            Msg::Ready {
                key: key(),
                detail: String::new()
            },
            &mine
        ));
        drain.join().unwrap();
        assert_eq!(mine.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn event_is_one_string_split_at_the_kind() {
        match Msg::event(key(), "latency", "{\"x\":1}") {
            Msg::Event { text, split, .. } => {
                assert_eq!(&text[..split], "latency");
                assert_eq!(&text[split..], "{\"x\":1}");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn drain_thread_ticks_until_told_to_stop() {
        let pipe = Arc::new(Pipe::default());
        let n = Arc::new(AtomicU64::new(0));
        let n2 = n.clone();
        let t = spawn_drain(&pipe, "test-drain", move || {
            (n2.fetch_add(1, Ordering::SeqCst) < 2).then_some(INTERVAL)
        })
        .unwrap();
        t.join().unwrap();
        assert!(n.load(Ordering::SeqCst) >= 3);
    }
}
