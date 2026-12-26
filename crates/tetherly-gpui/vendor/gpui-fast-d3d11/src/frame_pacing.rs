// Added for Tetherly (not in gpui-fast 0.1.24): present pacing behind a frame-latency waitable
// object, after gelenmedya/gpui-pre-windows. With sync interval 0 the compositor showed only the
// newest queued frame at each refresh, so about half the presented frames never reached the
// screen; with the waitable object and Present(1) each refresh shows one frame.
//
// Knobs, read once, for A/B measurement:
// - TETHERLY_GPUI_PACING=off: the stock behaviour (no waitable flag, Present(0)).
// - TETHERLY_GPUI_FRAME_LATENCY=2: two frames in flight instead of one.
// - TETHERLY_GPUI_LATE_PRESENT0=1: a frame more than one refresh late presents with 0, no wait.
// - TETHERLY_GPUI_STATS=<file>: present counters, one json line a second (stats module below).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, IDXGISwapChain1,
    IDXGISwapChain2,
};
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::Interface;

fn flag(name: &str) -> bool {
    matches!(std::env::var(name).as_deref(), Ok("1") | Ok("on") | Ok("true"))
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("TETHERLY_GPUI_PACING").as_deref(),
            Ok("off") | Ok("0") | Ok("false")
        )
    })
}

fn late_present0() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("TETHERLY_GPUI_LATE_PRESENT0"))
}

fn max_latency() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("TETHERLY_GPUI_FRAME_LATENCY")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=3).contains(n))
            .unwrap_or(1)
    })
}

/// The flags every window swap chain is created and resized with.
pub(crate) fn swap_chain_flags() -> DXGI_SWAP_CHAIN_FLAG {
    if enabled() {
        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
    } else {
        DXGI_SWAP_CHAIN_FLAG(0)
    }
}

/// One display refresh, from DWM's timing; 4 ms when DWM does not say.
fn refresh_interval() -> Duration {
    static R: OnceLock<Duration> = OnceLock::new();
    *R.get_or_init(|| unsafe {
        let mut info = DWM_TIMING_INFO {
            cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        let mut freq = 0i64;
        if DwmGetCompositionTimingInfo(Default::default(), &mut info).is_ok()
            && QueryPerformanceFrequency(&mut freq).is_ok()
            && freq > 0
            && info.qpcRefreshPeriod > 0
        {
            Duration::from_nanos(
                (info.qpcRefreshPeriod as u128 * 1_000_000_000 / freq as u128) as u64,
            )
        } else {
            Duration::from_millis(4)
        }
    })
}

fn now_us() -> u64 {
    static E: OnceLock<Instant> = OnceLock::new();
    E.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1
}

/// Signalled when the queue has room, so a frame presented now shows at the next refresh.
pub(crate) struct FrameLatency {
    handle: HANDLE,
    // now_us() of the last present, 0 before the first
    last_present: AtomicU64,
}

impl FrameLatency {
    pub(crate) fn new(swap_chain: &IDXGISwapChain1) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let sc2 = swap_chain.cast::<IDXGISwapChain2>().ok()?;
        unsafe {
            sc2.SetMaximumFrameLatency(max_latency()).ok()?;
            let h = sc2.GetFrameLatencyWaitableObject();
            (!h.is_invalid()).then_some(Self {
                handle: h,
                last_present: AtomicU64::new(0),
            })
        }
    }

    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.handle, ms) == WAIT_OBJECT_0 }
    }

    fn late(&self) -> bool {
        let last = self.last_present.load(Ordering::Relaxed);
        last != 0 && now_us().saturating_sub(last) > refresh_interval().as_micros() as u64
    }
}

impl Drop for FrameLatency {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 1 when the queue has room (one frame per refresh), else 0 so a late frame never waits.
pub(crate) fn sync_interval(latency: Option<&FrameLatency>) -> u32 {
    let Some(f) = latency else {
        stats::on_sync(0, false);
        return 0;
    };
    let waited = Instant::now();
    let (sync, timeout) = if late_present0() && f.late() {
        // zero timeout keeps the waitable count balanced without blocking
        let _ = f.wait(0);
        (0, false)
    } else {
        // at most about one refresh for room in the queue
        let ms = (refresh_interval().as_micros() as u32).div_ceil(1000) + 1;
        if f.wait(ms.clamp(1, 20)) { (1, false) } else { (0, true) }
    };
    stats::on_sync(sync, timeout);
    stats::on_wait(waited.elapsed());
    f.last_present.store(now_us(), Ordering::Relaxed);
    sync
}

/// In-app present counters behind TETHERLY_GPUI_STATS=<file>; PresentMon cannot see frames on
/// the virtual display, so these are the smoothness source there.
pub mod stats {
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    static PRESENTS: AtomicU64 = AtomicU64::new(0);
    static SYNC1: AtomicU64 = AtomicU64::new(0);
    static SYNC0: AtomicU64 = AtomicU64::new(0);
    static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
    static FIRST_PRESENT_MS: AtomicU64 = AtomicU64::new(0);
    static STARTED: AtomicBool = AtomicBool::new(false);
    static WHEEL_EVENTS: AtomicU64 = AtomicU64::new(0);
    static WHEEL_MSGS: AtomicU64 = AtomicU64::new(0);

    /// One wheel event dispatched to gpui, made of `msgs` window messages.
    pub fn on_wheel(msgs: u64) {
        if enabled() {
            WHEEL_EVENTS.fetch_add(1, Ordering::Relaxed);
            WHEEL_MSGS.fetch_add(msgs, Ordering::Relaxed);
        }
    }

    #[derive(Default)]
    struct Win {
        presents: u64,
        first_present_unix_ms: u64,
        last: Option<Instant>,
        // present to present gaps in micros, this second
        gaps: Vec<u32>,
        // encode cpu time before Present in micros, this second
        cpu: Vec<u32>,
        // worker invalidate to paint start, paint start to end minus queue wait, queue wait
        invalidated: Option<Instant>,
        lat: Vec<u32>,
        frame: Vec<u32>,
        wait: Vec<u32>,
    }

    thread_local! {
        static PAINT: std::cell::Cell<(Option<Instant>, Duration)> =
            const { std::cell::Cell::new((None, Duration::ZERO)) };
    }

    fn us(d: Duration) -> u32 {
        d.as_micros().min(u32::MAX as u128) as u32
    }

    pub(crate) fn on_wait(d: Duration) {
        if enabled() {
            PAINT.with(|p| {
                let (s, w) = p.get();
                p.set((s, w + d));
            });
        }
    }

    fn worker() -> &'static Mutex<(Vec<u32>, Vec<u32>)> {
        static W: OnceLock<Mutex<(Vec<u32>, Vec<u32>)>> = OnceLock::new();
        W.get_or_init(Default::default)
    }

    /// The vsync worker's wait for the next composition, or its RedrawWindow call.
    pub fn on_worker(vsync: Option<Duration>, redraw: Option<Duration>) {
        if !enabled() {
            return;
        }
        if let Ok(mut w) = worker().lock() {
            if let Some(d) = vsync {
                w.0.push(us(d));
            }
            if let Some(d) = redraw {
                w.1.push(us(d));
            }
        }
    }

    /// The vsync worker invalidated `hwnd` for a frame.
    pub fn on_invalidate(hwnd: isize) {
        if !enabled() {
            return;
        }
        if let Ok(mut map) = wins().lock() {
            let w = map.entry(hwnd).or_default();
            w.invalidated.get_or_insert_with(Instant::now);
        }
    }

    /// The ui thread starts painting `hwnd`.
    pub fn on_paint_start(hwnd: isize) {
        if !enabled() {
            return;
        }
        let now = Instant::now();
        PAINT.with(|p| p.set((Some(now), Duration::ZERO)));
        if let Ok(mut map) = wins().lock() {
            let w = map.entry(hwnd).or_default();
            if let Some(t) = w.invalidated.take() {
                w.lat.push(us(now.duration_since(t)));
            }
        }
    }

    /// The ui thread finished painting `hwnd` (layout, paint, encode and present).
    pub fn on_paint_end(hwnd: isize) {
        if !enabled() {
            return;
        }
        let (start, wait) = PAINT.with(|p| p.replace((None, Duration::ZERO)));
        let Some(start) = start else { return };
        let total = start.elapsed();
        if let Ok(mut map) = wins().lock() {
            let w = map.entry(hwnd).or_default();
            w.frame.push(us(total.saturating_sub(wait)));
            w.wait.push(us(wait));
        }
    }

    fn wins() -> &'static Mutex<HashMap<isize, Win>> {
        static W: OnceLock<Mutex<HashMap<isize, Win>>> = OnceLock::new();
        W.get_or_init(Default::default)
    }

    fn path() -> Option<&'static str> {
        static P: OnceLock<Option<String>> = OnceLock::new();
        P.get_or_init(|| std::env::var("TETHERLY_GPUI_STATS").ok().filter(|s| !s.is_empty()))
            .as_deref()
    }

    pub fn enabled() -> bool {
        path().is_some()
    }

    fn unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub(crate) fn on_sync(sync: u32, timeout: bool) {
        if !enabled() {
            return;
        }
        if timeout {
            TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        }
        if sync == 1 {
            SYNC1.fetch_add(1, Ordering::Relaxed);
        } else {
            SYNC0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Process start to now in ms, from the kernel's creation time.
    fn since_process_start_ms() -> u64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        unsafe {
            if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_err() {
                return 0;
            }
        }
        // 100 ns ticks since 1601
        let created = (((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64) / 10_000;
        unix_ms().saturating_sub(created.saturating_sub(11_644_473_600_000))
    }

    /// One window present; `cpu` is the encode time on the calling thread before Present.
    pub(crate) fn on_present(hwnd: isize, cpu: Duration) {
        if !enabled() {
            return;
        }
        PRESENTS.fetch_add(1, Ordering::Relaxed);
        if FIRST_PRESENT_MS.load(Ordering::Relaxed) == 0 {
            FIRST_PRESENT_MS.store(since_process_start_ms().max(1), Ordering::Relaxed);
        }
        let now = Instant::now();
        if let Ok(mut map) = wins().lock() {
            let w = map.entry(hwnd).or_default();
            w.presents += 1;
            if w.first_present_unix_ms == 0 {
                w.first_present_unix_ms = unix_ms();
            }
            if let Some(last) = w.last {
                w.gaps
                    .push(now.duration_since(last).as_micros().min(u32::MAX as u128) as u32);
            }
            w.last = Some(now);
            w.cpu.push(cpu.as_micros().min(u32::MAX as u128) as u32);
        }
        if !STARTED.swap(true, Ordering::Relaxed) {
            let _ = std::thread::Builder::new()
                .name("gpui-stats".into())
                .spawn(writer);
        }
    }

    fn pct(v: &[u32], p: f64) -> f64 {
        if v.is_empty() {
            return 0.0;
        }
        let i = ((v.len() as f64 - 1.0) * p).round() as usize;
        v[i] as f64 / 1000.0
    }

    fn writer() {
        let Some(p) = path() else { return };
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) else {
            return;
        };
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let mut wl = Vec::new();
            if let Ok(mut map) = wins().lock() {
                for (h, w) in map.iter_mut() {
                    let mut g = std::mem::take(&mut w.gaps);
                    let mut c = std::mem::take(&mut w.cpu);
                    let mut la = std::mem::take(&mut w.lat);
                    let mut fr = std::mem::take(&mut w.frame);
                    let mut wa = std::mem::take(&mut w.wait);
                    g.sort_unstable();
                    c.sort_unstable();
                    la.sort_unstable();
                    fr.sort_unstable();
                    wa.sort_unstable();
                    let over1 = g.iter().filter(|&&x| x > 2_780).count();
                    let over2 = g.iter().filter(|&&x| x > 5_560).count();
                    wl.push(format!(
                        "{{\"hwnd\":{h},\"presents\":{},\"first_ms\":{},\"n\":{},\"gap_p50\":{:.3},\"gap_p95\":{:.3},\"gap_p99\":{:.3},\"gap_max\":{:.3},\"over_2_78\":{over1},\"over_5_56\":{over2},\"cpu_p50\":{:.3},\"cpu_p95\":{:.3},\"cpu_p99\":{:.3},\"frames\":{},\"lat_p50\":{:.3},\"lat_p95\":{:.3},\"frame_p50\":{:.3},\"frame_p95\":{:.3},\"frame_p99\":{:.3},\"wait_p50\":{:.3},\"wait_p95\":{:.3}}}",
                        w.presents,
                        w.first_present_unix_ms,
                        g.len(),
                        pct(&g, 0.5),
                        pct(&g, 0.95),
                        pct(&g, 0.99),
                        pct(&g, 1.0),
                        pct(&c, 0.5),
                        pct(&c, 0.95),
                        pct(&c, 0.99),
                        fr.len(),
                        pct(&la, 0.5),
                        pct(&la, 0.95),
                        pct(&fr, 0.5),
                        pct(&fr, 0.95),
                        pct(&fr, 0.99),
                        pct(&wa, 0.5),
                        pct(&wa, 0.95),
                    ));
                }
            }
            let (mut vw, mut rw) = worker()
                .lock()
                .map(|mut w| (std::mem::take(&mut w.0), std::mem::take(&mut w.1)))
                .unwrap_or_default();
            vw.sort_unstable();
            rw.sort_unstable();
            let line = format!(
                "{{\"wheel_events\":{},\"wheel_msgs\":{},\"vsync_n\":{},\"vsync_p50\":{:.3},\"vsync_p95\":{:.3},\"redraw_p50\":{:.3},\"redraw_p95\":{:.3},\"t\":{},\"presents\":{},\"sync1\":{},\"sync0\":{},\"timeouts\":{},\"first_present_ms\":{},\"windows\":[{}]}}\n",
                WHEEL_EVENTS.load(Ordering::Relaxed),
                WHEEL_MSGS.load(Ordering::Relaxed),
                vw.len(),
                pct(&vw, 0.5),
                pct(&vw, 0.95),
                pct(&rw, 0.5),
                pct(&rw, 0.95),
                unix_ms(),
                PRESENTS.load(Ordering::Relaxed),
                SYNC1.load(Ordering::Relaxed),
                SYNC0.load(Ordering::Relaxed),
                TIMEOUTS.load(Ordering::Relaxed),
                FIRST_PRESENT_MS.load(Ordering::Relaxed),
                wl.join(",")
            );
            let _ = f.write_all(line.as_bytes());
        }
    }
}

thread_local! {
    static FRAME: std::cell::Cell<(Option<Instant>, Duration)> =
        const { std::cell::Cell::new((None, Duration::ZERO)) };
}

/// Start of a window frame's encode on this thread.
pub(crate) fn mark_frame_start() {
    if stats::enabled() {
        FRAME.with(|f| f.set((Some(Instant::now()), Duration::ZERO)));
    }
}

/// Encode done, before the queue wait and Present.
pub(crate) fn mark_encoded() {
    if stats::enabled() {
        FRAME.with(|f| {
            let (start, _) = f.get();
            f.set((None, start.map(|s| s.elapsed()).unwrap_or_default()));
        });
    }
}

pub(crate) fn take_cpu() -> Duration {
    FRAME.with(|f| f.replace((None, Duration::ZERO)).1)
}
