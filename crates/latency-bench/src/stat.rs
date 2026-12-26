//! Cells, percentiles, the result file and the comparison of two result files.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// Raw samples kept per cell in the result file.
const KEEP: usize = 20_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cell {
    pub suite: String,
    pub name: String,
    /// `us`, `ms`, `MB/s`, `ops/s`, `count`, `pct`, `MB`
    pub unit: String,
    /// False for throughput: a larger number is better.
    pub lower_is_better: bool,
    pub n: usize,
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
    /// The p50 of each round (one process each), for the spread between cold processes.
    #[serde(default)]
    pub round_p50: Vec<f64>,
    #[serde(default)]
    pub samples: Vec<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Results {
    pub meta: BTreeMap<String, String>,
    pub cells: Vec<Cell>,
    /// What a suite could not measure, and why.
    #[serde(default)]
    pub notes: Vec<String>,
}

pub fn pct(sorted: &[f64], q: f64) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    sorted[((n as f64 * q).ceil() as usize).clamp(1, n) - 1]
}

fn cell(suite: &str, name: &str, unit: &str, lower: bool, mut v: Vec<f64>, round_p50: Vec<f64>) -> Cell {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let mean = if n == 0 { 0.0 } else { v.iter().sum::<f64>() / n as f64 };
    let mut c = Cell {
        suite: suite.into(),
        name: name.into(),
        unit: unit.into(),
        lower_is_better: lower,
        n,
        min: v.first().copied().unwrap_or(0.0),
        p50: pct(&v, 0.50),
        p95: pct(&v, 0.95),
        p99: pct(&v, 0.99),
        max: v.last().copied().unwrap_or(0.0),
        mean,
        round_p50,
        samples: Vec::new(),
    };
    // an even thinning keeps the shape of a large cell
    if n > KEEP {
        let step = n as f64 / KEEP as f64;
        c.samples = (0..KEEP).map(|i| v[(i as f64 * step) as usize]).collect();
    } else {
        c.samples = v;
    }
    c
}

/// Collects samples while the suites run. Order of first use is the order of the report.
#[derive(Default)]
pub struct Rec {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    order: Vec<(String, String)>,
    cells: BTreeMap<(String, String), (String, bool, Vec<f64>)>,
    notes: Vec<String>,
}

impl Rec {
    fn add(&self, suite: &str, name: &str, unit: &str, lower: bool, vals: impl IntoIterator<Item = f64>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let k = (suite.to_string(), name.to_string());
        if !g.cells.contains_key(&k) {
            g.order.push(k.clone());
            g.cells.insert(k.clone(), (unit.to_string(), lower, Vec::new()));
        }
        g.cells.get_mut(&k).unwrap().2.extend(vals);
    }

    /// One latency sample.
    pub fn us(&self, suite: &str, name: &str, d: Duration) {
        self.add(suite, name, "us", true, [d.as_secs_f64() * 1e6]);
    }

    pub fn us_all(&self, suite: &str, name: &str, v: &[u64]) {
        self.add(suite, name, "us", true, v.iter().map(|&x| x as f64));
    }

    pub fn ms(&self, suite: &str, name: &str, d: Duration) {
        self.add(suite, name, "ms", true, [d.as_secs_f64() * 1e3]);
    }

    /// A rate: larger is better.
    pub fn rate(&self, suite: &str, name: &str, unit: &str, v: f64) {
        self.add(suite, name, unit, false, [v]);
    }

    /// A plain number where smaller is better (a count of errors, CPU percent, megabytes).
    pub fn val(&self, suite: &str, name: &str, unit: &str, v: f64) {
        self.add(suite, name, unit, true, [v]);
    }

    pub fn note(&self, line: impl Into<String>) {
        let line = line.into();
        eprintln!("note: {line}");
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).notes.push(line);
    }

    pub fn finish(&self, meta: BTreeMap<String, String>) -> Results {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cells = g
            .order
            .iter()
            .map(|k| {
                let (unit, lower, v) = &g.cells[k];
                cell(&k.0, &k.1, unit, *lower, v.clone(), Vec::new())
            })
            .collect();
        Results { meta, cells, notes: g.notes.clone() }
    }
}

/// Several rounds (one process each) as one result: samples pooled, each round's p50 kept.
pub fn merge(rounds: Vec<Results>) -> Results {
    let mut order: Vec<(String, String)> = Vec::new();
    let mut all: BTreeMap<(String, String), (String, bool, Vec<f64>, Vec<f64>)> = BTreeMap::new();
    let mut out = Results::default();
    for (i, r) in rounds.into_iter().enumerate() {
        if i == 0 {
            out.meta = r.meta;
        }
        for n in r.notes {
            if !out.notes.contains(&n) {
                out.notes.push(n);
            }
        }
        for c in r.cells {
            let k = (c.suite.clone(), c.name.clone());
            let e = all.entry(k.clone()).or_insert_with(|| {
                order.push(k);
                (c.unit.clone(), c.lower_is_better, Vec::new(), Vec::new())
            });
            e.2.extend(c.samples);
            e.3.push(c.p50);
        }
    }
    out.cells = order
        .iter()
        .map(|k| {
            let (unit, lower, v, rp) = &all[k];
            cell(&k.0, &k.1, unit, *lower, v.clone(), rp.clone())
        })
        .collect();
    out
}

fn num(v: f64, unit: &str) -> String {
    match unit {
        "us" if v >= 10_000.0 => format!("{:.1} ms", v / 1000.0),
        "us" if v >= 1000.0 => format!("{:.2} ms", v / 1000.0),
        "us" => format!("{v:.0} us"),
        "ms" if v >= 1000.0 => format!("{:.2} s", v / 1000.0),
        "ms" => format!("{v:.1} ms"),
        "count" => format!("{v:.0}"),
        _ if v >= 100.0 => format!("{v:.0} {unit}"),
        _ => format!("{v:.2} {unit}"),
    }
}

pub fn table(r: &Results) -> String {
    let mut s = String::new();
    let mut suites: Vec<&str> = Vec::new();
    for c in &r.cells {
        if !suites.contains(&c.suite.as_str()) {
            suites.push(&c.suite);
        }
    }
    for suite in suites {
      s.push_str(&format!("\n## {suite}\n\n| Cell | n | p50 | p95 | p99 | max | rounds p50 |\n|---|---|---|---|---|---|---|\n"));
      for c in r.cells.iter().filter(|c| c.suite == suite) {
        let spread = if c.round_p50.len() > 1 {
            let lo = c.round_p50.iter().copied().fold(f64::MAX, f64::min);
            let hi = c.round_p50.iter().copied().fold(f64::MIN, f64::max);
            format!("{} to {}", num(lo, &c.unit), num(hi, &c.unit))
        } else {
            String::new()
        };
        let u = &c.unit;
        s.push_str(&format!("| {} | {} | {} | {} | {} | {} | {} |\n", c.name, c.n, num(c.p50, u), num(c.p95, u), num(c.p99, u), num(c.max, u), spread));
      }
    }
    if !r.notes.is_empty() {
        s.push_str("\n## Notes\n\n");
        for n in &r.notes {
            s.push_str(&format!("- {n}\n"));
        }
    }
    s
}

pub fn save(r: &Results, dir: &Path, label: &str) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    let json = dir.join(format!("{label}.json"));
    std::fs::write(&json, serde_json::to_vec_pretty(r).map_err(std::io::Error::other)?)?;
    let mut md = format!("# latency-bench: {label}\n\n");
    for (k, v) in &r.meta {
        md.push_str(&format!("- {k}: {v}\n"));
    }
    md.push_str(&table(r));
    std::fs::write(dir.join(format!("{label}.md")), md)?;
    Ok(json)
}

pub fn load(p: &Path) -> Result<Results, String> {
    let b = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
    serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", p.display()))
}

/// Prints every cell of both files side by side. Returns the cells that got worse by more than
/// `band` (a fraction) plus `floor` (in the cell's unit, for small noisy cells).
pub fn compare(base: &Results, new: &Results, band: f64, floor: f64) -> Vec<String> {
    let mut worse = Vec::new();
    println!("| Suite | Cell | base p50 | new p50 | change | base p99 | new p99 | change | verdict |");
    println!("|---|---|---|---|---|---|---|---|---|");
    for b in &base.cells {
        let Some(n) = new.cells.iter().find(|c| c.suite == b.suite && c.name == b.name) else {
            println!("| {} | {} | {} | missing | | | | | missing |", b.suite, b.name, num(b.p50, &b.unit));
            worse.push(format!("{} / {}: missing from the new run", b.suite, b.name));
            continue;
        };
        let ch = |x: f64, y: f64| if x == 0.0 { 0.0 } else { (y - x) / x * 100.0 };
        let bad = |x: f64, y: f64| if b.lower_is_better { y > x * (1.0 + band) + floor } else { y < x * (1.0 - band) - floor };
        let good = |x: f64, y: f64| if b.lower_is_better { y < x * (1.0 - band) - floor } else { y > x * (1.0 + band) + floor };
        // a rate has one number per run: its tail says nothing
        let tails = b.lower_is_better && b.n >= 20 && n.n >= 20;
        let verdict = if bad(b.p50, n.p50) || (tails && bad(b.p99, n.p99)) {
            worse.push(format!("{} / {}: p50 {} to {}, p99 {} to {}", b.suite, b.name, num(b.p50, &b.unit), num(n.p50, &n.unit), num(b.p99, &b.unit), num(n.p99, &n.unit)));
            "worse"
        } else if good(b.p50, n.p50) {
            "better"
        } else {
            "same"
        };
        println!(
            "| {} | {} | {} | {} | {:+.0}% | {} | {} | {:+.0}% | {} |",
            b.suite,
            b.name,
            num(b.p50, &b.unit),
            num(n.p50, &n.unit),
            ch(b.p50, n.p50),
            num(b.p99, &b.unit),
            num(n.p99, &n.unit),
            ch(b.p99, n.p99),
            verdict
        );
    }
    for n in &new.cells {
        if !base.cells.iter().any(|c| c.suite == n.suite && c.name == n.name) {
            println!("| {} | {} | | {} | | | {} | | new |", n.suite, n.name, num(n.p50, &n.unit), num(n.p99, &n.unit));
        }
    }
    worse
}
