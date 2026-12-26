//! Word pieces for the language model. Possible codes and other numbers become shape markers, so the
//! model judges the sentence around a number and never its digits.

use crate::candidates::Candidate;

static VOCAB: &[u8] = include_bytes!("vocab.bin");

const LINE: u16 = 1;
const CAND: u16 = 11; // + kind * 8 + length
const NUMBER: u16 = 91; // + digits
const UNK: u16 = 100;
const CLS: u16 = 101;
const SEP: u16 = 102;
pub const MAX_TOKENS: usize = 160;

fn u32_at(i: usize) -> usize {
    u32::from_le_bytes([VOCAB[i], VOCAB[i + 1], VOCAB[i + 2], VOCAB[i + 3]]) as usize
}

fn lookup(w: &[u8]) -> Option<u16> {
    let n = u32_at(0);
    let ids = 4 + 4 * (n + 1);
    let text = &VOCAB[ids + 2 * n..];
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let e = &text[u32_at(4 + 4 * mid)..u32_at(8 + 4 * mid)];
        match e.cmp(w) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(u16::from_le_bytes([VOCAB[ids + 2 * mid], VOCAB[ids + 2 * mid + 1]])),
        }
    }
    None
}

/// Longest-match-first pieces of one lowercase word.
fn pieces(w: &str, out: &mut Vec<u16>) {
    let start = out.len();
    let mut rest = w;
    let mut buf = String::with_capacity(w.len() + 2);
    while !rest.is_empty() {
        let mut end = rest.len();
        let hit = loop {
            buf.clear();
            if rest.len() < w.len() {
                buf.push_str("##");
            }
            buf.push_str(&rest[..end]);
            if let Some(id) = lookup(buf.as_bytes()) {
                break Some(id);
            }
            end -= 1;
            while end > 0 && !rest.is_char_boundary(end) {
                end -= 1;
            }
            if end == 0 {
                break None;
            }
        };
        match hit {
            Some(id) if out.len() - start < 6 => out.push(id),
            _ => {
                out.truncate(start);
                out.push(UNK);
                return;
            }
        }
        rest = &rest[end..];
    }
}

pub struct Tokens {
    pub ids: Vec<u16>,
    /// Token index of each candidate; None if it was cut from a very long message.
    pub at: Vec<Option<usize>>,
}

pub fn encode(x: &[char], subject_end: usize, cands: &[Candidate], links: &[(usize, usize)]) -> Tokens {
    let mut ids = vec![CLS];
    let mut at = vec![0; cands.len()];
    let (mut i, mut c, mut l) = (0, 0, 0);
    let mut word = String::new();
    while i < x.len() {
        while l < links.len() && links[l].1 <= i {
            l += 1;
        }
        if c < cands.len() && cands[c].start <= i {
            let n = x[cands[c].start..cands[c].end].iter().filter(|c| c.is_ascii_alphanumeric()).count();
            at[c] = ids.len();
            ids.push(CAND + cands[c].kind as u16 * 8 + n.clamp(4, 11) as u16 - 4);
            i = cands[c].end;
            c += 1;
            continue;
        }
        if l < links.len() && links[l].0 <= i {
            pieces("link", &mut ids);
            i = links[l].1;
            continue;
        }
        // stop at the next candidate or link, whichever word it cuts into
        let limit = cands.get(c).map_or(x.len(), |c| c.start).min(links.get(l).map_or(x.len(), |l| l.0));
        let ch = x[i];
        if ch == '\n' {
            ids.push(if i + 1 == subject_end { SEP } else { LINE });
            i += 1;
        } else if ch.is_ascii_digit() {
            let s = i;
            while i < limit && x[i].is_ascii_digit() {
                i += 1;
            }
            ids.push(NUMBER + (i - s).min(8) as u16);
        } else if ch.is_alphabetic() {
            word.clear();
            while i < limit && x[i].is_alphabetic() && word.len() < 40 {
                word.extend(x[i].to_lowercase());
                i += 1;
            }
            pieces(&word, &mut ids);
        } else {
            i += 1;
            if !ch.is_whitespace() {
                let mut b = [0; 4];
                ids.extend(lookup(ch.encode_utf8(&mut b).as_bytes()));
            }
        }
    }
    ids.push(SEP);
    if ids.len() <= MAX_TOKENS {
        return Tokens { ids, at: at.into_iter().map(Some).collect() };
    }
    // long message: keep its opening and the surroundings of every candidate
    let mut keep = Vec::new();
    for w in [40, 28, 20, 12, 8, 5] {
        keep = vec![false; ids.len()];
        keep[..24].fill(true);
        for &p in &at {
            let to = (p + w * 2 / 3 + 1).min(ids.len());
            keep[p.saturating_sub(w)..to].fill(true);
        }
        if keep.iter().filter(|k| **k).count() <= MAX_TOKENS {
            break;
        }
    }
    let mut map = vec![None; ids.len()];
    let mut short = Vec::with_capacity(MAX_TOKENS);
    for (i, id) in ids.iter().enumerate() {
        if keep[i] && short.len() < MAX_TOKENS {
            map[i] = Some(short.len());
            short.push(*id);
        }
    }
    Tokens { ids: short, at: at.into_iter().map(|p| map[p]).collect() }
}
