//! Hashed yes/no features for each candidate: its shape, its neighbours and the message's vocabulary.

use crate::candidates::{Candidate, Kind};
use crate::lexicon;

pub const BUCKETS: u32 = 8192;

struct Word {
    s: usize,
    e: usize,
    h: u32,      // whole word
    stem: u32,   // first four letters, 0 if short: survives typos and endings
    letters: bool,
    class: u32, // bit set of word categories
    group: u32, // meaning group, 0 if none
}

fn fnv(it: impl Iterator<Item = char>) -> u32 {
    it.fold(2166136261, |h, c| (h ^ c as u32).wrapping_mul(16777619))
}

fn mix(tag: &str, v: u32) -> u16 {
    let mut h = fnv(tag.chars()) ^ v.wrapping_mul(0x9E37_79B1);
    h ^= h >> 16;
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    h ^= h >> 16;
    (h % BUCKETS) as u16
}

fn words(x: &[char]) -> Vec<Word> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < x.len() {
        let (s, c) = (i, x[i]);
        i += 1;
        if c.is_alphabetic() {
            while i < x.len() && (x[i].is_alphabetic() || x[i] == '\'' && x.get(i + 1).is_some_and(|c| c.is_alphabetic())) {
                i += 1;
            }
            let low = || x[s..i].iter().filter(|c| **c != '\'').map(|c| c.to_ascii_lowercase());
            let stem = if i - s > 4 { fnv(low().take(4)) } else { 0 };
            let class = lexicon::classes(&x[s..i].iter().flat_map(|c| c.to_lowercase()).collect::<String>());
            let h = fnv(low());
            out.push(Word { s, e: i, h, stem, letters: true, class, group: lexicon::cluster(h) });
        } else if c.is_ascii_digit() {
            while i < x.len() && x[i].is_ascii_digit() {
                i += 1;
            }
            out.push(Word { s, e: i, h: 7000 + (i - s).min(9) as u32, stem: 0, letters: false, class: 0, group: 0 });
        } else if matches!(c, '$' | '€' | '£' | '₹' | '#' | '@' | ':' | '%') {
            out.push(Word { s, e: i, h: c as u32, stem: 0, letters: false, class: lexicon::classes(c.encode_utf8(&mut [0; 4])), group: 0 });
        }
    }
    out
}

fn bucket(n: usize, cuts: &[usize]) -> u32 {
    cuts.iter().take_while(|c| n > **c).count() as u32
}

pub fn key(x: &[char], c: &Candidate) -> Vec<char> {
    x[c.start..c.end].iter().filter(|c| c.is_ascii_alphanumeric()).copied().collect()
}

/// The message's words, identical for all its candidates.
fn vocabulary(ws: &[Word], subject_end: usize) -> Vec<u16> {
    let mut shared: Vec<u16> = Vec::new();
    let mut seen = 0;
    for w in ws {
        if w.s < subject_end {
            shared.push(mix("s", w.h));
        }
        if w.letters && w.e - w.s > 2 && seen < 160 {
            let f = mix("d", w.h);
            if !shared.contains(&f) {
                shared.push(f);
                seen += 1;
            }
        }
    }
    shared.sort_unstable();
    shared.dedup();
    shared
}

pub fn shared_len(x: &[char], subject_end: usize) -> usize {
    vocabulary(&words(x), subject_end).len()
}

pub fn extract(x: &[char], subject_end: usize, cands: &[Candidate]) -> Vec<Vec<u16>> {
    if cands.is_empty() {
        return Vec::new();
    }
    let ws = words(x);
    let keys: Vec<Vec<char>> = cands.iter().map(|c| key(x, c)).collect();
    let with_digits = keys.iter().filter(|k| k.iter().any(|c| c.is_ascii_digit())).count();

    let shared = vocabulary(&ws, subject_end);
    // categories present anywhere, and in the title
    let mut general: Vec<u16> = Vec::new();
    let any = |r: &[Word]| r.iter().fold(0, |a, w| a | w.class);
    let (doc, title) = (any(&ws), any(&ws[..ws.partition_point(|w| w.s < subject_end)]));
    for c in 0..lexicon::COUNT as u32 {
        if doc >> c & 1 == 1 {
            general.push(mix("Cdoc", c));
        }
        if title >> c & 1 == 1 {
            general.push(mix("Ctitle", c));
        }
    }

    cands
        .iter()
        .enumerate()
        .map(|(rank, c)| {
            let k = &keys[rank];
            let mut f = general.clone();
            let kind = c.kind as u32;
            let raw = &x[c.start..c.end];
            let digits = k.iter().filter(|c| c.is_ascii_digit()).count();
            f.push(mix("kind", kind));
            f.push(mix("len", kind * 64 + k.len() as u32));
            f.push(mix(
                "shape",
                fnv(raw.iter().take(20).map(|c| match c {
                    'A'..='Z' => 'A',
                    'a'..='z' => 'a',
                    '0'..='9' => '9',
                    c => *c,
                })),
            ));
            if digits == k.len() {
                let num = |r: std::ops::Range<usize>| k[r].iter().fold(0u32, |a, c| a * 10 + c.to_digit(10).unwrap_or(0));
                if k[0] == '0' {
                    f.push(mix("zero", 1));
                }
                if k.len() == 4 {
                    if (1900..2100).contains(&num(0..4)) {
                        f.push(mix("year", 1));
                    }
                    if num(0..2) < 24 && num(2..4) < 60 {
                        f.push(mix("time", 1));
                    }
                }
                if k.iter().all(|c| *c == k[0]) {
                    f.push(mix("same", 1));
                }
                if k.len() == 6 && raw.len() == 8 {
                    let (a, b) = (num(0..2), num(2..4));
                    if (1..=12).contains(&a) && (1..=31).contains(&b) || (1..=31).contains(&a) && (1..=12).contains(&b) {
                        f.push(mix("date", 1));
                    }
                }
            } else if digits == 0 {
                let v = k.iter().filter(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u')).count();
                f.push(mix("vowels", kind * 16 + bucket(v * 100 / k.len(), &[12, 25, 40, 55])));
                f.push(mix("token", fnv(k.iter().map(|c| c.to_ascii_lowercase()))));
            }

            let ch = |i: isize| if i < 0 { '^' } else { x.get(i as usize).copied().unwrap_or('^') };
            let (s, e) = (c.start as isize, c.end as isize);
            f.push(mix("pc", ch(s - 1) as u32));
            f.push(mix("nc", ch(e) as u32));
            f.push(mix("pc2", fnv([ch(s - 2), ch(s - 1)].into_iter())));
            f.push(mix("nc2", fnv([ch(e), ch(e + 1)].into_iter())));

            let ls = x[..c.start].iter().rposition(|c| *c == '\n').map_or(0, |p| p + 1);
            let le = x[c.end..].iter().position(|c| *c == '\n').map_or(x.len(), |p| p + c.end);
            let first = ws.partition_point(|w| w.e <= c.start); // words before
            let after = ws.partition_point(|w| w.s < c.end); // words after
            let line_from = ws.partition_point(|w| w.s < ls);
            let line_to = ws.partition_point(|w| w.s < le);
            let (nl, nr) = (first - line_from, line_to - after);
            let cuts = [0, 1, 2, 4, 8, 16];
            f.push(mix("alone", kind * 2 + (nl + nr == 0) as u32));
            f.push(mix("line", bucket(nl, &cuts) * 8 + bucket(nr, &cuts)));

            let in_subject = c.start < subject_end;
            f.push(mix("insubj", in_subject as u32));
            let off = c.start - if in_subject { 0 } else { subject_end };
            f.push(mix("where", bucket(off, &[5, 40, 120, 300, 700, 1500])));
            f.push(mix("size", bucket(x.len(), &[60, 120, 250, 600, 1500, 4000])));
            let same: Vec<usize> = (0..cands.len()).filter(|i| keys[*i] == *k).collect();
            f.push(mix("repeat", same.len().min(4) as u32));
            if same.iter().any(|i| cands[*i].start < subject_end) && same.iter().any(|i| cands[*i].start >= subject_end) {
                f.push(mix("both", 1));
            }
            f.push(mix("rank", rank.min(6) as u32));
            f.push(mix("count", bucket(with_digits, &[1, 2, 3, 5, 9, 16])));
            let peers = (0..cands.len()).filter(|i| keys[*i] != *k && keys[*i].len() == k.len() && cands[*i].kind == c.kind).count();
            f.push(mix("peers", peers.min(5) as u32));

            let left = |i: usize| if i <= first { ws[first - i].h } else { 1 };
            let right = |i: usize| ws.get(after + i - 1).map_or(1, |w| w.h);
            for (i, (l, r)) in [("l1", "r1"), ("l2", "r2"), ("l3", "r3"), ("l4", "r4")].into_iter().enumerate() {
                f.push(mix(l, left(i + 1)));
                f.push(mix(r, right(i + 1)));
            }
            // distance to the nearest word of each category, and categories by line
            let near = |d: usize| bucket(d, &[0, 1, 2, 3, 5, 8, 13, 24]);
            let mut done = [0u32; 2];
            for d in 0..40 {
                for (side, w) in [(0, (d < first).then(|| &ws[first - 1 - d])), (1, ws.get(after + d))] {
                    let Some(w) = w else { continue };
                    let fresh = w.class & !done[side];
                    done[side] |= w.class;
                    for c in (0..lexicon::COUNT as u32).filter(|c| fresh >> c & 1 == 1) {
                        f.push(mix(["Cleft", "Cright"][side], c * 16 + near(d)));
                        if d < 8 {
                            f.push(mix("Cnear", c));
                        }
                    }
                }
            }
            // sentence or line the candidate sits in
            let stop = |i: usize| matches!(x[i], '\n' | '!' | '?') || x[i] == '.' && x.get(i + 1).is_none_or(|c| c.is_whitespace());
            let ss = (0..c.start).rev().find(|i| stop(*i)).map_or(0, |i| i + 1);
            let se = (c.end..x.len()).find(|i| stop(*i)).unwrap_or(x.len());
            let sent = any(&ws[ws.partition_point(|w| w.s < ss)..ws.partition_point(|w| w.s < se)]);
            let above = any(&ws[line_from.saturating_sub(16)..line_from]);
            for c in 0..lexicon::COUNT as u32 {
                if sent >> c & 1 == 1 {
                    f.push(mix("Csent", c));
                }
                if nl < 3 && above >> c & 1 == 1 {
                    f.push(mix("Cabove", c));
                }
            }
            for (side, r) in [("Gl", first.saturating_sub(12)..first), ("Gr", after..(after + 12).min(ws.len()))] {
                for i in r {
                    let g = ws[i].group;
                    if g != 0 {
                        let d = if i < first { first - i } else { i - after + 1 };
                        f.push(mix(side, g * 4 + bucket(d, &[1, 3, 6])));
                        f.push(mix("Gn", g));
                    }
                }
            }
            f.push(mix("l12", left(2).wrapping_mul(31) ^ left(1)));
            f.push(mix("r12", right(1).wrapping_mul(31) ^ right(2)));
            f.push(mix("lr", left(1).wrapping_mul(31) ^ right(1)));

            let bag = |f: &mut Vec<u16>, tag: &str, stem: &str, r: &[Word]| {
                for w in r {
                    f.push(mix(tag, w.h));
                    if w.stem != 0 && !stem.is_empty() {
                        f.push(mix(stem, w.stem));
                    }
                }
            };
            bag(&mut f, "bl", "sbl", &ws[first.saturating_sub(10)..first]);
            bag(&mut f, "br", "sbr", &ws[after..(after + 10).min(ws.len())]);
            bag(&mut f, "ll", "", &ws[line_from.max(first.saturating_sub(16))..first]);
            bag(&mut f, "lr_", "", &ws[after..line_to.min(after + 16)]);
            if nl < 3 && line_from > 0 {
                let ps = x[..ls - 1].iter().rposition(|c| *c == '\n').map_or(0, |p| p + 1);
                let from = ws.partition_point(|w| w.s < ps);
                bag(&mut f, "up", "sup", &ws[from.max(line_from.saturating_sub(16))..line_from]);
            }
            if nr < 3 {
                bag(&mut f, "dn", "", &ws[line_to..(line_to + 10).min(ws.len())]);
            }
            f.sort_unstable();
            f.dedup();
            // the message vocabulary goes last so that training can hide it as a block
            f.extend(&shared);
            f
        })
        .collect()
}

pub fn display(x: &[char], c: &Candidate) -> String {
    let raw = &x[c.start..c.end];
    match c.kind {
        Kind::Digits | Kind::Groups | Kind::Single => raw.iter().filter(|c| c.is_ascii_digit()).collect(),
        Kind::Prefixed => {
            // sites that print a fixed prefix fill it in for the user
            let s: String = raw.iter().collect();
            match s.split_once('-') {
                Some(("G" | "FB" | "IG", d)) => d.to_string(),
                _ => s,
            }
        }
        _ => raw.iter().collect(),
    }
}
