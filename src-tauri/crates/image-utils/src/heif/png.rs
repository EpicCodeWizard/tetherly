//! RGB PNG from a bottom-up 32-bit CF_DIB, in parallel bands of rows. Each band is filtered
//! (cheapest of Sub, Up, Paeth per row) and coded as one Huffman-only deflate block with a
//! code built from its own histogram (no LZ77: filtered photos gain little from matches, and
//! this runs at memory speed). Bands are byte-aligned with an empty stored block (a sync
//! flush) and joined into one zlib stream with a combined Adler-32, like pigz.

use zlib_rs::adler32::{adler32, adler32_combine};

const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn crc(ty: &[u8; 4], data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(ty);
    h.update(data);
    h.finalize()
}

fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(ty);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc(ty, data).to_be_bytes());
}

#[inline(always)]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (a as i16, b as i16, c as i16);
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    let ab = if pb < pa { b } else { a };
    if pc < pa.min(pb) {
        c
    } else {
        ab
    }
}

/// `cur` (RGB) filtered over `prev` with PNG filter `f` (1 Sub, 2 Up, 4 Paeth).
fn filter_into(f: u8, cur: &[u8], prev: &[u8], out: &mut [u8]) {
    let n = cur.len();
    let k = n.min(3);
    match f {
        1 => {
            out[..k].copy_from_slice(&cur[..k]);
            for ((o, &x), &a) in out[k..].iter_mut().zip(&cur[k..]).zip(&cur[..n - k]) {
                *o = x.wrapping_sub(a);
            }
        }
        2 => {
            for ((o, &x), &b) in out.iter_mut().zip(cur).zip(prev) {
                *o = x.wrapping_sub(b);
            }
        }
        _ => {
            for i in 0..k {
                out[i] = cur[i].wrapping_sub(prev[i]);
            }
            let it = out[k..].iter_mut().zip(&cur[k..]).zip(&cur[..n - k]).zip(&prev[k..]).zip(&prev[..n - k]);
            for ((((o, &x), &a), &b), &c) in it {
                *o = x.wrapping_sub(paeth(a, b, c));
            }
        }
    }
}

fn cost(v: &[u8]) -> u64 {
    v.iter().map(|&b| (b as i8).unsigned_abs() as u64).sum()
}

/// RGB row `y` (top-down) of a bottom-up BGRA DIB's pixels.
fn rgb_row(px: &[u8], w: usize, h: usize, y: usize, out: &mut [u8]) {
    let s = &px[(h - 1 - y) * w * 4..(h - y) * w * 4];
    for (o, i) in out.chunks_exact_mut(3).zip(s.chunks_exact(4)) {
        o.copy_from_slice(&[i[2], i[1], i[0]]);
    }
}

/// Huffman code lengths (at most `limit` bits) for `freq`; every symbol with a nonzero count
/// gets a code, and there are always at least two codes.
fn code_lengths(freq: &[u64], limit: u8) -> Vec<u8> {
    let mut f: Vec<u64> = freq.to_vec();
    if f.iter().filter(|&&x| x > 0).count() < 2 {
        // a complete code needs two symbols
        for x in f.iter_mut().take(2) {
            *x = (*x).max(1);
        }
    }
    loop {
        let nodes: Vec<(u64, usize)> = f.iter().enumerate().filter(|(_, &x)| x > 0).map(|(i, &x)| (x, i)).collect();
        // parent links over leaves then internal nodes
        let leaves = nodes.len();
        let mut parent = vec![usize::MAX; 2 * leaves];
        let mut heap = std::collections::BinaryHeap::new();
        for (k, &(x, _)) in nodes.iter().enumerate() {
            heap.push(std::cmp::Reverse((x, k)));
        }
        let mut next = leaves;
        while heap.len() > 1 {
            let std::cmp::Reverse((a, i)) = heap.pop().unwrap();
            let std::cmp::Reverse((b, j)) = heap.pop().unwrap();
            parent[i] = next;
            parent[j] = next;
            heap.push(std::cmp::Reverse((a + b, next)));
            next += 1;
        }
        let mut len = vec![0u8; f.len()];
        let mut max = 0;
        for (k, &(_, sym)) in nodes.iter().enumerate() {
            let (mut d, mut p) = (0u8, parent[k]);
            while p != usize::MAX {
                d += 1;
                p = parent[p];
            }
            len[sym] = d;
            max = max.max(d);
        }
        if max <= limit {
            return len;
        }
        // too deep: flatten the counts and build again
        for x in f.iter_mut().filter(|x| **x > 0) {
            *x = (*x >> 1).max(1);
        }
    }
}

/// Canonical codes (RFC 1951 3.2.2), bit-reversed for LSB-first output.
fn codes(len: &[u8]) -> Vec<u16> {
    let mut count = [0u16; 16];
    for &l in len {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for b in 1..16 {
        code = (code + count[b - 1]) << 1;
        next[b] = code;
    }
    len.iter()
        .map(|&l| {
            if l == 0 {
                return 0;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            c.reverse_bits() >> (16 - l)
        })
        .collect()
}

struct Bits {
    out: Vec<u8>,
    buf: u64,
    n: u32,
}

impl Bits {
    #[inline(always)]
    fn put(&mut self, v: u32, n: u32) {
        self.buf |= (v as u64) << self.n;
        self.n += n;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.buf as u32).to_le_bytes());
            self.buf >>= 32;
            self.n -= 32;
        }
    }

    fn align(&mut self) {
        while self.n > 0 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.n = self.n.saturating_sub(8);
        }
        self.buf = 0;
    }
}

const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// One dynamic-Huffman block of literals (`data`) plus end of block; then, unless `last`, an
/// empty stored block so the next band starts on a byte.
fn deflate_band(data: &[u8], last: bool, out: Vec<u8>) -> Vec<u8> {
    let mut hist = [[0u64; 256]; 4];
    let mut it = data.chunks_exact(4);
    for c in &mut it {
        for k in 0..4 {
            hist[k][c[k] as usize] += 1;
        }
    }
    for &b in it.remainder() {
        hist[0][b as usize] += 1;
    }
    let mut freq = vec![0u64; 257];
    for s in 0..256 {
        freq[s] = hist[0][s] + hist[1][s] + hist[2][s] + hist[3][s];
    }
    freq[256] = 1;
    let lit_len = code_lengths(&freq, 15);
    let lit = codes(&lit_len);
    // two distance codes of one bit: a complete code, never used
    let all: Vec<u8> = lit_len.iter().copied().chain([1, 1]).collect();
    let mut cl_freq = [0u64; 19];
    for &l in &all {
        cl_freq[l as usize] += 1;
    }
    let cl_len = code_lengths(&cl_freq, 7);
    let cl = codes(&cl_len);
    let mut w = Bits { out, buf: 0, n: 0 };
    w.put(last as u32 | (2 << 1), 3);
    w.put(0, 5); // HLIT: 257
    w.put(1, 5); // HDIST: 2
    w.put(15, 4); // HCLEN: 19
    for &s in &CL_ORDER {
        w.put(cl_len[s] as u32, 3);
    }
    for &l in &all {
        w.put(cl[l as usize] as u32, cl_len[l as usize] as u32);
    }
    let table: Vec<(u32, u32)> = (0..256).map(|s| (lit[s] as u32, lit_len[s] as u32)).collect();
    let mut it = data.chunks_exact(2);
    for c in &mut it {
        // two codes of at most 15 bits per write
        let (a, b) = (table[c[0] as usize], table[c[1] as usize]);
        w.put(a.0 | (b.0 << a.1), a.1 + b.1);
    }
    for &b in it.remainder() {
        let a = table[b as usize];
        w.put(a.0, a.1);
    }
    w.put(lit[256] as u32, lit_len[256] as u32);
    if !last {
        w.put(0, 3);
        w.align();
        w.out.extend_from_slice(&[0, 0, 0xFF, 0xFF]);
    }
    w.align();
    w.out
}

/// One band as a ready IDAT chunk (the last one without its Adler-32 and CRC yet): (bytes,
/// Adler-32 of the filtered rows, their length).
fn band(px: &[u8], w: usize, h: usize, rows: std::ops::Range<usize>, first: bool, last: bool) -> (Vec<u8>, u32, u64) {
    let rb = w * 3;
    let mut filtered = vec![0u8; (rb + 1) * rows.len()];
    let (mut prev, mut cur) = (vec![0u8; rb], vec![0u8; rb]);
    if rows.start > 0 {
        rgb_row(px, w, h, rows.start - 1, &mut prev);
    }
    let mut cand = [vec![0u8; rb], vec![0u8; rb], vec![0u8; rb]];
    for (k, y) in rows.enumerate() {
        rgb_row(px, w, h, y, &mut cur);
        let mut best = (u64::MAX, 0);
        for (j, f) in [1u8, 2, 4].into_iter().enumerate() {
            filter_into(f, &cur, &prev, &mut cand[j]);
            let c = cost(&cand[j]);
            if c < best.0 {
                best = (c, j);
            }
        }
        let line = &mut filtered[k * (rb + 1)..(k + 1) * (rb + 1)];
        line[0] = [1u8, 2, 4][best.1];
        line[1..].copy_from_slice(&cand[best.1]);
        std::mem::swap(&mut prev, &mut cur);
    }
    let mut out = Vec::with_capacity(filtered.len() + filtered.len() / 8 + 1024);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(b"IDAT");
    if first {
        // zlib header: deflate, 32K window, fastest
        out.extend_from_slice(&[0x78, 0x01]);
    }
    let mut out = deflate_band(&filtered, last, out);
    if !last {
        let len = (out.len() - 8) as u32;
        out[..4].copy_from_slice(&len.to_be_bytes());
        let c = crc(b"IDAT", &out[8..]);
        out.extend_from_slice(&c.to_be_bytes());
    }
    (out, adler32(1, &filtered), filtered.len() as u64)
}

/// The PNG of a bottom-up 32-bit DIB's pixels (`w` x `h`): opaque 8-bit RGB, `icc` as iCCP.
pub fn encode(px: &[u8], w: u32, h: u32, icc: Option<&[u8]>, workers: &super::Workers) -> Result<Vec<u8>, String> {
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 || px.len() < wu * hu * 4 || wu > 1 << 24 {
        return Err("png: bad size".into());
    }
    let n = workers.threads.clamp(1, hu.div_ceil(32));
    let per = hu.div_ceil(n);
    let n = hu.div_ceil(per);
    let bands: Vec<(Vec<u8>, u32, u64)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|k| {
                let r = k * per..((k + 1) * per).min(hu);
                s.spawn(move || {
                    workers.place();
                    band(px, wu, hu, r, k == 0, k == n - 1)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join()).collect::<Result<_, _>>()
    })
    .map_err(|_| "png thread panicked".to_string())?;
    let mut adler = bands[0].1;
    for b in &bands[1..] {
        adler = adler32_combine(adler, b.1, b.2);
    }
    let total: usize = bands.iter().map(|b| b.0.len()).sum();
    let mut out = Vec::with_capacity(total + icc.map_or(0, |p| p.len()) + 128);
    out.extend_from_slice(&SIG);
    let mut ihdr = [0u8; 13];
    ihdr[..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 2;
    chunk(&mut out, b"IHDR", &ihdr);
    if let Some(p) = icc.filter(|p| !p.is_empty() && p.len() < 1 << 24) {
        let mut z = vec![0u8; zlib_rs::compress_bound(p.len())];
        let (zz, rc) = zlib_rs::compress_slice(&mut z, p, zlib_rs::DeflateConfig::new(6));
        if rc == zlib_rs::ReturnCode::Ok {
            let mut c = b"ICC Profile\0\0".to_vec();
            c.extend_from_slice(zz);
            chunk(&mut out, b"iCCP", &c);
        }
    }
    for (k, (mut b, _, _)) in bands.into_iter().enumerate() {
        if k == n - 1 {
            b.extend_from_slice(&adler.to_be_bytes());
            let len = (b.len() - 8) as u32;
            b[..4].copy_from_slice(&len.to_be_bytes());
            let c = crc(b"IDAT", &b[8..]);
            b.extend_from_slice(&c.to_be_bytes());
        }
        out.extend_from_slice(&b);
    }
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(png: &[u8]) -> (png::OutputInfo, Vec<u8>, Option<Vec<u8>>) {
        let mut d = png::Decoder::new(std::io::Cursor::new(png));
        d.set_transformations(png::Transformations::IDENTITY);
        let mut r = d.read_info().unwrap();
        let icc = r.info().icc_profile.as_ref().map(|c| c.to_vec());
        let mut buf = vec![0u8; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        (info, buf, icc)
    }

    #[test]
    fn decodes_to_the_same_pixels() {
        let flat = |_: u32, _: u32| [9u8, 9, 9, 0];
        let noisy = |x: u32, y: u32| [(x * 7 + y) as u8, (x ^ y) as u8, (y * 3) as u8, (x * 31 + y * 17) as u8];
        for (w, h, threads) in [(1u32, 1u32, 4usize), (2, 3, 2), (37, 300, 3), (64, 129, 8), (200, 64, 1), (5, 70, 16)] {
            for (name, f) in [("flat", &flat as &dyn Fn(u32, u32) -> [u8; 4]), ("noisy", &noisy)] {
                let mut px = vec![0u8; (w * h * 4) as usize];
                for (i, p) in px.chunks_exact_mut(4).enumerate() {
                    p.copy_from_slice(&f(i as u32 % w, i as u32 / w));
                }
                let icc = vec![7u8; 600];
                let png = encode(&px, w, h, Some(&icc), &super::super::Workers { threads, cpus: Vec::new() }).unwrap();
                let (info, buf, got_icc) = decode(&png);
                assert_eq!((info.width, info.height, info.color_type), (w, h, png::ColorType::Rgb));
                assert_eq!(got_icc.as_deref(), Some(&icc[..]));
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let s = &px[((h as usize - 1 - y) * w as usize + x) * 4..][..4];
                        assert_eq!(&buf[(y * w as usize + x) * 3..][..3], &[s[2], s[1], s[0]], "{name} {w}x{h} at {x},{y}");
                    }
                }
                // zlib-rs (another inflater) reads the stream too
                let mut idat = Vec::new();
                let mut at = 8;
                while at + 8 <= png.len() {
                    let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
                    if &png[at + 4..at + 8] == b"IDAT" {
                        idat.extend_from_slice(&png[at + 8..at + 8 + len]);
                    }
                    at += 12 + len;
                }
                let mut raw = vec![0u8; (w as usize * 3 + 1) * h as usize];
                let (o, rc) = zlib_rs::decompress_slice(&mut raw, &idat, zlib_rs::InflateConfig::default());
                assert_eq!(o.len(), (w as usize * 3 + 1) * h as usize, "{name} {w}x{h}");
                assert!(matches!(rc, zlib_rs::ReturnCode::Ok | zlib_rs::ReturnCode::StreamEnd), "{name} {w}x{h}: {rc:?}");
            }
        }
    }

    #[test]
    fn length_limits_hold() {
        // Fibonacci counts force deep trees
        let mut f = vec![0u64; 257];
        let (mut a, mut b) = (1u64, 1u64);
        for x in f.iter_mut().take(40) {
            *x = a;
            (a, b) = (b, a + b);
        }
        let l = code_lengths(&f, 15);
        assert!(l.iter().all(|&x| x <= 15));
        let kraft: f64 = l.iter().filter(|&&x| x > 0).map(|&x| 0.5f64.powi(x as i32)).sum();
        assert!(kraft <= 1.0 + 1e-12);
        assert!(code_lengths(&[0, 0, 5], 7).iter().filter(|&&x| x > 0).count() >= 2);
    }
}
