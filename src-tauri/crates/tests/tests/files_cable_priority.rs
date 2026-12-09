//! Cable priority on the loopback fake phone: every byte of the drive and of a synthetic
//! stream crosses one modelled 30 MB/s FIFO bus. Its own binary: the arbiter is process-wide.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use files_windows::backend::pooled::PooledBackend;
use files_windows::backend::usbmux_fs::UsbmuxFsBackend;
use files_windows::backend::{Entry, FsBackend};
use files_windows::error::FsError;
use tetherly_tests::files::testing::FakeServer;
use files_windows::transport::socket::LoopbackTcpTransport;
use files_windows::transport::{IoResult, Transport};

const BUS: f64 = 30_000_000.0;

struct Bus {
    free_at: Mutex<Instant>,
}

impl Bus {
    /// Returns how long the bytes queued.
    fn transmit(&self, n: usize) -> Duration {
        let now = Instant::now();
        let end;
        let start;
        {
            let mut f = self.free_at.lock().unwrap();
            start = (*f).max(now);
            end = start + Duration::from_secs_f64(n as f64 / BUS);
            *f = end;
        }
        let now2 = Instant::now();
        if end > now2 {
            std::thread::sleep(end - now2);
        }
        start - now
    }
}

struct BusTransport {
    inner: LoopbackTcpTransport,
    bus: Arc<Bus>,
}

impl Transport for BusTransport {
    fn connect(&mut self) -> IoResult {
        self.inner.connect()
    }
    fn send_all(&mut self, data: &[u8]) -> IoResult {
        self.bus.transmit(data.len());
        self.inner.send_all(data)
    }
    fn recv_all(&mut self, out: &mut [u8]) -> IoResult {
        self.inner.recv_all(out)?;
        self.bus.transmit(out.len());
        Ok(())
    }
    fn recv_some(&mut self, out: &mut [u8]) -> Result<usize, FsError> {
        let n = self.inner.recv_some(out)?;
        self.bus.transmit(n);
        Ok(n)
    }
    fn close(&mut self) {
        self.inner.close()
    }
    fn connected(&self) -> bool {
        self.inner.connected()
    }
    fn set_recv_timeout_ms(&mut self, ms: u32) {
        self.inner.set_recv_timeout_ms(ms)
    }
    fn wired(&self) -> bool {
        self.inner.wired()
    }
    fn set_paced(&mut self, on: bool) {
        self.inner.set_paced(on)
    }
}

/// Answers every read with zeros and drops every write.
struct Zeros;

impl FsBackend for Zeros {
    fn enumerate(&self, _path: &str) -> Result<Vec<Entry>, FsError> {
        Ok(Vec::new())
    }
    fn stat(&self, _path: &str) -> Result<Entry, FsError> {
        Err(FsError::NotFound)
    }
    fn read_range(&self, _path: &str, _offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        out.fill(0);
        Ok(out.len())
    }
    fn write_range(&self, _path: &str, _offset: u64, data: &[u8]) -> Result<u64, FsError> {
        Ok(data.len() as u64)
    }
    fn display_name(&self) -> String {
        "zeros".into()
    }
    fn connected(&self) -> bool {
        true
    }
}

fn pct(v: &mut [Duration], p: f64) -> Duration {
    if v.is_empty() {
        return Duration::ZERO;
    }
    v.sort();
    v[((v.len() as f64 * p).ceil() as usize).clamp(1, v.len()) - 1]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

struct Phase {
    mbs: f64,
    p50: Duration,
    p99: Duration,
    max: Duration,
    n: usize,
}

/// 6 requests in flight while a 2 MB/s stream sends 4 KB every 2 ms.
fn phase(pool: &Arc<PooledBackend>, bus: &Arc<Bus>, write: bool, register: bool, settle_ms: u64, secs: f64) -> Phase {
    let stop = AtomicBool::new(false);
    let moved = AtomicU64::new(0);
    let mut delays = Vec::new();
    let measured = std::thread::scope(|sc| {
        for _ in 0..6 {
            sc.spawn(|| {
                let req = if write { 256 << 10 } else { 1 << 20 };
                let mut buf = vec![0u8; req];
                let mut at = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    let n = if write {
                        pool.write_range("/sink", at, &buf).unwrap() as usize
                    } else {
                        pool.read_range_streamed("/big", at, &mut buf, &mut |_| {}).unwrap()
                    };
                    assert_eq!(n, req);
                    at += req as u64;
                    moved.fetch_add(n as u64, Ordering::SeqCst);
                }
            });
        }
        let guard = register.then(|| usb::cable::stream("test stream", 2_000_000));
        // settle: the window shrinks with the next request on each lane
        std::thread::sleep(Duration::from_millis(settle_ms));
        let m0 = moved.load(Ordering::SeqCst);
        let t0 = Instant::now();
        let mut big = Vec::new();
        while t0.elapsed().as_secs_f64() < secs {
            let d = bus.transmit(4096);
            if d > Duration::from_millis(2) && std::env::var("CABLE_DEBUG").is_ok() {
                big.push((t0.elapsed().as_millis(), d.as_micros()));
            }
            delays.push(d);
            std::thread::sleep(Duration::from_millis(2));
        }
        let mbs = (moved.load(Ordering::SeqCst) - m0) as f64 / t0.elapsed().as_secs_f64() / 1e6;
        if !big.is_empty() {
            println!("over 2 ms (at ms, us): {big:?}");
        }
        drop(guard);
        stop.store(true, Ordering::SeqCst);
        mbs
    });
    let n = delays.len();
    let p50 = pct(&mut delays, 0.5);
    let p99 = pct(&mut delays, 0.99);
    let max = delays.last().copied().unwrap_or_default();
    Phase { mbs: measured, p50, p99, max, n }
}

#[test]
fn stream_packets_wait_at_most_a_piece_behind_a_copy() {
    let server = FakeServer::start(Arc::new(Zeros)).unwrap();
    let bus = Arc::new(Bus { free_at: Mutex::new(Instant::now()) });
    let lanes: Vec<Box<dyn FsBackend>> = (0..7)
        .map(|_| {
            let t = BusTransport { inner: LoopbackTcpTransport::new_wired(server.port()), bus: bus.clone() };
            let b = UsbmuxFsBackend::new(Box::new(t), "iPhone");
            b.connect().unwrap();
            Box::new(b) as Box<dyn FsBackend>
        })
        .collect();
    let pool = Arc::new(PooledBackend::new(lanes));
    let cap = usb::cable::config().bulk_rate(2_000_000) as f64 / 1e6;

    let mut report = Vec::new();
    let mut failures = Vec::new();
    for write in [false, true] {
        let what = if write { "write" } else { "read" };
        let free = phase(&pool, &bus, write, false, 300, 1.0);
        let live = phase(&pool, &bus, write, true, 300, 1.5);
        assert!(!usb::cable::bulk().limited(), "cap lifted with the last stream");
        let after = phase(&pool, &bus, write, false, 0, 1.0);
        for (name, p) in [("no stream registered", &free), ("stream registered", &live), ("after unregister", &after)] {
            report.push(format!(
                "{what} {name}: copy {:.1} MB/s; stream packet wait p50 {:.2} ms p99 {:.2} ms max {:.2} ms (n {})",
                p.mbs,
                ms(p.p50),
                ms(p.p99),
                ms(p.max),
                p.n
            ));
        }
        if ms(live.p99) > 2.5 {
            failures.push(format!("{what}: stream p99 {:.2} ms behind the copy", ms(live.p99)));
        }
        if live.mbs > cap * 1.1 {
            failures.push(format!("{what}: copy {:.1} MB/s over the {cap:.1} MB/s cap", live.mbs));
        }
        if live.mbs < cap * 0.6 {
            failures.push(format!("{what}: copy {:.1} MB/s far under the {cap:.1} MB/s cap", live.mbs));
        }
        if after.mbs < 30.0 * 0.8 || free.mbs < 30.0 * 0.8 || after.mbs <= live.mbs {
            failures.push(format!("{what}: copy {:.1} MB/s unlimited, {:.1} MB/s after unregister", free.mbs, after.mbs));
        }
        if live.p99 >= free.p99 {
            failures.push(format!("{what}: registering did not help the stream"));
        }
    }
    for l in &report {
        println!("{l}");
    }
    assert!(failures.is_empty(), "{failures:#?}\n{report:#?}");
}
