//! Golden route-model scenarios (shared with the Swift tests through the same JSON file).

use linkxfer::measured::{from_measured, Measured};
use linkxfer::model::Class;
use linkxfer::plan::{build_plan, default_specs, render, LinkPlan, PathCandidate};
use serde_json::Value;

mod common;

fn plan_of(s: &Value) -> LinkPlan {
    let cands: Vec<PathCandidate> = s["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let m: Measured = serde_json::from_value(p["m"].clone()).unwrap();
            PathCandidate { key: p["key"].as_str().unwrap().into(), model: from_measured(&m), bulk_model: None, group: "wifi".into() }
        })
        .collect();
    build_plan(&cands, &default_specs(), None, 0.0)
}

fn golden() -> Option<Value> {
    let p = common::vectors_dir()?.join("linkplan/golden.json");
    Some(serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
}

#[test]
fn scenarios_pick_what_the_model_expects() {
    let Some(g) = golden() else { return };
    for s in g["scenarios"].as_array().unwrap() {
        let name = s["name"].as_str().unwrap();
        let plan = plan_of(s);
        println!("== {name}\n{}", render(&plan));
        for (class, want) in s["expect"].as_object().unwrap() {
            let c: Class = serde_json::from_value(Value::String(class.clone())).unwrap();
            let pick = plan.pick(c).unwrap();
            let want = want.as_str().unwrap();
            if want == "model" {
                // decided by the tail: the reason must cite the latency distribution it used
                assert!(pick.reason.contains("p99"), "{name} {class}: reason {}", pick.reason);
            } else {
                assert_eq!(pick.primary, want, "{name} {class}: {}", pick.reason);
            }
        }
        if let Some(r) = s.get("bulk_recovery") {
            let rec = &plan.pick(Class::Bulk).unwrap().recovery;
            assert_eq!(rec.mode, r["mode"].as_str().unwrap());
            assert_eq!(rec.nack, r["nack"].as_bool().unwrap());
            assert!(rec.fec_ratio >= r["fec_min"].as_f64().unwrap());
        }
        if let Some(r) = s.get("video_recovery") {
            let rec = &plan.pick(Class::LiveVideo).unwrap().recovery;
            assert_eq!(rec.mode, r["mode"].as_str().unwrap());
            assert!(rec.fec_ratio >= r["fec_min"].as_f64().unwrap(), "{rec:?}");
        }
    }
}

#[test]
fn a_1_5_mbit_path_never_carries_the_50_mbit_camera_when_a_fast_path_exists() {
    let Some(g) = golden() else { return };
    for s in g["scenarios"].as_array().unwrap().iter().take(2) {
        let plan = plan_of(s);
        let v = plan.pick(Class::LiveVideo).unwrap();
        assert!(!v.primary.contains("webrtc"), "{}", v.reason);
        assert!(v.recovery.bitrate_mbps > 20.0, "{:?}", v.recovery);
    }
}

#[test]
fn only_one_usable_path_is_used_through_the_model() {
    let Some(g) = golden() else { return };
    let s = &g["scenarios"][0];
    let m: Measured = serde_json::from_value(s["paths"][3]["m"].clone()).unwrap();
    let c = PathCandidate { key: "diff:webrtcu".into(), model: from_measured(&m), bulk_model: None, group: "wifi".into() };
    let plan = build_plan(&[c], &default_specs(), None, 0.0);
    assert!(plan.picks.iter().all(|p| p.primary == "diff:webrtcu"));
    // the camera is carried at a degraded bitrate, not refused
    assert!(plan.pick(Class::LiveVideo).unwrap().recovery.bitrate_mbps < 10.0);
}
