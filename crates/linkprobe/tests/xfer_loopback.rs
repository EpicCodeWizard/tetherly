//! The linkxfer state machines on real UDP sockets: a sender and a receiver talk through a relay
//! on loopback that drops datagrams both ways, and the file arrives byte-exact. This is the loop a
//! feature adapter writes around `Endpoint` (poll, receive, one timer).

use linkprobe::linkxfer::bulk::{BulkReceiver, BulkSender, Endpoint, Params};
use linkprobe::linkxfer::live::{LiveConfig, LiveEvent, LiveReceiver, LiveSender};
use linkprobe::linkxfer::sim::{random_data, Rng};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// Drives one endpoint on a socket until `stop` says so. Returns the endpoint.
async fn drive<E: Endpoint + Send + 'static>(mut ep: E, sock: Arc<UdpSocket>, peer: SocketAddr, t0: Instant, done: Arc<std::sync::atomic::AtomicBool>, mut each: impl FnMut(&mut E, f64) + Send + 'static) -> E {
    let mut buf = vec![0u8; 2048];
    while !done.load(std::sync::atomic::Ordering::Relaxed) {
        let now = t0.elapsed().as_secs_f64();
        ep.on_timeout(now);
        while let Some(d) = ep.poll_transmit(now) {
            let _ = sock.send_to(&d, peer).await;
        }
        each(&mut ep, now);
        let wake = ep.next_wakeup(now).map_or(0.01, |t| (t - now).clamp(0.0005, 0.02));
        if let Ok(Ok((n, _))) = tokio::time::timeout(Duration::from_secs_f64(wake), sock.recv_from(&mut buf)).await {
            ep.on_datagram(t0.elapsed().as_secs_f64(), &buf[..n]);
        }
    }
    ep
}

/// A lossy two-way relay between `a_side` (where the sender sends) and `b_side`.
async fn relay(a_side: Arc<UdpSocket>, b_side: Arc<UdpSocket>, a_peer: SocketAddr, b_peer: SocketAddr, loss: f64, seed: u64, done: Arc<std::sync::atomic::AtomicBool>) {
    let mut rng = Rng(seed);
    let (mut ba, mut bb) = (vec![0u8; 2048], vec![0u8; 2048]);
    while !done.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::select! {
            Ok((n, _)) = a_side.recv_from(&mut ba) => { if rng.f() >= loss { let _ = b_side.send_to(&ba[..n], b_peer).await; } }
            Ok((n, _)) = b_side.recv_from(&mut bb) => { if rng.f() >= loss { let _ = a_side.send_to(&bb[..n], a_peer).await; } }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
}

async fn sockets() -> (Arc<UdpSocket>, Arc<UdpSocket>, Arc<UdpSocket>, Arc<UdpSocket>) {
    let b = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
    (b().await, b().await, b().await, b().await)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_over_real_sockets_with_15_percent_loss_is_byte_exact() {
    // tx <-> relay.a ... relay.b <-> rx
    let (tx_s, rx_s, ra, rb) = sockets().await;
    let data = random_data(3 << 20, 99);
    let t0 = Instant::now();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay_h = tokio::spawn(relay(ra.clone(), rb.clone(), tx_s.local_addr().unwrap(), rx_s.local_addr().unwrap(), 0.15, 5, done.clone()));
    let tx = BulkSender::new(11, data.clone(), Params::default());
    let rx = BulkReceiver::new();
    let (d1, d2) = (done.clone(), done.clone());
    let n = tx.progress().1;
    let got = Arc::new(std::sync::Mutex::new(vec![None::<Vec<u8>>; n]));
    let g2 = got.clone();
    let th = tokio::spawn(drive(tx, tx_s, ra.local_addr().unwrap(), t0, d1, |_, _| {}));
    let rh = tokio::spawn(drive(rx, rx_s, rb.local_addr().unwrap(), t0, d2, move |r, _| {
        for (c, d) in r.pop_chunks() {
            g2.lock().unwrap()[c as usize] = Some(d);
        }
    }));
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if got.lock().unwrap().iter().all(|c| c.is_some()) || Instant::now() > end {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // let the final acks flow so the sender finishes too
    tokio::time::sleep(Duration::from_millis(300)).await;
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let (tx, rx) = (th.await.unwrap(), rh.await.unwrap());
    relay_h.await.unwrap();
    let out: Vec<u8> = got.lock().unwrap().iter().flat_map(|c| c.clone().expect("every chunk")).collect();
    assert!(out == data, "not byte exact");
    assert!(rx.is_complete(), "root hash not verified");
    println!("real sockets: {:.1} s, sent {} packets, lost {}, fec {:.2}", t0.elapsed().as_secs_f64(), tx.stats.packets_sent, tx.stats.lost, tx.stats.fec_ratio);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_frames_over_real_sockets_arrive_inside_the_deadline() {
    let (tx_s, rx_s, ra, rb) = sockets().await;
    let t0 = Instant::now();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay_h = tokio::spawn(relay(ra.clone(), rb.clone(), tx_s.local_addr().unwrap(), rx_s.local_addr().unwrap(), 0.03, 6, done.clone()));
    let cfg = LiveConfig { deadline_ms: 150, fec_ratio: 0.1, ..Default::default() };
    let tx = LiveSender::new(cfg.clone());
    let rx = LiveReceiver::new(cfg);
    let mut n = 0u32;
    let mut next = 0.2;
    let events = Arc::new(std::sync::Mutex::new(Vec::<LiveEvent>::new()));
    let e2 = events.clone();
    let th = tokio::spawn(drive(tx, tx_s, ra.local_addr().unwrap(), t0, done.clone(), move |s, now| {
        while now >= next && next < 3.0 {
            let data = vec![(n % 251) as u8; 20_000];
            s.send_frame(now, &data, n.is_multiple_of(60));
            n += 1;
            next += 1.0 / 30.0;
        }
    }));
    let rh = tokio::spawn(drive(rx, rx_s, rb.local_addr().unwrap(), t0, done.clone(), move |r, _| e2.lock().unwrap().extend(r.pop_events())));
    tokio::time::sleep(Duration::from_secs(4)).await;
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = th.await.unwrap();
    let rx = rh.await.unwrap();
    relay_h.await.unwrap();
    let ev = events.lock().unwrap();
    let frames = ev.iter().filter(|e| matches!(e, LiveEvent::Frame { .. })).count();
    println!("real sockets live: {frames} frames, stats {:?}", rx.stats);
    assert!(frames >= 70, "{frames} of about 85 frames");
    for e in ev.iter() {
        if let LiveEvent::Frame { latency_ms, data, .. } = e {
            assert!(*latency_ms < 150.5 && data.len() == 20_000);
        }
    }
}
