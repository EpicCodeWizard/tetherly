//! Annex B helpers: split an elementary stream into access units (tests, benchmarks, file
//! playback). Live streams already arrive one access unit at a time.

use crate::decode::Codec;

/// Offsets of every start code (the index of the first 0 of `00 00 01`) and of its payload.
fn nals(b: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            let s = if i > 0 && b[i - 1] == 0 { i - 1 } else { i };
            out.push((s, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

/// Starts a new access unit: an AUD, a parameter set / SEI after a picture, or the first slice
/// of a picture after a picture.
fn starts_au(codec: Codec, nal: &[u8], seen_vcl: bool) -> bool {
    if nal.is_empty() {
        return false;
    }
    match codec {
        Codec::H264 => {
            let t = nal[0] & 0x1f;
            match t {
                9 => true,
                6..=8 => seen_vcl,
                1 | 5 => seen_vcl && nal.len() > 1 && nal[1] & 0x80 != 0, // first_mb_in_slice == 0
                _ => false,
            }
        }
        Codec::Hevc => {
            let t = (nal[0] >> 1) & 0x3f;
            match t {
                35 => true,
                32..=34 | 39 => seen_vcl,
                0..=31 => seen_vcl && nal.len() > 2 && nal[2] & 0x80 != 0, // first_slice_segment_in_pic_flag
                _ => false,
            }
        }
    }
}

fn is_vcl(codec: Codec, nal: &[u8]) -> bool {
    match codec {
        Codec::H264 => matches!(nal.first().map(|b| b & 0x1f), Some(1..=5)),
        Codec::Hevc => nal.first().is_some_and(|b| (b >> 1) & 0x3f < 32),
    }
}

/// The access units of an Annex B stream, as slices of `b` (start codes included).
pub fn access_units(codec: Codec, b: &[u8]) -> Vec<&[u8]> {
    let n = nals(b);
    let mut out = Vec::new();
    let mut au_start = None;
    let mut seen_vcl = false;
    for (k, &(s, p)) in n.iter().enumerate() {
        let end = n.get(k + 1).map(|x| x.0).unwrap_or(b.len());
        let nal = &b[p..end];
        if starts_au(codec, nal, seen_vcl) {
            if let Some(a) = au_start {
                out.push(&b[a..s]);
            }
            au_start = Some(s);
            seen_vcl = false;
        } else if au_start.is_none() {
            au_start = Some(s);
        }
        seen_vcl |= is_vcl(codec, nal);
    }
    if let Some(a) = au_start {
        out.push(&b[a..]);
    }
    out
}
