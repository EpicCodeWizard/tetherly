//! Cable priority: while a real-time stream is registered, bulk transfers on the shared USB bus
//! are capped and split into pieces of about 1 ms of bus time. With no stream, no limit.
//!
//! ```ignore
//! let cable = tetherly_feature::cable::stream("camera", 2_000_000); // bytes per second on the cable
//! // where the stats line is built, once a second:
//! cable.set_rate(measured_bytes_per_sec);
//! // the stream stops: drop(cable), or let it fall out of scope with the session
//! ```
//!
//! ```ignore
//! let bulk = tetherly_feature::cable::bulk();
//! let mut sent = 0;
//! while sent < data.len() {
//!     let n = bulk.take(data.len() - sent); // all of it, at once, when no stream is live
//!     sock.write_all(&data[sent..sent + n])?;
//!     sent += n;
//! }
//! ```

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tetherly_windows::process;

/// Bus shape. Every field has a sensible default; see [`Config::default`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// Total cable throughput, bytes per second (USB 2.0 via usbmux measured 26 to 33 MB/s).
    pub bus_bytes_per_sec: u64,
    /// Streams' registered rates are multiplied by this before they are reserved.
    pub headroom_factor: f64,
    /// Extra reserve on top, bytes per second.
    pub headroom_bytes_per_sec: u64,
    /// The longest a stream packet should wait behind one bulk piece, microseconds.
    pub max_wait_us: u32,
    /// Bulk is never capped below this, bytes per second.
    pub min_bulk_bytes_per_sec: u64,
}

impl Config {
    pub const DEFAULT: Config = Config {
        bus_bytes_per_sec: 30_000_000,
        headroom_factor: 1.5,
        headroom_bytes_per_sec: 1_000_000,
        max_wait_us: 1000,
        min_bulk_bytes_per_sec: 1_000_000,
    };

    /// The bulk cap with `streams_bytes_per_sec` registered in total.
    pub fn bulk_rate(&self, streams_bytes_per_sec: u64) -> u64 {
        let reserve = (streams_bytes_per_sec as f64 * self.headroom_factor) as u64
            + self.headroom_bytes_per_sec;
        self.bus_bytes_per_sec
            .saturating_sub(reserve)
            .max(self.min_bulk_bytes_per_sec)
            .max(1)
    }

    /// The largest bulk piece while a stream is live: `max_wait_us` of bus time, rounded up to 4 KB.
    pub fn piece(&self) -> usize {
        let bytes = self.bus_bytes_per_sec as u128 * self.max_wait_us as u128 / 1_000_000;
        (bytes.div_ceil(4096) * 4096).clamp(4096, 1 << 24) as usize
    }
}

impl Default for Config {
    fn default() -> Self {
        Config::DEFAULT
    }
}

struct StreamSlot {
    id: u64,
    name: String,
    rate: u64,
}

struct State {
    cfg: Config,
    streams: Vec<StreamSlot>,
    next_id: u64,
    /// GCRA theoretical arrival time of the next bulk byte; None while unlimited.
    tat: Option<Instant>,
    /// Bumped when the cap lifts, so blocked callers return at once.
    epoch: u64,
    /// The 1 ms timer while any stream is registered, so sub-ms waits are not rounded to 15.6 ms.
    timer: Option<process::Shared>,
}

/// The limiter. The process-wide one is behind [`stream`] and [`bulk`].
pub struct Arbiter {
    /// Bulk bytes per second while limited; 0 = no stream registered, no limit.
    cap: AtomicU64,
    piece: AtomicUsize,
    state: Mutex<State>,
    cv: Condvar,
    hold_timer: bool,
}

static GLOBAL: Arbiter = Arbiter::with(Config::DEFAULT, true);

impl Arbiter {
    const fn with(cfg: Config, hold_timer: bool) -> Arbiter {
        Arbiter {
            cap: AtomicU64::new(0),
            piece: AtomicUsize::new(0),
            state: Mutex::new(State {
                cfg,
                streams: Vec::new(),
                next_id: 1,
                tat: None,
                epoch: 0,
                timer: None,
            }),
            cv: Condvar::new(),
            hold_timer,
        }
    }

    /// A private arbiter (it does not touch the process timer).
    pub fn new(cfg: Config) -> Arbiter {
        Arbiter::with(cfg, false)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the timer guard to drop outside the lock when the last stream left.
    fn recompute(&self, st: &mut State) -> Option<process::Shared> {
        if st.streams.is_empty() {
            self.cap.store(0, Ordering::SeqCst);
            st.tat = None;
            st.epoch += 1;
            self.cv.notify_all();
            return st.timer.take();
        }
        let sum: u64 = st
            .streams
            .iter()
            .map(|s| s.rate)
            .fold(0, u64::saturating_add);
        self.piece.store(st.cfg.piece(), Ordering::SeqCst);
        self.cap.store(st.cfg.bulk_rate(sum), Ordering::SeqCst);
        if self.hold_timer && st.timer.is_none() {
            st.timer = Some(timer_1ms());
        }
        None
    }

    /// Replaces the bus shape; applies to the next bulk piece.
    pub fn configure(&self, cfg: Config) {
        let mut st = self.lock();
        st.cfg = cfg;
        let t = self.recompute(&mut st);
        drop(st);
        drop(t);
    }

    pub fn config(&self) -> Config {
        self.lock().cfg
    }

    /// Registers a live real-time stream at `bytes_per_sec`; unregistered when the guard drops.
    pub fn stream(&self, name: &str, bytes_per_sec: u64) -> StreamGuard<'_> {
        let mut st = self.lock();
        let id = st.next_id;
        st.next_id += 1;
        st.streams.push(StreamSlot {
            id,
            name: name.to_string(),
            rate: bytes_per_sec,
        });
        self.recompute(&mut st);
        StreamGuard { arb: self, id }
    }

    /// The bulk side of this arbiter.
    pub fn bulk(&self) -> Bulk<'_> {
        Bulk { arb: self }
    }

    /// Registered streams, name and rate.
    pub fn streams(&self) -> Vec<(String, u64)> {
        self.lock()
            .streams
            .iter()
            .map(|s| (s.name.clone(), s.rate))
            .collect()
    }

    fn set_rate(&self, id: u64, bytes_per_sec: u64) {
        let mut st = self.lock();
        if let Some(s) = st.streams.iter_mut().find(|s| s.id == id) {
            s.rate = bytes_per_sec;
        }
        self.recompute(&mut st);
    }

    fn unregister(&self, id: u64) {
        let mut st = self.lock();
        st.streams.retain(|s| s.id != id);
        let t = self.recompute(&mut st);
        drop(st);
        drop(t);
    }

    /// Reserves `bytes` of bus time and waits for its turn (GCRA, no burst). Returns early if
    /// the cap lifts.
    fn pace_slow(&self, bytes: usize) {
        let mut st = self.lock();
        let cap = self.cap.load(Ordering::SeqCst);
        if cap == 0 || bytes == 0 {
            return;
        }
        let now = Instant::now();
        let send_at = match st.tat {
            Some(t) if t > now => t,
            _ => now,
        };
        st.tat = Some(send_at + Duration::from_secs_f64(bytes as f64 / cap as f64));
        let epoch = st.epoch;
        loop {
            let now = Instant::now();
            if now >= send_at || st.epoch != epoch {
                return;
            }
            let left = send_at - now;
            if left > PRECISE_TAIL {
                st = self
                    .cv
                    .wait_timeout(st, left - PRECISE_TAIL)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            } else {
                // a condvar wait rounds to the timer tick (up to 15.6 ms); late wakers bunch up
                drop(st);
                precise_sleep(left);
                return;
            }
        }
    }
}

const PRECISE_TAIL: Duration = Duration::from_millis(2);

#[cfg(windows)]
fn precise_sleep(d: Duration) {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::*;
    struct Timer(HANDLE);
    impl Drop for Timer {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(self.0);
                }
            }
        }
    }
    // declared here: the `windows` binding needs Win32_Security for its first argument
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateWaitableTimerExW(
            attrs: *const c_void,
            name: *const u16,
            flags: u32,
            access: u32,
        ) -> *mut c_void;
    }
    thread_local! {
        static TIMER: Timer = Timer(HANDLE(unsafe {
            CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)
        }));
    }
    let done = TIMER.with(|t| {
        if t.0.is_invalid() {
            return false;
        }
        // relative due time, 100 ns units
        let due = -((d.as_nanos() / 100).max(1) as i64);
        unsafe {
            if SetWaitableTimer(t.0, &due, 0, None, None, false).is_err() {
                return false;
            }
            WaitForSingleObject(t.0, INFINITE) == windows::Win32::Foundation::WAIT_OBJECT_0
        }
    });
    if !done {
        std::thread::sleep(d);
    }
}

#[cfg(not(windows))]
fn precise_sleep(d: Duration) {
    std::thread::sleep(d);
}

/// Held by a live real-time stream; dropping it unregisters the stream.
pub struct StreamGuard<'a> {
    arb: &'a Arbiter,
    id: u64,
}

impl StreamGuard<'_> {
    /// The stream's measured rate changed (bytes per second on the cable).
    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.arb.set_rate(self.id, bytes_per_sec);
    }
}

impl Drop for StreamGuard<'_> {
    fn drop(&mut self) {
        self.arb.unregister(self.id);
    }
}

/// The bulk side: consult it before each piece a bulk transfer puts on the wire.
#[derive(Clone, Copy)]
pub struct Bulk<'a> {
    arb: &'a Arbiter,
}

impl Bulk<'_> {
    /// A stream is registered: bulk is capped and split.
    #[inline]
    pub fn limited(&self) -> bool {
        self.arb.cap.load(Ordering::Relaxed) != 0
    }

    /// The bulk cap in bytes per second, 0 when unlimited.
    pub fn rate(&self) -> u64 {
        self.arb.cap.load(Ordering::Relaxed)
    }

    /// How much of `want` may go on the wire at once. Does not wait.
    #[inline]
    pub fn piece(&self, want: usize) -> usize {
        if self.arb.cap.load(Ordering::Relaxed) == 0 {
            want
        } else {
            want.min(self.arb.piece.load(Ordering::Relaxed).max(1))
        }
    }

    /// Charges `bytes` against the cap, waiting until they may go.
    #[inline]
    pub fn pace(&self, bytes: usize) {
        if self.arb.cap.load(Ordering::Relaxed) != 0 {
            self.arb.pace_slow(bytes);
        }
    }

    /// For a sender: the size of the next piece of `want` bytes, after waiting for its turn.
    #[inline]
    pub fn take(&self, want: usize) -> usize {
        if self.arb.cap.load(Ordering::Relaxed) == 0 {
            return want;
        }
        let n = want.min(self.arb.piece.load(Ordering::Relaxed).max(1));
        self.arb.pace_slow(n);
        n
    }
}

/// Registers a live real-time stream with the process-wide arbiter.
pub fn stream(name: &str, bytes_per_sec: u64) -> StreamGuard<'static> {
    GLOBAL.stream(name, bytes_per_sec)
}

/// The process-wide bulk limiter.
#[inline]
pub fn bulk() -> Bulk<'static> {
    Bulk { arb: &GLOBAL }
}

/// Replaces the process-wide bus shape.
pub fn configure(cfg: Config) {
    GLOBAL.configure(cfg);
}

/// The process-wide bus shape.
pub fn config() -> Config {
    GLOBAL.config()
}

/// Streams registered with the process-wide arbiter, name and rate.
pub fn streams() -> Vec<(String, u64)> {
    GLOBAL.streams()
}

fn timer_1ms() -> process::Shared {
    process::shared(process::TIMER_RESOLUTION, || {
        #[cfg(windows)]
        {
            use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
            let ok = unsafe { timeBeginPeriod(1) } == 0;
            (ok, move || {
                if ok {
                    unsafe { timeEndPeriod(1) };
                }
            })
        }
        #[cfg(not(windows))]
        {
            (false, || {})
        }
    })
    .0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn arithmetic() {
        let c = Config::default();
        assert_eq!(c.piece(), 32 << 10);
        assert_eq!(c.bulk_rate(0), 29_000_000);
        assert_eq!(c.bulk_rate(2_000_000), 26_000_000);
        assert_eq!(c.bulk_rate(10_000_000), 14_000_000);
        assert_eq!(
            c.bulk_rate(100_000_000),
            c.min_bulk_bytes_per_sec,
            "never below the floor"
        );
        let small = Config {
            bus_bytes_per_sec: 8_000_000,
            max_wait_us: 500,
            ..c
        };
        assert_eq!(small.piece(), 4096);
        let tiny = Config {
            bus_bytes_per_sec: 1000,
            max_wait_us: 1,
            min_bulk_bytes_per_sec: 0,
            ..c
        };
        assert_eq!(tiny.piece(), 4096, "never below one page");
        assert_eq!(tiny.bulk_rate(10), 1, "never zero");
    }

    #[test]
    fn unlimited_without_streams() {
        let a = Arbiter::new(Config::default());
        let b = a.bulk();
        assert!(!b.limited());
        assert_eq!(b.rate(), 0);
        assert_eq!(b.piece(4 << 20), 4 << 20);
        let t0 = Instant::now();
        for _ in 0..1000 {
            assert_eq!(b.take(1 << 20), 1 << 20);
            b.pace(1 << 20);
        }
        assert!(t0.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn registering_caps_and_splits_and_rates_update() {
        let a = Arbiter::new(Config::default());
        let s = a.stream("camera", 2_000_000);
        let b = a.bulk();
        assert!(b.limited());
        assert_eq!(b.rate(), 26_000_000);
        assert_eq!(b.piece(1 << 20), 32 << 10);
        assert_eq!(b.piece(1000), 1000);
        s.set_rate(4_000_000);
        assert_eq!(b.rate(), 23_000_000);
        let m = a.stream("microphone", 200_000);
        assert_eq!(b.rate(), 22_700_000);
        assert_eq!(a.streams().len(), 2);
        drop(s);
        assert_eq!(b.rate(), 28_700_000);
        drop(m);
        assert!(!b.limited());
        assert_eq!(b.piece(1 << 20), 1 << 20);
    }

    #[test]
    fn capped_rate_holds() {
        // 8 MB/s bus, 1 MB/s stream: bulk 5.5 MB/s in 8 KB pieces
        let cfg = Config {
            bus_bytes_per_sec: 8_000_000,
            ..Config::default()
        };
        let a = Arbiter::new(cfg);
        let _s = a.stream("test", 1_000_000);
        let b = a.bulk();
        assert_eq!(b.rate(), 5_500_000);
        let t0 = Instant::now();
        let mut moved = 0usize;
        while moved < 2_750_000 {
            moved += b.take(1 << 20);
        }
        let secs = t0.elapsed().as_secs_f64();
        // 0.5 s at the cap; the first piece goes at once
        assert!(secs > 0.4, "{secs} s: the cap was not applied");
    }

    #[test]
    fn last_unregister_lifts_at_once_and_wakes_a_blocked_caller() {
        // 1 MB/s floor, 1 MB pieces: the second call would wait about a second
        let cfg = Config {
            bus_bytes_per_sec: 2_000_000,
            headroom_bytes_per_sec: 0,
            min_bulk_bytes_per_sec: 1_000_000,
            max_wait_us: 500_000,
            ..Config::default()
        };
        let a = Arbiter::new(cfg);
        let s = a.stream("test", 2_000_000);
        let b = a.bulk();
        assert_eq!(b.rate(), 1_000_000);
        let piece = b.piece(usize::MAX);
        assert_eq!(piece, 1_003_520, "half a second of bus");
        assert_eq!(b.take(8 << 20), piece);
        b.take(8 << 20); // reserves the next second
        std::thread::scope(|sc| {
            let started = Instant::now();
            let h = sc.spawn(|| {
                let t = Instant::now();
                b.pace(1 << 20);
                t.elapsed()
            });
            std::thread::sleep(Duration::from_millis(100));
            drop(s);
            let waited = h.join().unwrap();
            assert!(
                waited < Duration::from_millis(600),
                "woke {waited:?} after start"
            );
            assert!(started.elapsed() < Duration::from_millis(700));
        });
        assert!(!b.limited());
        let t0 = Instant::now();
        assert_eq!(b.take(8 << 20), 8 << 20);
        assert!(t0.elapsed() < Duration::from_millis(5));
    }

    #[test]
    fn concurrent_bulk_and_streams() {
        let cfg = Config {
            bus_bytes_per_sec: 16_000_000,
            ..Config::default()
        };
        let a = Arc::new(Arbiter::new(cfg));
        let stop = AtomicBool::new(false);
        let moved = AtomicU64::new(0);
        std::thread::scope(|sc| {
            for _ in 0..6 {
                sc.spawn(|| {
                    let b = a.bulk();
                    while !stop.load(Ordering::SeqCst) {
                        let n = b.take(256 << 10);
                        assert!(n <= 256 << 10);
                        if b.limited() {
                            assert!(n <= 16 << 10 || n == 256 << 10, "piece {n}");
                        }
                        moved.fetch_add(n as u64, Ordering::SeqCst);
                    }
                });
            }
            for i in 0..50u64 {
                let g = a.stream("flap", 500_000 + i * 10_000);
                g.set_rate(1_000_000);
                std::thread::sleep(Duration::from_millis(2));
                drop(g);
            }
            // one steady stream: aggregate bulk stays under the cap
            let g = a.stream("steady", 2_000_000);
            let cap = a.bulk().rate();
            assert_eq!(cap, 12_000_000);
            std::thread::sleep(Duration::from_millis(50));
            let m0 = moved.load(Ordering::SeqCst);
            let t0 = Instant::now();
            std::thread::sleep(Duration::from_millis(500));
            let rate = (moved.load(Ordering::SeqCst) - m0) as f64 / t0.elapsed().as_secs_f64();
            assert!(rate < cap as f64 * 1.25, "{rate} B/s over a {cap} B/s cap");
            drop(g);
            assert!(a.streams().is_empty());
            stop.store(true, Ordering::SeqCst);
        });
        assert!(!a.bulk().limited());
    }
}
