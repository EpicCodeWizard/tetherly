//! Bulk transfers over the simulator: byte-exact under loss, goodput against the model's prediction.

use linkxfer::bulk::{BulkReceiver, BulkSender, Params};
use linkxfer::measured::{from_measured, Ext, Measured};
use linkxfer::model::{evaluate, Class, Rtt, Spec};
use linkxfer::sim::{random_data, run_pair, Sim, SimCfg};
use linkxfer::sweep::SweepFit;

struct Out {
    ok: bool,
    secs: f64,
    mbps: f64,
    sent_pkts: u64,
    stats: linkxfer::bulk::Stats,
}

fn run(cfg: SimCfg, size: usize, params: Params, limit: f64) -> Out {
    let data = random_data(size, 42);
    let mut sim = Sim::new(cfg);
    let mut tx = BulkSender::new(7, data.clone(), params);
    let mut rx = BulkReceiver::new();
    let mut got: Vec<Option<Vec<u8>>> = vec![None; tx.progress().1];
    let t = run_pair(&mut sim, &mut tx, &mut rx, limit, |a, b| a.is_complete() && b.is_complete(), |_, _, b| {
        for (c, d) in b.pop_chunks() {
            got[c as usize] = Some(d);
        }
    });
    let mut out = Vec::new();
    let mut ok = rx.is_complete() && tx.is_complete();
    for g in &got {
        match g {
            Some(d) => out.extend_from_slice(d),
            None => ok = false,
        }
    }
    ok &= out == data;
    Out { ok, secs: t, mbps: size as f64 * 8.0 / t / 1e6, sent_pkts: sim.fwd_packets, stats: tx.stats.clone() }
}

#[test]
fn clean_path_reaches_most_of_the_capacity() {
    let o = run(SimCfg { rate_mbps: 50.0, delay_ms: 10.0, ..Default::default() }, 8 << 20, Params::default(), 60.0);
    println!("clean: {:.1} Mbit/s in {:.2} s, {:?}", o.mbps, o.secs, o.stats);
    assert!(o.ok);
    assert!(o.mbps > 30.0, "{}", o.mbps);
}

#[test]
fn byte_exact_under_random_loss_1_to_50_percent() {
    for (loss, min_mbps) in [(0.01, 20.0), (0.05, 18.0), (0.10, 16.0), (0.20, 12.0), (0.35, 7.0), (0.50, 4.0)] {
        let o = run(SimCfg { rate_mbps: 30.0, delay_ms: 8.0, loss, seed: 3, ..Default::default() }, 4 << 20, Params::default(), 120.0);
        println!("loss {loss}: {:.1} Mbit/s, {} pkts, fec {:.2}, lost {}", o.mbps, o.sent_pkts, o.stats.fec_ratio, o.stats.lost);
        assert!(o.ok, "loss {loss} not byte exact");
        assert!(o.mbps > min_mbps, "loss {loss}: {:.1} Mbit/s", o.mbps);
    }
}

#[test]
fn byte_exact_under_bursty_loss() {
    // mean burst 5 packets (p_bad->good 0.2), 10 % and 30 % average loss
    for (pgb, avg) in [(0.2 * 0.1 / 0.9, 0.10), (0.2 * 0.3 / 0.7, 0.30)] {
        let cfg = SimCfg { rate_mbps: 30.0, delay_ms: 8.0, ge: Some((pgb, 0.2, 1.0)), seed: 5, reorder: 0.02, ..Default::default() };
        let o = run(cfg, 4 << 20, Params::default(), 120.0);
        println!("bursty {avg}: {:.1} Mbit/s burst {:.1} fec {:.2}", o.mbps, o.stats.burst, o.stats.fec_ratio);
        assert!(o.ok, "bursty {avg} not byte exact");
        assert!(o.mbps > 3.0);
    }
}

#[test]
fn survives_a_blackout_and_acks_getting_lost() {
    let cfg = SimCfg { rate_mbps: 40.0, delay_ms: 6.0, loss: 0.02, ack_loss: 0.3, blackout: Some((0.4, 1.0)), seed: 9, ..Default::default() };
    let o = run(cfg, 6 << 20, Params::default(), 120.0);
    println!("blackout: {:.1} Mbit/s timeouts {}", o.mbps, o.stats.timeouts);
    assert!(o.ok);
    assert!(o.stats.lost > 20, "lost {}", o.stats.lost);
}

#[test]
fn does_not_self_induce_loss_below_the_knee() {
    // a policer at 20 Mbit/s over a 100 Mbit/s link: the sender must settle at the knee
    let cfg = SimCfg { rate_mbps: 100.0, knee_mbps: Some(20.0), delay_ms: 8.0, seed: 11, ..Default::default() };
    let params = Params { max_rate: 20.0e6 / 8.0 * 0.92, ..Default::default() };
    let o = run(cfg, 6 << 20, params, 120.0);
    println!("policer: {:.1} Mbit/s lost {} of {}", o.mbps, o.stats.lost, o.stats.packets_sent);
    assert!(o.ok);
    assert!((o.stats.lost as f64) < 0.05 * o.stats.packets_sent as f64, "lost {}", o.stats.lost);
    assert!(o.mbps > 12.0);
}

#[test]
fn goodput_approaches_the_models_prediction() {
    for (cap, loss) in [(40.0, 0.03), (40.0, 0.12), (80.0, 0.05)] {
        let cfg = SimCfg { rate_mbps: cap, delay_ms: 8.0, loss, seed: 21, ..Default::default() };
        let o = run(cfg, 12 << 20, Params::default(), 120.0);
        let m = Measured {
            reliable: false,
            mbps: Some(cap),
            loss: Some(loss),
            rtt_p50: Some(17.0),
            rtt_p99: Some(24.0),
            rtt_samples: 400,
            secs: 8.0,
            ext: Some(Ext {
                idle: Some(Rtt { n: 400, p50: 17.0, p99: 24.0, ..Default::default() }),
                fit: Some(SweepFit { knee_mbps: cap, censored: false, residual_loss: loss, burst: 1.0, n: 50000, ..Default::default() }),
                rounds: 3,
                probe_s: 8.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let p = from_measured(&m);
        let e = evaluate(&p, &Spec::default_for(Class::Bulk));
        println!("cap {cap} loss {loss}: sim {:.1} model {:.1} Mbit/s", o.mbps, e.mbps);
        assert!(o.ok);
        // the sim includes the startup ramp of a 12 MiB transfer; it must reach at least 55 % of the
        // steady-state prediction and never exceed it by more than the 10 % modelling slack
        assert!(o.mbps > 0.55 * e.mbps, "sim {:.1} model {:.1}", o.mbps, e.mbps);
        assert!(o.mbps < 1.10 * e.mbps, "sim {:.1} model {:.1}", o.mbps, e.mbps);
    }
}

#[test]
fn resume_after_a_path_switch_does_not_resend_finished_chunks() {
    let data = random_data(6 << 20, 77);
    let cfg = SimCfg { rate_mbps: 40.0, delay_ms: 6.0, loss: 0.03, seed: 13, ..Default::default() };
    let mut sim = Sim::new(cfg);
    let mut tx = BulkSender::new(5, data.clone(), Params::default());
    let mut rx = BulkReceiver::new();
    let mut got: Vec<Option<Vec<u8>>> = vec![None; tx.progress().1];
    let n = got.len();
    // run until about 40 % is done
    run_pair(&mut sim, &mut tx, &mut rx, 60.0, |_, b| b.progress().0 * 10 >= n * 4, |_, _, b| {
        for (c, d) in b.pop_chunks() {
            got[c as usize] = Some(d);
        }
    });
    let done_before = rx.progress().0;
    let sent_before = tx.stats.packets_sent;
    // the path changes: new link, same sender and receiver objects (sequence continuity)
    let cfg2 = SimCfg { rate_mbps: 60.0, delay_ms: 3.0, loss: 0.06, seed: 14, ..Default::default() };
    let mut sim2 = Sim::new(cfg2);
    sim2.now = sim.now;
    tx.path_changed(sim.now, f64::INFINITY);
    run_pair(&mut sim2, &mut tx, &mut rx, 120.0, |a, b| a.is_complete() && b.is_complete(), |_, _, b| {
        for (c, d) in b.pop_chunks() {
            got[c as usize] = Some(d);
        }
    });
    let mut out = Vec::new();
    for g in &got {
        out.extend_from_slice(g.as_ref().expect("chunk"));
    }
    assert!(tx.is_complete() && out == data);
    let after = tx.stats.packets_sent - sent_before;
    let total_syms = (data.len() as f64 / 1160.0).ceil();
    println!("resume: {done_before}/{n} done before, {after} packets after of {total_syms} total symbols");
    assert!((after as f64) < total_syms * 0.8, "resent too much: {after}");
}

#[test]
fn resume_in_a_new_connection_from_saved_receiver_state() {
    let data = random_data(3 << 20, 78);
    let mut sim = Sim::new(SimCfg { rate_mbps: 40.0, delay_ms: 6.0, loss: 0.02, seed: 15, ..Default::default() });
    let mut tx = BulkSender::new(6, data.clone(), Params::default());
    let mut rx = BulkReceiver::new();
    let mut got: Vec<Option<Vec<u8>>> = vec![None; tx.progress().1];
    let n = got.len();
    run_pair(&mut sim, &mut tx, &mut rx, 60.0, |_, b| b.progress().0 * 2 >= n, |_, _, b| {
        for (c, d) in b.pop_chunks() {
            got[c as usize] = Some(d);
        }
    });
    let saved = rx.export_state().unwrap();
    let have = rx.progress().0;
    // both ends restart (new process or reconnect); the sender is rebuilt from the file
    let mut sim2 = Sim::new(SimCfg { rate_mbps: 40.0, delay_ms: 6.0, loss: 0.02, seed: 16, ..Default::default() });
    let mut tx2 = BulkSender::new(6, data.clone(), Params::default());
    let mut rx2 = BulkReceiver::resume(saved);
    run_pair(&mut sim2, &mut tx2, &mut rx2, 120.0, |a, b| a.is_complete() && b.is_complete(), |_, _, b| {
        for (c, d) in b.pop_chunks() {
            got[c as usize] = Some(d);
        }
    });
    let mut out = Vec::new();
    for g in &got {
        out.extend_from_slice(g.as_ref().expect("chunk"));
    }
    assert!(out == data && tx2.is_complete());
    let total = (data.len() as f64 / 1160.0).ceil();
    println!("reconnect: had {have}/{n}; second sender sent {} of {total}", tx2.stats.packets_sent);
    assert!((tx2.stats.packets_sent as f64) < total * 0.75);
}
