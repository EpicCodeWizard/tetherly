//! Host-only latency benches for the datalink cells (latency pass 2026-12).
//!
//! Everything runs through the data link's fake phone (`datalink::testing::FakePhone`): the PC
//! side is the real `Link::global()`, the phone end is in-process duplex pipes, so these numbers
//! are the PC software path (mux, scheduler, credits, pacing, the Channel hop, thread wakeups),
//! not a cable. Only public APIs that existed before this pass are used, so the file also builds
//! against the pre-pass tree for A/B runs.
//!
//! Run: `cargo test -p tetherly-tests --features link --test latency_datalink -- --ignored --nocapture --test-threads=1`

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use datalink::testing::{Accepted, FakePhone};
use datalink::{Channel, ChannelStatus, Link, Priority};

const T: Duration = Duration::from_secs(5);

fn stats(label: &str, mut us: Vec<f64>) {
    assert!(!us.is_empty(), "{label}: no samples");
    us.sort_by(|a, b| a.total_cmp(b));
    let p = |q: f64| us[((us.len() as f64 - 1.0) * q).round() as usize];
    println!(
        "{label}: n={} p50={:.1}us p95={:.1}us p99={:.1}us max={:.1}us",
        us.len(),
        p(0.50),
        p(0.95),
        p(0.99),
        us[us.len() - 1]
    );
}

fn micros(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

/// Opens `service` and returns the PC channel with the phone's end.
fn open_pair(phone: &'static FakePhone, service: &str, priority: Priority) -> (Channel, Accepted, datalink::testing::Service) {
    let mut svc = phone.serve(service);
    let ch = Link::global().open(service, priority).expect("open");
    let a = svc.accept(T).expect("the phone saw the open");
    (ch, a, svc)
}

/// Phone end echoing exactly what arrives, on a plain thread.
fn echo(a: Accepted) {
    std::thread::spawn(move || {
        let mut b = a.into_blocking();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match b.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if b.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn rtt(priority: Priority, size: usize, iters: usize) {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let name = format!("bench-rtt-{priority:?}-{size}").to_lowercase();
    let (mut ch, a, _svc) = open_pair(phone, &name, priority);
    let own = a.own_stream;
    echo(a);
    let msg: Vec<u8> = (0..size).map(|i| i as u8).collect();
    let mut back = vec![0u8; size];
    let mut us = Vec::with_capacity(iters);
    for i in 0..iters + iters / 10 {
        let t = Instant::now();
        ch.write_all(&msg).unwrap();
        ch.read_exact(&mut back).unwrap();
        let d = t.elapsed();
        if i >= iters / 10 {
            us.push(micros(d));
        }
    }
    assert_eq!(back, msg);
    let kind = if own { "own-stream" } else { "multiplexed" };
    stats(&format!("datalink rtt {priority:?} {kind} {size} B"), us);
    drop(ch);
    phone.unserve(&name);
}

#[test]
#[ignore]
fn bench_rtt_small_messages() {
    for size in [64, 1024, 16 * 1024] {
        rtt(Priority::Interactive, size, 3000);
        rtt(Priority::Realtime, size, 3000);
    }
}

/// One-way latency of 1 KiB realtime frames sent every ~1 ms while a bulk channel saturates the
/// link (paced while the realtime channel is open), plus an interactive (multiplexed) probe.
#[test]
#[ignore]
fn bench_realtime_under_bulk() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    for (label, prio) in [("realtime own-stream", Priority::Realtime), ("interactive multiplexed", Priority::Interactive)] {
        for loaded in [false, true] {
            let stop = Arc::new(AtomicBool::new(false));
            let moved = Arc::new(AtomicU64::new(0));
            let mut bulk_threads = Vec::new();
            if loaded {
                let (mut bch, ba, _bsvc) = open_pair(phone, "bench-bulk", Priority::Bulk);
                let m = moved.clone();
                bulk_threads.push(std::thread::spawn(move || {
                    let mut b = ba.into_blocking();
                    let mut buf = vec![0u8; 256 * 1024];
                    while let Ok(n) = b.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        m.fetch_add(n as u64, Ordering::Relaxed);
                    }
                }));
                let s = stop.clone();
                bulk_threads.push(std::thread::spawn(move || {
                    let chunk = vec![0x5au8; 64 * 1024];
                    while !s.load(Ordering::Relaxed) {
                        if bch.write_all(&chunk).is_err() {
                            break;
                        }
                    }
                }));
                // let the bulk pipe fill
                std::thread::sleep(Duration::from_millis(200));
            }
            let (mut ch, a, _svc) = open_pair(phone, "bench-rt", prio);
            let base = Instant::now();
            let (tx, rx) = mpsc::channel::<f64>();
            let rd = std::thread::spawn(move || {
                let mut b = a.into_blocking();
                let mut f = [0u8; 1024];
                while b.read_exact(&mut f).is_ok() {
                    let sent = u64::from_le_bytes(f[..8].try_into().unwrap());
                    let now = base.elapsed().as_nanos() as u64;
                    let _ = tx.send(now.saturating_sub(sent) as f64 / 1000.0);
                }
            });
            let mut frame = [0u8; 1024];
            for _ in 0..1500 {
                frame[..8].copy_from_slice(&(base.elapsed().as_nanos() as u64).to_le_bytes());
                ch.write_all(&frame).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(ch);
            let _ = rd.join();
            let us: Vec<f64> = rx.try_iter().skip(100).collect();
            let load = if loaded { "with bulk" } else { "idle" };
            stats(&format!("datalink one-way {label} 1 KiB {load}"), us);
            stop.store(true, Ordering::Relaxed);
            phone.unserve("bench-bulk");
            for t in bulk_threads {
                let _ = t.join();
            }
            if loaded {
                println!("datalink bulk moved during realtime run: {:.1} MB", moved.load(Ordering::Relaxed) as f64 / 1e6);
            }
            phone.unserve("bench-rt");
        }
    }
}

#[test]
#[ignore]
fn bench_channel_open_time() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    for prio in [Priority::Interactive, Priority::Realtime, Priority::Bulk] {
        let name = format!("bench-open-{prio:?}").to_lowercase();
        let mut svc = phone.serve(&name);
        let mut us = Vec::new();
        for i in 0..550 {
            let t = Instant::now();
            let ch = Link::global().open(&name, prio).unwrap();
            let d = t.elapsed();
            let a = svc.accept(T).unwrap();
            if i >= 50 {
                us.push(micros(d));
            }
            drop(ch);
            drop(a);
        }
        stats(&format!("datalink open {prio:?}"), us);
        phone.unserve(&name);
    }
}

/// Unplug to the channel ending `moved` (read returns), and plug to the first successful reopen.
#[test]
#[ignore]
fn bench_unplug_moved_and_replug_reopen() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    let mut moved = Vec::new();
    let mut reopen = Vec::new();
    for i in 0..60 {
        phone.plug().unwrap();
        let (mut ch, a, _svc) = open_pair(phone, "bench-move", Priority::Interactive);
        let (tx, rx) = mpsc::channel::<Instant>();
        let w = std::thread::spawn(move || {
            let mut b = [0u8; 16];
            while matches!(ch.read(&mut b), Ok(n) if n > 0) {}
            let at = Instant::now();
            let _ = tx.send(at);
            assert_eq!(ch.status(), ChannelStatus::Moved);
        });
        std::thread::sleep(Duration::from_millis(5));
        let t = Instant::now();
        phone.unplug();
        let at = rx.recv_timeout(T).expect("the read ended");
        w.join().unwrap();
        drop(a);
        let t2 = Instant::now();
        phone.plug().unwrap();
        let _ch = Link::global().open("bench-move", Priority::Interactive).unwrap();
        let d2 = t2.elapsed();
        if i >= 10 {
            moved.push(micros(at.duration_since(t)));
            reopen.push(micros(d2));
        }
    }
    stats("datalink unplug to moved", moved);
    stats("datalink plug to first reopen", reopen);
    phone.unserve("bench-move");
}

fn throughput(prio: Priority, total: usize) {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let name = format!("bench-tput-{prio:?}").to_lowercase();
    let (mut ch, a, _svc) = open_pair(phone, &name, prio);
    let own = a.own_stream;
    let sink = std::thread::spawn(move || {
        let mut b = a.into_blocking();
        let mut buf = vec![0u8; 256 * 1024];
        let mut got = 0usize;
        while got < total {
            match b.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        (got, Instant::now())
    });
    let chunk = vec![0xa5u8; 256 * 1024];
    let t = Instant::now();
    let mut sent = 0;
    while sent < total {
        ch.write_all(&chunk).unwrap();
        sent += chunk.len();
    }
    let (got, end) = sink.join().unwrap();
    assert_eq!(got, total);
    let secs = end.duration_since(t).as_secs_f64();
    let kind = if own { "own-stream" } else { "multiplexed" };
    println!("datalink throughput {prio:?} {kind} PC to phone: {:.0} MB/s ({} MiB in {:.3} s)", total as f64 / secs / 1e6, total >> 20, secs);
    // phone to PC
    drop(ch);
    phone.unserve(&name);
    let (mut ch, a, _svc) = open_pair(phone, &name, prio);
    let src = std::thread::spawn(move || {
        let mut b = a.into_blocking();
        let chunk = vec![0x3cu8; 256 * 1024];
        let mut sent = 0;
        while sent < total {
            if b.write_all(&chunk).is_err() {
                break;
            }
            sent += chunk.len();
        }
        b
    });
    let mut buf = vec![0u8; 256 * 1024];
    let t = Instant::now();
    let mut got = 0;
    while got < total {
        let n = ch.read(&mut buf).unwrap();
        assert!(n > 0);
        got += n;
    }
    let secs = t.elapsed().as_secs_f64();
    let _ = src.join();
    println!("datalink throughput {prio:?} {kind} phone to PC: {:.0} MB/s ({} MiB in {:.3} s)", total as f64 / secs / 1e6, total >> 20, secs);
    phone.unserve(&name);
}

#[test]
#[ignore]
fn bench_bulk_throughput() {
    throughput(Priority::Bulk, 512 << 20);
    throughput(Priority::Interactive, 256 << 20);
}

/// Quick, load-robust sanity of the bench plumbing (no timing asserts).
#[test]
fn bench_plumbing_sanity() {
    rtt(Priority::Interactive, 64, 20);
    rtt(Priority::Realtime, 1024, 20);
}
