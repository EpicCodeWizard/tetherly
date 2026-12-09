//! Shared test vectors for the Swift twin (`ios-app/protocol/test-vectors/linkxfer/vectors.json`).
//! `LINKXFER_WRITE_VECTORS=1 cargo test -p linkxfer --test vectors` rewrites the file; otherwise the
//! test fails when the current output differs from the committed file (so the two languages cannot drift).

use linkxfer::bulk::{chunk_hash, root_of, BulkSender, Endpoint, Params};
use linkxfer::gf::{coeff, encode_repair, mul};
use linkxfer::live::{LiveConfig, LiveSender};
use linkxfer::measured::{from_measured, Measured};
use linkxfer::plan::{build_plan, default_specs, PathCandidate};
use linkxfer::wire::{self, Ack, Ctrl, LiveHdr, Offer, Packet, Sym, A_OFFER_SEEN, F_KEY, F_LIVE};
use serde_json::{json, Value};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn pattern(n: usize, mul_: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * mul_ + i / 7) % 251) as u8).collect()
}

fn build() -> Value {
    let mut muls = vec![];
    for (a, b) in [(2u8, 128u8), (0x57, 0x83), (255, 255), (1, 9), (0, 77), (29, 200)] {
        muls.push(json!([a, b, mul(a, b)]));
    }
    let coeffs: Vec<Value> = [(0u8, 0usize), (0, 7), (3, 2), (127, 127), (64, 100)].iter().map(|&(j, i)| json!([j, i, coeff(j, i)])).collect();
    let src: Vec<Vec<u8>> = (0..5).map(|i| pattern(8, 3 + i)).collect();
    let refs: Vec<&[u8]> = src.iter().map(|v| &v[..]).collect();
    let reps: Vec<String> = (0..4u8).map(|j| hex(&encode_repair(&refs, j))).collect();

    let wire_packets = vec![
        ("sym", Packet::Sym(Sym { flags: 0, xfer: 7, pn: 99, block: 3, k: 64, idx: 130, live: None, payload: vec![1, 2, 3] })),
        ("sym_live_key", Packet::Sym(Sym { flags: F_KEY | F_LIVE, xfer: 7, pn: 100, block: 4, k: 8, idx: 2, live: Some(LiveHdr { frame_len: 9000, ts_ms: 12345, deadline_ms: 60 }), payload: vec![9; 5] })),
        ("ack", Packet::Ack(Ack { flags: A_OFFER_SEEN, xfer: 7, largest: 99, delay_us: 1500, sack: vec![(90, 10), (80, 4)], done: vec![(0, 3)], bad: vec![5] })),
        ("offer", Packet::Offer(Offer { epoch: 2, xfer: 7, total_len: 1 << 33, chunk_bytes: 74224, sym_len: 1160, root: [7; 32] })),
        ("nack", Packet::Ctrl(Ctrl::Nack { stream: 1, frame: 2, need: 3 })),
        ("keyreq", Packet::Ctrl(Ctrl::KeyReq { stream: 1, frame: 2 })),
        ("rate", Packet::Ctrl(Ctrl::Rate { stream: 1, kbps: 40000, fec_permille: 150, loss_ppm: 12000 })),
        ("ping", Packet::Ctrl(Ctrl::Ping { stream: 1, ts: 5 })),
        ("pong", Packet::Ctrl(Ctrl::Pong { stream: 1, ts: 5, peer_ms: 77 })),
    ];
    let wire_v: Vec<Value> = wire_packets.iter().map(|(n, p)| json!({"name": n, "hex": hex(&wire::encode(p))})).collect();

    let hashes: Vec<Value> = [(0usize, 1usize), (10, 5), (3000, 11), (1024, 3), (1025, 3), (70000, 13), (74224, 7), (300000, 17)]
        .iter()
        .map(|&(n, m)| json!({"len": n, "mul": m, "hash16": hex(&chunk_hash(&pattern(n, m)))}))
        .collect();
    let root = root_of(&[chunk_hash(b"a"), chunk_hash(b"b")]);

    // a small bulk transfer: 500 bytes, 64 byte symbols, k = 4 (chunk = 240 bytes), 50 % repair
    let data = pattern(500, 13);
    let params = Params { sym_len: 64, k: 4, fec_ratio: 0.5, max_rate: f64::INFINITY, auto_fec: false };
    let mut tx = BulkSender::new(9, data.clone(), params);
    let offer = tx.poll_transmit(0.0).expect("offer");
    let ack = wire::encode(&Packet::Ack(Ack { flags: A_OFFER_SEEN, xfer: 9, largest: 0, delay_us: 0, sack: vec![], done: vec![], bad: vec![] }));
    tx.on_datagram(0.001, &ack);
    let mut pkts = vec![];
    let mut t = 0.01;
    while let Some(p) = tx.poll_transmit(t) {
        pkts.push(hex(&p));
        t += 0.01;
        if pkts.len() > 64 {
            break;
        }
    }

    // a live frame: 100 bytes, 32 byte symbols, 25 % repair, no pacing spread
    let mut ls = LiveSender::new(LiveConfig { stream: 3, deadline_ms: 50, sym_len: 32, fec_ratio: 0.25, pace_span: 0.0, ..Default::default() });
    let frame = pattern(100, 17);
    ls.send_frame(1.0, &frame, true);
    let mut lp = vec![];
    while let Some(p) = ls.poll_transmit(1.0) {
        lp.push(hex(&p));
    }

    // the route model's output on the golden scenarios, for the Swift twin to match
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../ios-app/protocol/test-vectors/linkplan/golden.json")).unwrap()).unwrap();
    let mut plans = vec![];
    for sc in golden["scenarios"].as_array().unwrap() {
        let cands: Vec<PathCandidate> = sc["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                let m: Measured = serde_json::from_value(p["m"].clone()).unwrap();
                PathCandidate { key: p["key"].as_str().unwrap().into(), model: from_measured(&m), bulk_model: None, group: "wifi".into() }
            })
            .collect();
        let plan = build_plan(&cands, &default_specs(), None, 0.0);
        let picks: Vec<Value> = plan
            .picks
            .iter()
            .map(|p| {
                let r4 = |x: f64| (x * 1e4).round() / 1e4;
                json!({"class": p.class.name(), "primary": p.primary, "score": r4(p.score), "raw": r4(p.raw), "p_ok": r4(p.p_ok), "mbps": r4(p.mbps),
                       "fec": r4(p.recovery.fec_ratio), "copies": p.recovery.copies, "nack": p.recovery.nack, "bitrate": r4(p.recovery.bitrate_mbps), "mode": p.recovery.mode})
            })
            .collect();
        plans.push(json!({"name": sc["name"], "picks": picks, "multipath": plan.multipath.as_ref().map(|m| m.paths.iter().map(|p| p.key.clone()).collect::<Vec<_>>())}));
    }

    json!({
        "plans": plans,
        "note": "generated by crates/linkxfer/tests/vectors.rs; do not edit by hand",
        "gf": {"mul": muls, "coeff": coeffs, "repair": {"k": 5, "t": 8, "src": src.iter().map(|s| hex(s)).collect::<Vec<_>>(), "repair": reps}},
        "wire": wire_v,
        "hash": {"cases": hashes, "root_of_a_b": hex(&root)},
        "bulk": {"data": hex(&data), "sym_len": 64, "k": 4, "fec_ratio": 0.5, "xfer": 9, "offer": hex(&offer), "ack": hex(&ack), "packets": pkts},
        "live": {"stream": 3, "deadline_ms": 50, "sym_len": 32, "fec_ratio": 0.25, "now": 1.0, "frame": hex(&frame), "packets": lp}
    })
}

#[test]
fn vectors_match_the_committed_file() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../ios-app/protocol/test-vectors/linkxfer/vectors.json");
    let now = build();
    if std::env::var("LINKXFER_WRITE_VECTORS").is_ok() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
    }
    let have: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("run with LINKXFER_WRITE_VECTORS=1 once")).unwrap();
    assert_eq!(have, now, "vectors changed: rerun with LINKXFER_WRITE_VECTORS=1 and update the Swift side");
}
