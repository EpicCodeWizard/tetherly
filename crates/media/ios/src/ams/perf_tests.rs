//! Hot-path timing. Opt-in because wall-clock assertions are only meaningful
//! on an idle machine with an optimized build:
//! `cargo test --release perf_ -- --ignored --nocapture`

use super::client::{AmsChar, AmsHub, Characteristics, HubConfig};
use super::fake::FakeTransport;
use super::latency::Metric;
use std::sync::Arc;
use std::time::Instant;

#[test]
#[ignore = "timing; run with --release on an idle machine"]
fn perf_hot_path_p99_under_1ms() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let epoch = hub.begin_connection();
    hub.attach(
        Arc::new(FakeTransport::new(Characteristics::all())),
        None,
        epoch,
    )
    .unwrap();
    let _deltas = hub.subscribe_deltas();
    hub.add_waker(|| {});
    hub.latency().reset(Metric::RxToPublished);
    for i in 0..20_000u32 {
        let v = format!("Title number {i}");
        let mut p = vec![2, 2, 0];
        p.extend_from_slice(v.as_bytes());
        hub.on_notify(AmsChar::EntityUpdate, &p, Instant::now());
        let pi = format!("1,1.0,{}.5", i % 300);
        let mut p = vec![0, 1, 0];
        p.extend_from_slice(pi.as_bytes());
        hub.on_notify(AmsChar::EntityUpdate, &p, Instant::now());
    }
    println!("{}", hub.latency().format_report());
    let r = hub.latency().report();
    let published = r.iter().find(|m| m.name == "rx_to_published").unwrap();
    assert!(published.p99_us < 1000, "p99 {} us", published.p99_us);
}
