//! The plan: a primary per traffic class, ranked alternates, the recovery scheme, and an optional
//! multipath stripe for bulk. Also the hysteresis rule used when a plan is rebuilt later.

use crate::model::{evaluate, Class, Eval, PathModel, Recovery, Spec, CLASSES};
use serde::{Deserialize, Serialize};

pub const PLAN_VERSION: u32 = 1;

#[derive(Clone, Debug)]
pub struct PathCandidate {
    /// "set:name", for example "diff:tcp-ipv6".
    pub key: String,
    /// Phone to PC direction: the live classes (the phone is the source) use it.
    pub model: PathModel,
    /// Both directions, conservative: Message and Bulk use it when set.
    pub bulk_model: Option<PathModel>,
    /// Paths in the same group share a bottleneck (the same Wi-Fi radio): their capacities do not add.
    pub group: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Alt {
    pub key: String,
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub class: Class,
    pub spec: Spec,
    pub primary: String,
    pub score: f64,
    pub raw: f64,
    pub p_ok: f64,
    pub mbps: f64,
    pub latency_ms: f64,
    pub confidence: f64,
    pub recovery: Recovery,
    pub reason: String,
    pub alternates: Vec<Alt>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stripe {
    pub key: String,
    /// Share of the chunks, 0..1.
    pub weight: f64,
    pub mbps: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Multipath {
    pub paths: Vec<Stripe>,
    /// Expected aggregate goodput, Mbit/s, and the gain over the best single path.
    pub expected_mbps: f64,
    pub gain: f64,
    /// Repair and control traffic go on this path (the better one).
    pub repair_on: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkPlan {
    pub version: u32,
    pub picks: Vec<Pick>,
    pub multipath: Option<Multipath>,
    /// Probe time behind this plan, s.
    pub budget_s: f64,
}

impl LinkPlan {
    pub fn pick(&self, c: Class) -> Option<&Pick> {
        self.picks.iter().find(|p| p.class == c)
    }
}

impl PathCandidate {
    pub fn model_for(&self, class: Class) -> &PathModel {
        match class {
            Class::Message | Class::Bulk => self.bulk_model.as_ref().unwrap_or(&self.model),
            _ => &self.model,
        }
    }
}

/// Margin a challenger must beat the incumbent by: a base noise floor plus the doubt about both.
pub fn switch_margin(conf_a: f64, conf_b: f64) -> f64 {
    0.03 + 0.12 * (1.0 - conf_a.min(conf_b))
}

pub fn default_specs() -> Vec<Spec> {
    CLASSES.iter().map(|c| Spec::default_for(*c)).collect()
}

/// Builds the plan. `incumbent` is the previous plan (or the path in use): a challenger replaces its
/// class pick only when it wins by [`switch_margin`].
pub fn build_plan(cands: &[PathCandidate], specs: &[Spec], incumbent: Option<&LinkPlan>, budget_s: f64) -> LinkPlan {
    let mut picks = Vec::new();
    for spec in specs {
        let mut ev: Vec<(&PathCandidate, Eval)> = cands.iter().map(|c| (c, evaluate(c.model_for(spec.class), spec))).collect();
        ev.sort_by(|a, b| b.1.score.total_cmp(&a.1.score).then_with(|| a.0.key.cmp(&b.0.key)));
        let Some(top) = ev.first() else { continue };
        let mut win = 0;
        if let Some(prev) = incumbent.and_then(|p| p.pick(spec.class)) {
            if let Some(i) = ev.iter().position(|(c, _)| c.key == prev.primary) {
                if i != 0 && ev[0].1.score - ev[i].1.score < switch_margin(ev[0].0.model_for(spec.class).conf, ev[i].0.model_for(spec.class).conf) {
                    win = i;
                }
            }
        }
        let (c, e) = (&ev[win].0, &ev[win].1);
        let _ = top;
        let mut reason = e.reason.clone();
        if let Some((rc, re)) = ev.iter().enumerate().find(|(i, _)| *i != win).map(|(_, x)| x) {
            reason.push_str(&format!("; next {} {:.2}", rc.key, re.score));
        }
        picks.push(Pick {
            class: spec.class,
            spec: spec.clone(),
            primary: c.key.clone(),
            score: e.score,
            raw: e.raw,
            p_ok: e.p_ok,
            mbps: e.mbps,
            latency_ms: e.latency_ms,
            confidence: c.model_for(spec.class).conf,
            recovery: e.recovery.clone(),
            reason,
            alternates: ev.iter().enumerate().filter(|(i, _)| *i != win).take(3).map(|(_, (c, e))| Alt { key: c.key.clone(), score: e.score }).collect(),
        });
    }
    let multipath = bulk_multipath(cands, specs.iter().find(|s| s.class == Class::Bulk));
    LinkPlan { version: PLAN_VERSION, picks, multipath, budget_s }
}

/// Stripe bulk over two paths when the aggregate beats the best single path after the cost of
/// reordering and a second connection. Paths sharing a bottleneck add only their uncorrelated part.
pub fn bulk_multipath(cands: &[PathCandidate], spec: Option<&Spec>) -> Option<Multipath> {
    let spec = spec?;
    let mut ev: Vec<(&PathCandidate, f64)> = cands.iter().map(|c| (c, evaluate(c.model_for(Class::Bulk), spec).mbps)).collect();
    ev.sort_by(|a, b| b.1.total_cmp(&a.1));
    let (a, ga) = *ev.first()?;
    let (b, gb) = *ev.iter().skip(1).find(|(c, _)| c.key != a.key)?;
    let rho = if a.group == b.group { 0.85 } else { 0.1 };
    let rtt_pen = (-(b.model_for(Class::Bulk).idle.p50 - a.model_for(Class::Bulk).idle.p50).abs() / 80.0).exp();
    let agg = (ga + (1.0 - rho) * gb * rtt_pen) * 0.92;
    if agg <= ga * 1.08 {
        return None;
    }
    // minRTT/BLEST-style weights: capacity discounted by how late its chunks arrive relative to the faster path
    let wa = ga;
    let wb = (1.0 - rho) * gb * rtt_pen;
    Some(Multipath {
        paths: vec![
            Stripe { key: a.key.clone(), weight: wa / (wa + wb), mbps: ga },
            Stripe { key: b.key.clone(), weight: wb / (wa + wb), mbps: wb },
        ],
        expected_mbps: agg,
        gain: agg / ga - 1.0,
        repair_on: a.key.clone(),
    })
}

/// A table for `--tool` output and logs.
pub fn render(plan: &LinkPlan) -> String {
    let mut s = String::new();
    s.push_str("class        path                   score  mbit/s  lat ms  conf  recovery\n");
    for p in &plan.picks {
        let r = &p.recovery;
        s.push_str(&format!(
            "{:<12} {:<22} {:>5.2} {:>7.1} {:>7.1} {:>5.2}  {} fec {:.0}% copies {} nack {} chunk {} KiB window {}\n",
            p.class.name(), p.primary, p.score, p.mbps, p.latency_ms, p.confidence, r.mode, r.fec_ratio * 100.0, r.copies,
            if r.nack { "on" } else { "off" }, r.chunk_kib, r.window
        ));
        s.push_str(&format!("             why: {}\n", p.reason));
        if !p.alternates.is_empty() {
            s.push_str(&format!(
                "             alt: {}\n",
                p.alternates.iter().map(|a| format!("{} {:.2}", a.key, a.score)).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    match &plan.multipath {
        Some(m) => s.push_str(&format!(
            "multipath bulk: {} expected {:.1} Mbit/s (+{:.0}%), repair on {}\n",
            m.paths.iter().map(|p| format!("{} {:.0}%", p.key, p.weight * 100.0)).collect::<Vec<_>>().join(" + "),
            m.expected_mbps, m.gain * 100.0, m.repair_on
        )),
        None => s.push_str("multipath bulk: no (the second path adds too little)\n"),
    }
    s.push_str(&format!("probe time {:.0} s\n", plan.budget_s));
    s
}
