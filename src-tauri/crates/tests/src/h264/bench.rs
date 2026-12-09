//! Nanoseconds per access unit for the parser on the test streams (was the h264-params `bench`
//! example). Run: `cargo test -p tetherly-tests --features h264 --release --test h264_bench -- --ignored --nocapture`.

use super::common::{self, Unit};
use h264_config::Parser;
use std::time::Instant;

/// Best of `rounds` runs per stream and input mode (the old default was 5), one line at a time to `out`.
pub fn run(rounds: usize, out: &mut dyn FnMut(&str)) {
    for (name, units) in common::all_streams() {
        let annexb: Vec<Unit> = units
            .iter()
            .map(|u| match u {
                Unit::Params(p) => Unit::Params(p.clone()),
                Unit::Picture(a) => Unit::Picture(a.clone()),
                Unit::PictureAvcc(s) => Unit::Picture(common::avcc_to_annexb(s).unwrap()),
            })
            .collect();
        let starts: Vec<Vec<u32>> = annexb
            .iter()
            .map(|u| match u {
                Unit::Picture(a) => (0..a.len().saturating_sub(2)).filter(|&i| a[i] == 0 && a[i + 1] == 0 && a[i + 2] == 1).map(|i| i as u32).collect(),
                _ => Vec::new(),
            })
            .collect();
        let pics = annexb.iter().filter(|u| matches!(u, Unit::Picture(_))).count();
        let bytes: usize = annexb.iter().map(|u| if let Unit::Picture(a) = u { a.len() } else { 0 }).sum();
        let run = |mode: u8| -> (f64, f64) {
            let mut best = f64::MAX;
            let mut worst_au = 0u128;
            let mut work: Vec<Vec<u8>> = units.iter().map(|u| if let Unit::PictureAvcc(s) = u { s.clone() } else { Vec::new() }).collect();
            for _ in 0..rounds {
                let mut p = Parser::new();
                let mut total = 0u128;
                for (k, u) in annexb.iter().enumerate() {
                    match u {
                        Unit::Params(b) => {
                            let _ = p.put_params(b);
                        }
                        Unit::Picture(a) => {
                            if mode == 2 {
                                // restore the AVCC lengths outside the timed region
                                if let Unit::PictureAvcc(s) = &units[k] {
                                    work[k].copy_from_slice(s);
                                }
                            }
                            let t = Instant::now();
                            let ok = match mode {
                                0 => p.parse_annexb(a).map(|x| x.is_some()),
                                1 => p.parse_annexb_with_starts(a, &starts[k]).map(|x| x.is_some()),
                                _ => p.parse_avcc(&mut work[k]).map(|x| x.is_some()),
                            };
                            let dt = t.elapsed().as_nanos();
                            assert!(ok.unwrap_or(false), "parse failed");
                            total += dt;
                            worst_au = worst_au.max(dt);
                        }
                        Unit::PictureAvcc(_) => unreachable!(),
                    }
                }
                best = best.min(total as f64 / pics as f64);
            }
            (best, worst_au as f64)
        };
        out(&format!("{name}: {pics} access units, {:.1} KB average", bytes as f64 / pics as f64 / 1024.0));
        let (a, aw) = run(0);
        out(&format!("  annex-b, start-code scan:     {:>7.0} ns/AU (worst AU {:.0} ns)", a, aw));
        let (b, bw) = run(1);
        out(&format!("  annex-b, NAL offsets given:   {:>7.0} ns/AU (worst AU {:.0} ns)", b, bw));
        if units.iter().any(|u| matches!(u, Unit::PictureAvcc(_))) {
            let (c, cw) = run(2);
            out(&format!("  avcc, rewritten in place:     {:>7.0} ns/AU (worst AU {:.0} ns)", c, cw));
        }
    }
}
