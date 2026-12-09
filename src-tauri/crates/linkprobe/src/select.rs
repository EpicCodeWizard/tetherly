//! Choosing the link from what worked and what was measured: the route model.
//!
//! Usable: OK in at least one direction, peer to peer (a TURN relay never counts) and able to
//! carry traffic (ICMP only proves reachability).
//!
//! - 0 usable: NetworkUnavailable ("only Bluetooth and wired will work").
//! - 1 usable: that one, measured or not (its plan still says how to carry each class on it).
//! - More: every usable path becomes a [`linkxfer::model::PathModel`] and gets an expected utility
//!   per traffic class (live video, live audio, interactive, message, bulk), with the best recovery
//!   scheme for that class; the result is a [`LinkPlan`]. There are no cutoffs: a lossy or slow
//!   path loses on its expected value, and can still win a class where its numbers fit (a low
//!   rate class on a path whose tail is short, bulk on a fast path with random loss that FEC and
//!   selective repeat repair). The math is in `app/docs/setup-architecture.md`, "Route model and
//!   transport".
//!
//! `chosen` (the control link the profile stores and reconnects with) is the best Message path that
//! is reliable, else the best Message path; `media` is the live video path when it is not `chosen`.

use crate::engine::Metrics;
use crate::methods::{MethodId, METHODS};
use linkxfer::measured::{from_measured, Measured as XMeasured};
use linkxfer::model::{Class, PathModel, Rtt};
use linkxfer::plan::{build_plan, default_specs, LinkPlan, PathCandidate};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: MethodId,
    pub pc_out: bool,
    pub phone_out: bool,
    pub relay: bool,
    pub metrics: Option<Metrics>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionKind {
    /// Nothing worked: only Bluetooth and wired will work.
    NetworkUnavailable,
    /// Exactly one method worked.
    Single,
    /// Several worked; chosen by the route model.
    Scored,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub kind: SelectionKind,
    pub chosen: Option<MethodId>,
    /// The live video path when it differs from `chosen`.
    pub media: Option<MethodId>,
    /// Usable methods, best Message score first.
    pub ranking: Vec<MethodId>,
    /// The per-class plan (None only when nothing is usable).
    #[serde(default)]
    pub plan: Option<LinkPlan>,
}

pub fn usable(c: &Candidate) -> bool {
    (c.pc_out || c.phone_out) && !c.relay && c.id.info().is_some_and(|i| i.selectable)
}

/// Our own legacy blast through the phone's web view is paced at 200 frames/s of 1100 bytes.
fn legacy_pace_cap(id: &MethodId) -> Option<f64> {
    matches!(id.name.trim_start_matches("x-"), "webrtc" | "webrtcu").then_some(1.76)
}

fn unmeasured(reliable: bool) -> PathModel {
    let mut p = PathModel::new(reliable, if reliable { 20.0 } else { 8.0 }, Rtt { n: 0, p50: 12.0, p99: 60.0, ..Default::default() });
    p.measured = false;
    p.conf = 0.08;
    p
}

fn measured_of(c: &Candidate, m: &Metrics, rev: bool) -> XMeasured {
    let reliable = c.id.info().is_some_and(|i| i.reliable);
    XMeasured {
        reliable,
        mbps: m.mbps,
        loss: m.loss,
        rtt_p50: m.rtt_ms_p50,
        rtt_p99: m.rtt_ms_p99,
        jitter: m.jitter_ms,
        stall_ms: m.stall_ms,
        rtt_samples: m.rtt_samples.unwrap_or(100) as u32,
        secs: m.window_s.unwrap_or(5.0),
        pace_cap_mbps: legacy_pace_cap(&c.id),
        ext: if rev { m.ext_rev.clone() } else { m.ext.clone() },
    }
}

/// The model of a candidate: the phone to PC direction (live classes), and the conservative
/// both-directions model (message and bulk) when the other direction was measured too.
pub fn models_of(c: &Candidate) -> (PathModel, Option<PathModel>) {
    let reliable = c.id.info().is_some_and(|i| i.reliable);
    let Some(m) = c.metrics.as_ref().filter(|m| m.mbps.is_some() || m.rtt_ms_p50.is_some()) else {
        return (unmeasured(reliable), None);
    };
    let up = from_measured(&measured_of(c, m, false));
    let both = m.ext_rev.as_ref().map(|_| {
        let down = from_measured(&measured_of(c, m, true));
        let mut b = up.clone();
        b.cap_mbps = up.cap_mbps.min(down.cap_mbps);
        b.capped |= down.capped;
        b.conf = up.conf.min(down.conf);
        b.loss = up.loss.max(down.loss);
        b.gap_ms = up.gap_ms.max(down.gap_ms);
        b
    });
    (up, both)
}

pub fn path_candidates(cands: &[Candidate]) -> Vec<PathCandidate> {
    cands
        .iter()
        .filter(|c| usable(c))
        .map(|c| {
            let (model, bulk_model) = models_of(c);
            PathCandidate { key: c.id.to_string(), model, bulk_model, group: "radio".into() }
        })
        .collect()
}

fn find<'a>(cands: &'a [Candidate], key: &str) -> Option<&'a MethodId> {
    cands.iter().find(|c| c.id.to_string() == key).map(|c| &c.id)
}

/// The plan for these candidates. `incumbent` (a stored plan) is kept per class unless a challenger
/// beats it by the switch margin.
pub fn plan_for(cands: &[Candidate], incumbent: Option<&LinkPlan>, budget_s: f64) -> LinkPlan {
    build_plan(&path_candidates(cands), &default_specs(), incumbent, budget_s)
}

pub fn select(cands: &[Candidate]) -> Selection {
    select_with(cands, None, 0.0)
}

pub fn select_with(cands: &[Candidate], incumbent: Option<&LinkPlan>, budget_s: f64) -> Selection {
    let u: Vec<&Candidate> = cands.iter().filter(|c| usable(c)).collect();
    if u.is_empty() {
        return Selection { kind: SelectionKind::NetworkUnavailable, chosen: None, media: None, ranking: vec![], plan: None };
    }
    let plan = plan_for(cands, incumbent, budget_s);
    let msg = plan.pick(Class::Message);
    let mut order: Vec<String> = msg.map(|p| std::iter::once(p.primary.clone()).chain(p.alternates.iter().map(|a| a.key.clone())).collect()).unwrap_or_default();
    // alternates are capped at three: append the rest in registry order
    for c in &u {
        let k = c.id.to_string();
        if !order.contains(&k) {
            order.push(k);
        }
    }
    let ranking: Vec<MethodId> = order.iter().filter_map(|k| find(cands, k).cloned()).collect();
    let reliable = |id: &MethodId| id.info().is_some_and(|i| i.reliable);
    let chosen = ranking.iter().find(|id| reliable(id)).or(ranking.first()).cloned();
    let video = plan.pick(Class::LiveVideo).and_then(|p| find(cands, &p.primary)).cloned();
    let media = video.filter(|v| Some(v) != chosen.as_ref());
    let kind = if u.len() == 1 { SelectionKind::Single } else { SelectionKind::Scored };
    Selection { kind, chosen, media, ranking, plan: Some(plan) }
}

#[allow(dead_code)]
fn registry_order(id: &MethodId) -> usize {
    METHODS.iter().position(|m| m.set == id.set && m.name == id.name).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::Set;

    fn c(set: Set, n: &str, mbps: f64, loss: f64, p99: f64) -> Candidate {
        Candidate {
            id: MethodId::new(set, n),
            pc_out: true,
            phone_out: false,
            relay: false,
            metrics: Some(Metrics { mbps: Some(mbps), loss: Some(loss), rtt_ms_p50: Some(p99 / 3.0), rtt_ms_p99: Some(p99), jitter_ms: Some(1.0), ..Default::default() }),
        }
    }

    #[test]
    fn nothing_worked() {
        let mut x = c(Set::Same, "tcp", 1.0, 0.0, 1.0);
        x.pc_out = false;
        let mut r = c(Set::Same, "webrtc", 1.0, 0.0, 1.0);
        r.relay = true;
        let i = c(Set::Same, "icmp", 0.0, 0.0, 1.0);
        let s = select(&[x, r, i]);
        assert_eq!(s.kind, SelectionKind::NetworkUnavailable);
        assert!(s.chosen.is_none() && s.plan.is_none());
    }

    #[test]
    fn one_usable_is_used_through_the_model() {
        let s = select(&[c(Set::Same, "udp6", 5.0, 0.2, 9.0)]);
        assert_eq!(s.kind, SelectionKind::Single);
        assert_eq!(s.chosen.as_ref().unwrap().name, "udp6");
        let plan = s.plan.unwrap();
        assert_eq!(plan.picks.len(), 5);
        assert!(plan.picks.iter().all(|p| p.primary == "same:udp6"));
        // the 50 Mbit/s camera is carried at a reduced bitrate, not refused
        let v = plan.pick(Class::LiveVideo).unwrap();
        assert!(v.recovery.bitrate_mbps > 0.0 && v.recovery.bitrate_mbps < 10.0);
        // an unmeasured single method works too
        let mut un = c(Set::Same, "tcp", 0.0, 0.0, 0.0);
        un.metrics = None;
        let s = select(&[un]);
        assert_eq!(s.kind, SelectionKind::Single);
        assert!(s.plan.unwrap().picks.iter().all(|p| p.confidence < 0.2));
    }

    #[test]
    fn measured_beats_unmeasured_and_loss_is_priced_not_banned() {
        let mut un = c(Set::Same, "tcp", 0.0, 0.0, 0.0);
        un.metrics = None;
        let lossy_fast = c(Set::Diff, "tcp-host", 900.0, 0.02, 3.0);
        let clean_slow = c(Set::Diff, "tcp-ipv6", 20.0, 0.0, 40.0);
        let s = select(&[un, lossy_fast, clean_slow]);
        let r: Vec<&str> = s.ranking.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(r.last().copied(), Some("tcp"), "unmeasured last: {r:?}");
        // a fast path with 2 % loss is not rejected for the loss: a datagram path would win bulk
        let bulk = s.plan.as_ref().unwrap().pick(Class::Bulk).unwrap();
        assert!(bulk.primary.ends_with("tcp-host") || bulk.primary.ends_with("tcp-ipv6"), "{bulk:?}");
    }

    #[test]
    fn hysteresis_keeps_the_incumbent_on_a_near_tie() {
        let a = c(Set::Same, "tcp", 90.0, 0.0, 30.0);
        let b = c(Set::Same, "tls", 92.0, 0.0, 30.0);
        let first = select(&[a.clone(), b.clone()]);
        let winner = first.plan.as_ref().unwrap().pick(Class::Bulk).unwrap().primary.clone();
        // the other one gets slightly better: the incumbent stays
        let (a2, b2) = if winner.ends_with(":tcp") { (a, c(Set::Same, "tls", 94.0, 0.0, 30.0)) } else { (c(Set::Same, "tcp", 94.0, 0.0, 30.0), b) };
        let again = select_with(&[a2, b2], first.plan.as_ref(), 0.0);
        assert_eq!(again.plan.unwrap().pick(Class::Bulk).unwrap().primary, winner);
    }
}
