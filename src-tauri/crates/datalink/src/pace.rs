//! Sharing one transport between channels, rebuilt from `usb::cable` for every transport. Each
//! session has a [`Pacer`]. While a realtime channel is open on it (multiplexed or with its own
//! stream), the session's own-stream bulk and interactive channels are paced in pieces of about
//! 1 ms of link time, so the realtime ones keep their measured rate plus headroom and interactive
//! traffic keeps a reserved share. With no realtime channel open there is no limit. Realtime bytes
//! are only counted, never delayed.
//!
//! Budget (bytes per second, `bus` = the transport's measured goodput):
//! - `all`  = bus - (sum of realtime rates x 1.5 + headroom): every own stream that is not
//!   realtime together; never below the floor.
//! - `bulk` = `all` - the interactive reserve: bulk alone, so interactive traffic (the control
//!   carrier with sidebands, clipboard, files metadata, and interactive own streams) always has
//!   room even when every bulk lane is busy.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tetherly_windows::process;
use tokio::sync::watch;

pub use usb::cable::Config;

/// Assumed for a realtime channel until its first window is measured.
pub const INITIAL_REALTIME: u64 = 2_000_000;
/// A realtime channel's rate is re-measured from its own bytes over windows this long (no timer:
/// the window closes on the first byte after it).
const WINDOW: Duration = Duration::from_millis(250);
/// Link speeds until the speed test or a saved figure is known, bytes per second.
pub const WIRED_GUESS: u64 = Config::DEFAULT.bus_bytes_per_sec;
pub const WIFI_GUESS: u64 = 5_000_000;
pub const BLUETOOTH_GUESS: u64 = 20_000;

/// Bumped whenever a realtime channel opens or closes on any pacer: what a deferred speed test
/// waits on instead of polling.
fn changes() -> &'static watch::Sender<u64> {
    static C: OnceLock<watch::Sender<u64>> = OnceLock::new();
    C.get_or_init(|| watch::channel(0).0)
}

/// Subscribe before checking [`Pacer::realtime_open`], so no change in between is missed.
pub fn realtime_changes() -> watch::Receiver<u64> {
    changes().subscribe()
}

/// A realtime hold ([`crate::Link::hold_realtime`]) came or went: the same wake-up.
pub(crate) fn bump_realtime_changes() {
    changes().send_modify(|n| *n += 1);
}

/// `usb::cable`'s bus shape for a link of `bus` bytes per second; the absolute reserves (1 MB/s
/// on a 30 MB/s cable) scale down with slower links.
pub fn config_for(bus: u64) -> Config {
    let d = Config::DEFAULT;
    let small = (bus / 30).clamp(1, d.headroom_bytes_per_sec);
    Config { bus_bytes_per_sec: bus.max(1), headroom_bytes_per_sec: small, min_bulk_bytes_per_sec: small.min(d.min_bulk_bytes_per_sec), ..d }
}

/// Kept free for interactive traffic while realtime is open: a tenth of the link, 64 KB/s to 2 MB/s.
pub fn interactive_reserve(bus: u64) -> u64 {
    (bus / 10).clamp(64_000, 2_000_000)
}

/// (`all`, `bulk`) with `realtime` bytes per second open.
pub fn limits(cfg: &Config, realtime: u64) -> (u64, u64) {
    let all = cfg.bulk_rate(realtime);
    let bulk = all.saturating_sub(interactive_reserve(cfg.bus_bytes_per_sec)).max(cfg.min_bulk_bytes_per_sec).max(1);
    (all.max(bulk), bulk)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Bulk,
    Interactive,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RealtimeInfo {
    pub service: String,
    pub bytes_per_sec: u64,
}

/// What the pacer does now, for `Status`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sharing {
    pub realtime: Vec<RealtimeInfo>,
    /// Bulk own streams' cap in bytes per second; 0 = no limit.
    #[serde(default)]
    pub bulk_cap: u64,
    /// Every non-realtime own stream together; 0 = no limit.
    #[serde(default)]
    pub all_cap: u64,
    #[serde(default)]
    pub bus: u64,
}

struct St {
    cfg: Config,
    realtime: HashMap<u64, RealtimeInfo>,
    next: u64,
    /// GCRA theoretical arrival times; None while unlimited.
    tat_all: Option<Instant>,
    tat_bulk: Option<Instant>,
    /// The 1 ms system timer while limited, so sub-ms waits are not rounded to 15.6 ms.
    timer: Option<process::Shared>,
}

pub struct Pacer {
    /// 0 = unlimited (no realtime channel open).
    all: AtomicU64,
    bulk: AtomicU64,
    piece: AtomicUsize,
    st: Mutex<St>,
    /// Bumped when the limit lifts, so paced writers go at once.
    lifted: watch::Sender<u64>,
    hold_timer: bool,
}

impl Pacer {
    pub fn new(bus: u64) -> Pacer {
        Self::with(config_for(bus), true)
    }

    /// A pacer with an exact shape that leaves the process timer alone (tests).
    pub fn with(cfg: Config, hold_timer: bool) -> Pacer {
        Pacer {
            all: AtomicU64::new(0),
            bulk: AtomicU64::new(0),
            piece: AtomicUsize::new(usize::MAX),
            st: Mutex::new(St { cfg, realtime: HashMap::new(), next: 1, tat_all: None, tat_bulk: None, timer: None }),
            lifted: watch::channel(0).0,
            hold_timer,
        }
    }

    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The link's measured speed changed.
    pub fn set_bus(&self, bytes_per_sec: u64) {
        let mut st = self.lock();
        let cfg = config_for(bytes_per_sec);
        if st.cfg == cfg {
            return;
        }
        st.cfg = cfg;
        let t = self.recompute(&mut st);
        drop(st);
        drop(t);
    }

    /// Returns the timer hold to drop outside the lock once the last realtime channel left.
    fn recompute(&self, st: &mut St) -> Option<process::Shared> {
        if st.realtime.is_empty() {
            self.all.store(0, Ordering::SeqCst);
            self.bulk.store(0, Ordering::SeqCst);
            self.piece.store(usize::MAX, Ordering::SeqCst);
            st.tat_all = None;
            st.tat_bulk = None;
            self.lifted.send_modify(|e| *e += 1);
            return st.timer.take();
        }
        let sum = st.realtime.values().map(|r| r.bytes_per_sec).fold(0, u64::saturating_add);
        let (all, bulk) = limits(&st.cfg, sum);
        self.piece.store(st.cfg.piece(), Ordering::SeqCst);
        self.bulk.store(bulk, Ordering::SeqCst);
        self.all.store(all, Ordering::SeqCst);
        if self.hold_timer && st.timer.is_none() {
            st.timer = Some(timer_1ms());
        }
        None
    }

    /// Registers an open realtime channel; it unregisters when the last clone drops.
    pub fn realtime(self: &Arc<Self>, service: &str) -> Arc<Realtime> {
        let id = {
            let mut st = self.lock();
            let id = st.next;
            st.next += 1;
            st.realtime.insert(id, RealtimeInfo { service: service.into(), bytes_per_sec: INITIAL_REALTIME });
            self.recompute(&mut st);
            id
        };
        changes().send_modify(|n| *n += 1);
        Arc::new(Realtime { pacer: self.clone(), id, win: Mutex::new((Instant::now(), 0)), rate: AtomicU64::new(INITIAL_REALTIME), closed: AtomicBool::new(false) })
    }

    fn set_rate(&self, id: u64, bytes_per_sec: u64) {
        let mut st = self.lock();
        if let Some(r) = st.realtime.get_mut(&id) {
            r.bytes_per_sec = bytes_per_sec;
        }
        self.recompute(&mut st);
    }

    fn unregister(&self, id: u64) {
        let mut st = self.lock();
        st.realtime.remove(&id);
        let t = self.recompute(&mut st);
        drop(st);
        drop(t);
        changes().send_modify(|n| *n += 1);
    }

    /// Realtime channels open on this transport now.
    pub fn realtime_open(&self) -> usize {
        self.lock().realtime.len()
    }

    /// The bus figure in bytes per second.
    pub fn bus(&self) -> u64 {
        self.lock().cfg.bus_bytes_per_sec
    }

    /// A realtime channel is open: non-realtime own streams are paced.
    #[inline]
    pub fn limited(&self) -> bool {
        self.all.load(Ordering::Relaxed) != 0
    }

    /// How much of `want` may go as one piece. Does not wait.
    #[inline]
    pub fn piece(&self, want: usize) -> usize {
        want.min(self.piece.load(Ordering::Relaxed).max(1))
    }

    /// Charges `bytes` and waits for their turn (GCRA). Bulk waits on both budgets, interactive
    /// on `all` only, so it never queues behind bulk. Returns at once when unlimited or when the
    /// limit lifts mid-wait.
    pub async fn pace(&self, class: Class, bytes: usize) {
        if !self.limited() || bytes == 0 {
            return;
        }
        let mut lifted = self.lifted.subscribe();
        let at = {
            let mut st = self.lock();
            let (all, bulk) = (self.all.load(Ordering::SeqCst), self.bulk.load(Ordering::SeqCst));
            if all == 0 {
                return;
            }
            let now = Instant::now();
            // two pieces of slack: a late timer wake-up (tokio ticks in whole ms) is caught up
            // instead of lost
            let slack = Duration::from_micros(2 * st.cfg.max_wait_us as u64);
            let floor = now.checked_sub(slack).unwrap_or(now);
            let cost = |rate: u64| Duration::from_secs_f64(bytes as f64 / rate.max(1) as f64);
            let mut at = st.tat_all.map_or(floor, |t| t.max(floor));
            if class == Class::Bulk {
                at = at.max(st.tat_bulk.map_or(floor, |t| t.max(floor)));
                st.tat_bulk = Some(at + cost(bulk));
            }
            st.tat_all = Some(at + cost(all));
            at
        };
        if at <= Instant::now() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(at.into()) => {}
            _ = lifted.changed() => {}
        }
    }

    pub fn sharing(&self) -> Sharing {
        let st = self.lock();
        let mut realtime: Vec<RealtimeInfo> = st.realtime.values().cloned().collect();
        realtime.sort_by(|a, b| a.service.cmp(&b.service));
        Sharing { realtime, bulk_cap: self.bulk.load(Ordering::SeqCst), all_cap: self.all.load(Ordering::SeqCst), bus: st.cfg.bus_bytes_per_sec }
    }
}

/// An open realtime channel. Its pumps call [`Realtime::count`] with what they move; the rate
/// feeds the pacer. Nothing here waits.
pub struct Realtime {
    pacer: Arc<Pacer>,
    id: u64,
    /// (window start, bytes in it)
    win: Mutex<(Instant, u64)>,
    rate: AtomicU64,
    closed: AtomicBool,
}

impl Realtime {
    /// Unregisters now (the channel ended) rather than when the last clone drops. Idempotent.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.pacer.unregister(self.id);
        }
    }

    pub fn count(&self, n: usize) {
        let seen = {
            let mut w = self.win.lock().unwrap_or_else(|e| e.into_inner());
            w.1 += n as u64;
            let el = w.0.elapsed();
            if el < WINDOW {
                return;
            }
            let seen = (w.1 as f64 / el.as_secs_f64()) as u64;
            *w = (Instant::now(), 0);
            seen
        };
        let old = self.rate.load(Ordering::Relaxed);
        // rises at once (a keyframe burst), falls slowly
        let new = if seen >= old { seen } else { (old * 3 + seen) / 4 };
        self.rate.store(new, Ordering::Relaxed);
        if new.abs_diff(old) * 20 > old && !self.closed.load(Ordering::Relaxed) {
            self.pacer.set_rate(self.id, new);
        }
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }
}

impl Drop for Realtime {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(windows)]
fn timer_1ms() -> process::Shared {
    // bool value: the type the camera and usb::cable use for this key
    process::shared(process::TIMER_RESOLUTION, || {
        use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
        let ok = unsafe { timeBeginPeriod(1) } == 0;
        (ok, move || {
            if ok {
                unsafe { timeEndPeriod(1) };
            }
        })
    })
    .0
}

#[cfg(not(windows))]
fn timer_1ms() -> process::Shared {
    process::shared(process::TIMER_RESOLUTION, || (false, || {})).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(bus: u64) -> Config {
        config_for(bus)
    }

    #[test]
    fn arithmetic() {
        let c = cfg(30_000_000);
        assert_eq!(c, Config::DEFAULT, "the cable keeps usb::cable's shape");
        // 30 MB/s, 2 MB/s realtime: 26 MB/s for all, 2 MB/s of it kept for interactive
        assert_eq!(limits(&c, 2_000_000), (26_000_000, 24_000_000));
        let (all, bulk) = limits(&c, 100_000_000);
        assert_eq!(bulk, c.min_bulk_bytes_per_sec, "never below the floor");
        assert!(all >= bulk);
        let slow = cfg(3_000_000);
        assert_eq!(slow.headroom_bytes_per_sec, 100_000);
        assert_eq!(interactive_reserve(3_000_000), 300_000);
        assert_eq!(limits(&slow, 200_000), (2_600_000, 2_300_000));
    }

    #[tokio::test]
    async fn unlimited_without_realtime() {
        let p = Arc::new(Pacer::with(cfg(8_000_000), false));
        assert!(!p.limited());
        assert_eq!(p.piece(4 << 20), 4 << 20);
        let t0 = Instant::now();
        for _ in 0..1000 {
            p.pace(Class::Bulk, 1 << 20).await;
        }
        assert!(t0.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn realtime_caps_and_lifts() {
        let p = Arc::new(Pacer::with(cfg(30_000_000), false));
        let r = p.realtime("camera");
        assert!(p.limited());
        assert_eq!(p.piece(1 << 20), 32 << 10);
        let s = p.sharing();
        assert_eq!((s.all_cap, s.bulk_cap), (26_000_000, 24_000_000));
        assert_eq!(s.realtime, vec![RealtimeInfo { service: "camera".into(), bytes_per_sec: INITIAL_REALTIME }]);
        let r2 = r.clone();
        drop(r);
        assert!(p.limited(), "a clone still holds it");
        drop(r2);
        assert!(!p.limited());
        assert_eq!(p.sharing().bulk_cap, 0);
    }

    #[tokio::test]
    async fn measured_rate_moves_the_cap() {
        let p = Arc::new(Pacer::with(cfg(30_000_000), false));
        let r = p.realtime("camera");
        // 500 KB in a bit over one window: about 2 MB/s or less, then a burst raises it at once
        r.count(500_000);
        std::thread::sleep(WINDOW + Duration::from_millis(10));
        r.count(4_000_000);
        assert!(r.rate() > INITIAL_REALTIME, "{} B/s", r.rate());
        assert_eq!(p.sharing().realtime[0].bytes_per_sec, r.rate());
        assert!(p.sharing().all_cap < 26_000_000);
    }

    #[tokio::test]
    async fn capped_rate_holds_and_interactive_is_not_queued_behind_bulk() {
        // 8 MB/s link, 1 MB/s realtime
        // holds the 1 ms timer as the app does; without it a wait rounds up to 15.6 ms
        let p = Arc::new(Pacer::with(Config { headroom_bytes_per_sec: 0, ..cfg(8_000_000) }, true));
        let _r = p.realtime("mic");
        p.set_rate(1, 1_000_000);
        let (all, bulk) = (p.sharing().all_cap, p.sharing().bulk_cap);
        assert_eq!((all, bulk), (6_500_000, 5_700_000));
        let t0 = Instant::now();
        let mut moved = 0usize;
        while moved < bulk as usize / 2 {
            let n = p.piece(1 << 20);
            p.pace(Class::Bulk, n).await;
            moved += n;
        }
        let secs = t0.elapsed().as_secs_f64();
        assert!(secs > 0.4, "{secs} s: the cap was not applied");
        assert!(secs < 1.0, "{secs} s: paced far below the cap");
        // bulk has reserved ahead on its own budget; interactive waits at most a piece or two
        for _ in 0..8 {
            p.pace(Class::Bulk, p.piece(1 << 20)).await;
        }
        let t = Instant::now();
        p.pace(Class::Interactive, 4096).await;
        assert!(t.elapsed() < Duration::from_millis(20), "interactive waited {:?}", t.elapsed());
    }

    #[tokio::test]
    async fn lifting_wakes_a_paced_writer() {
        let p = Arc::new(Pacer::with(Config { bus_bytes_per_sec: 2_000_000, headroom_bytes_per_sec: 0, min_bulk_bytes_per_sec: 100_000, max_wait_us: 500_000, ..Config::DEFAULT }, false));
        let r = p.realtime("camera");
        p.pace(Class::Bulk, 1 << 20).await;
        let q = p.clone();
        let h = tokio::spawn(async move {
            let t = Instant::now();
            q.pace(Class::Bulk, 1 << 20).await;
            t.elapsed()
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(r);
        let waited = h.await.unwrap();
        assert!(waited < Duration::from_millis(500), "woke after {waited:?}");
    }
}
