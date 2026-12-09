//! Properties of the route model that make it a model and not a rule: it is continuous, monotone in
//! what should hurt, and it shrinks toward the prior when the measurement is thin.

use linkxfer::model::{evaluate, Class, PathModel, Rtt, Spec, CLASSES};
use linkxfer::plan::{build_plan, default_specs, PathCandidate};

fn udp(cap: f64, loss: f64, p50: f64, p99: f64) -> PathModel {
    let mut p = PathModel::new(false, cap, Rtt { n: 300, p50, p99, jitter: 1.0, ..Default::default() });
    p.loss = loss;
    p.conf = 0.9;
    p.matched = true;
    p
}

fn score(p: &PathModel, c: Class) -> f64 {
    evaluate(p, &Spec::default_for(c)).score
}

#[test]
fn more_loss_never_helps_any_class() {
    for c in CLASSES {
        let mut last = f64::INFINITY;
        for i in 0..=40 {
            let loss = i as f64 * 0.01;
            let s = score(&udp(80.0, loss, 8.0, 20.0), c);
            assert!(s <= last + 1e-9, "{c:?}: loss {loss} raised the score {last} -> {s}");
            last = s;
        }
    }
}

#[test]
fn the_score_moves_smoothly_with_capacity_loss_and_delay() {
    // no cliff: a 1 % step in an input moves a score by well under 0.03, everywhere on a grid
    for c in CLASSES {
        for &cap in &[1.0, 5.0, 20.0, 60.0, 150.0, 400.0] {
            for &loss in &[0.0, 0.01, 0.05, 0.2] {
                for &p99 in &[8.0, 30.0, 120.0] {
                    let a = score(&udp(cap, loss, p99 / 3.0, p99), c);
                    let b = score(&udp(cap * 1.01, loss * 1.01 + 1e-4, p99 / 3.0 * 1.01, p99 * 1.01), c);
                    assert!((a - b).abs() < 0.03, "{c:?} cap {cap} loss {loss} p99 {p99}: {a} vs {b}");
                }
            }
        }
    }
}

#[test]
fn a_slower_path_scores_lower_for_bulk_and_video_and_a_longer_tail_lower_for_live() {
    assert!(score(&udp(100.0, 0.0, 5.0, 10.0), Class::Bulk) > score(&udp(10.0, 0.0, 5.0, 10.0), Class::Bulk));
    assert!(score(&udp(100.0, 0.0, 5.0, 10.0), Class::LiveVideo) > score(&udp(3.0, 0.0, 5.0, 10.0), Class::LiveVideo));
    for c in [Class::LiveAudio, Class::Interactive, Class::Message] {
        assert!(score(&udp(100.0, 0.0, 5.0, 10.0), c) > score(&udp(100.0, 0.0, 5.0, 150.0), c), "{c:?}");
    }
}

#[test]
fn a_thin_measurement_is_shrunk_toward_the_prior() {
    let mut p = udp(100.0, 0.0, 5.0, 10.0);
    let e = evaluate(&p, &Spec::default_for(Class::LiveAudio));
    p.conf = 0.1;
    let thin = evaluate(&p, &Spec::default_for(Class::LiveAudio));
    assert!((e.raw - thin.raw).abs() < 1e-12);
    assert!((thin.score - 0.30).abs() < (e.score - 0.30).abs());
}

#[test]
fn a_1_5_mbit_path_is_degraded_for_video_not_rejected() {
    let p = udp(1.5, 0.0, 6.0, 12.0);
    let e = evaluate(&p, &Spec::default_for(Class::LiveVideo));
    assert!(e.score > 0.05 && e.recovery.bitrate_mbps > 0.5 && e.recovery.bitrate_mbps < 2.5, "{e:?}");
    assert!(e.quality < 0.2);
}

#[test]
fn extreme_inputs_do_not_panic_or_produce_nan() {
    for &(cap, loss) in &[(0.0, 0.0), (1e-9, 1.0), (1e6, 0.0), (10.0, 1.0), (10.0, 0.999)] {
        let mut p = udp(cap, 0.0, 1.0, 2.0);
        p.loss = loss;
        for c in CLASSES {
            let e = evaluate(&p, &Spec::default_for(c));
            assert!(e.score.is_finite() && (0.0..=1.0).contains(&e.score), "{c:?} cap {cap} loss {loss}: {}", e.score);
        }
    }
}

#[test]
fn hysteresis_holds_the_incumbent_through_noise() {
    let mk = |key: &str, cap: f64| PathCandidate { key: key.into(), model: udp(cap, 0.0, 5.0, 12.0), bulk_model: None, group: "wifi".into() };
    let first = build_plan(&[mk("a", 80.0), mk("b", 82.0)], &default_specs(), None, 0.0);
    let winner = first.pick(Class::Bulk).unwrap().primary.clone();
    let (a, b) = if winner == "a" { (80.0, 84.0) } else { (84.0, 82.0) };
    let again = build_plan(&[mk("a", a), mk("b", b)], &default_specs(), Some(&first), 0.0);
    assert_eq!(again.pick(Class::Bulk).unwrap().primary, winner);
    // a clearly better challenger still wins
    let (a, b) = if winner == "a" { (80.0, 200.0) } else { (200.0, 82.0) };
    let moved = build_plan(&[mk("a", a), mk("b", b)], &default_specs(), Some(&first), 0.0);
    assert_ne!(moved.pick(Class::Bulk).unwrap().primary, winner);
}
