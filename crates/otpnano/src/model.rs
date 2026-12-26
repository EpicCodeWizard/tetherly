//! A miniature BERT over the sentence plus a small network over hashed features; their scores add up.
//! Weights stay in the binary as 8-bit integers and are multiplied as integers, so loading costs almost nothing.

use crate::features::BUCKETS;
use std::sync::OnceLock;

const MAGIC: &[u8; 4] = b"OTN3";

/// A dense layer: strips of 16 outputs, inside them pairs of inputs, with one scale per output.
struct Dense {
    out: usize,
    w: &'static [i8],
    scale: Vec<f32>,
    b: Vec<f32>,
}

const STRIP: usize = 16;

struct Norm {
    g: Vec<f32>,
    b: Vec<f32>,
}

struct Layer {
    q: Dense,
    k: Dense,
    v: Dense,
    o: Dense,
    n1: Norm,
    up: Dense,
    down: Dense,
    n2: Norm,
}

/// Rows of i8 with one scale each, left in the binary.
struct Table {
    scale: Vec<f32>,
    data: &'static [u8],
    dim: usize,
}

pub struct Model {
    pub threshold: f32,
    dim: usize,
    heads: usize,
    words: Table,
    places: Table,
    types: Table,
    norm: Norm,
    layers: Vec<Layer>,
    head: Vec<f32>,
    head_bias: f32,
    hashed: Table,
    h1: Dense,
    h2: Dense,
}

struct Reader {
    blob: &'static [u8],
    at: usize,
}

fn signed(b: &'static [u8]) -> &'static [i8] {
    // SAFETY: i8 and u8 have the same size, alignment and valid values
    unsafe { std::slice::from_raw_parts(b.as_ptr().cast(), b.len()) }
}

impl Reader {
    fn bytes(&mut self, n: usize) -> Option<&'static [u8]> {
        let r = self.blob.get(self.at..self.at + n)?;
        self.at += n;
        Some(r)
    }
    fn u16(&mut self) -> Option<usize> {
        self.bytes(2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
    }
    fn floats(&mut self, n: usize) -> Option<Vec<f32>> {
        Some(self.bytes(4 * n)?.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect())
    }
    fn table(&mut self, rows: usize, dim: usize) -> Option<Table> {
        Some(Table { scale: self.floats(rows)?, data: self.bytes(rows * dim)?, dim })
    }
    fn dense(&mut self, inp: usize, out: usize) -> Option<Dense> {
        let (b, scale) = (self.floats(out)?, self.floats(out)?);
        let w = signed(self.bytes(out.div_ceil(STRIP) * STRIP * inp.div_ceil(2) * 2)?);
        Some(Dense { out, w, scale, b })
    }
    fn norm(&mut self, d: usize) -> Option<Norm> {
        Some(Norm { g: self.floats(d)?, b: self.floats(d)? })
    }
}

impl Table {
    fn add_to(&self, row: usize, x: &mut [f32]) {
        let s = self.scale[row];
        for (a, b) in x.iter_mut().zip(&self.data[row * self.dim..][..self.dim]) {
            *a += *b as i8 as f32 * s;
        }
    }
}

// Everything below runs inside `encode`, which is compiled twice: once for AVX2+FMA, picked at run time,
// and once for the baseline CPU (NEON on 64-bit ARM). `F` says which.

#[inline(always)]
fn fma<const F: bool>(a: f32, b: f32, c: f32) -> f32 {
    if F { a.mul_add(b, c) } else { a * b + c }
}

/// Adding this to a small number rounds it to an integer held in the low bits.
const ROUND: f32 = 12582912.0;

/// e^x to about 1e-6 relative error, free of branches and calls so that loops over it vectorize.
#[inline(always)]
fn exp<const F: bool>(x: f32) -> f32 {
    let x = x.clamp(-87.0, 87.0);
    let t = fma::<F>(x, std::f32::consts::LOG2_E, ROUND);
    let n = t - ROUND;
    let r = fma::<F>(n, -1.428_606_8e-6, fma::<F>(n, -0.693_145_75, x));
    let p = fma::<F>(r, 1.0 / 720.0, 1.0 / 120.0);
    let p = fma::<F>(p, r, 1.0 / 24.0);
    let p = fma::<F>(p, r, 1.0 / 6.0);
    let p = fma::<F>(p, r, 0.5);
    let p = fma::<F>(p, r, 1.0);
    let p = fma::<F>(p, r, 1.0);
    p * f32::from_bits((t.to_bits() << 23).wrapping_add(127 << 23))
}

#[inline(always)]
fn gelu<const F: bool>(v: &mut [f32]) {
    for x in v {
        let z = x.abs() * std::f32::consts::FRAC_1_SQRT_2;
        let t = 1.0 / fma::<F>(0.327_591_1, z, 1.0);
        let p = fma::<F>(1.061_405_4, t, -1.453_152);
        let p = fma::<F>(p, t, 1.421_413_7);
        let p = fma::<F>(p, t, -0.284_496_74);
        let p = fma::<F>(p, t, 0.254_829_6) * t;
        let tail = 0.5 * p * exp::<F>(-z * z); // chance of exceeding |x|
        *x = if *x > 0.0 { *x * (1.0 - tail) } else { *x * tail };
    }
}

/// Largest quantized input. With 8-bit weights and up to 4,096 inputs the sums stay inside 32 bits.
const LEVELS: f32 = 2047.0;

/// `N` rows of input times one strip of weights, with the running sums held in registers throughout.
#[inline(always)]
fn kernel<const F: bool, const N: usize>(x: &[i16], dim: usize, w: &[i8]) -> [[i32; STRIP]; N] {
    assert!(dim % 2 == 0 && x.len() >= N * dim && w.len() >= dim * STRIP);
    let mut acc = [[0i32; STRIP]; N];
    #[cfg(target_arch = "x86_64")]
    if F {
        use std::arch::x86_64::*;
        // SAFETY: F is only true inside functions compiled for AVX2 after detecting it;
        // the assert above keeps every pointer in bounds, and all loads are unaligned ones.
        unsafe {
            let mut lo = [_mm256_setzero_si256(); N];
            let mut hi = lo;
            let (xp, wp) = (x.as_ptr(), w.as_ptr());
            for i in 0..dim / 2 {
                let a = _mm256_cvtepi8_epi16(_mm_loadu_si128(wp.add(i * 32).cast()));
                let b = _mm256_cvtepi8_epi16(_mm_loadu_si128(wp.add(i * 32 + 16).cast()));
                for n in 0..N {
                    let v = _mm256_set1_epi32(xp.add(n * dim + 2 * i).cast::<i32>().read_unaligned());
                    lo[n] = _mm256_add_epi32(lo[n], _mm256_madd_epi16(v, a));
                    hi[n] = _mm256_add_epi32(hi[n], _mm256_madd_epi16(v, b));
                }
            }
            for n in 0..N {
                _mm256_storeu_si256(acc[n].as_mut_ptr().cast(), lo[n]);
                _mm256_storeu_si256(acc[n].as_mut_ptr().add(8).cast(), hi[n]);
            }
        }
        return acc;
    }
    for (i, w) in w.chunks_exact(2 * STRIP).take(dim / 2).enumerate() {
        for (n, acc) in acc.iter_mut().enumerate() {
            let (p, q) = (x[n * dim + 2 * i] as i32, x[n * dim + 2 * i + 1] as i32);
            for (a, w) in acc.iter_mut().zip(w.chunks_exact(2)) {
                *a += p * w[0] as i32 + q * w[1] as i32;
            }
        }
    }
    acc
}

impl Dense {
    /// Every row of `x` (each `dim` long) through the layer.
    #[inline(always)]
    fn run<const F: bool>(&self, x: &[f32], dim: usize, y: &mut [f32]) {
        let (out, rows) = (self.out, x.len() / dim);
        let mut q = vec![0i16; x.len()];
        let mut step = vec![0.0f32; rows];
        for ((x, q), s) in x.chunks_exact(dim).zip(q.chunks_exact_mut(dim)).zip(&mut step) {
            let top = x.iter().fold(1e-9f32, |a, v| if v.abs() > a { v.abs() } else { a });
            *s = top / LEVELS;
            let inv = LEVELS / top;
            for (q, v) in q.iter_mut().zip(x) {
                *q = ((v * inv + ROUND).to_bits() as i32 - ROUND.to_bits() as i32) as i16;
            }
        }
        for (s, w) in self.w.chunks_exact(dim * STRIP).enumerate() {
            let cols = s * STRIP..((s + 1) * STRIP).min(out);
            let (scale, bias) = (&self.scale[cols.clone()], &self.b[cols.clone()]);
            let mut put = |n: usize, acc: &[[i32; STRIP]]| {
                for (k, a) in acc.iter().enumerate() {
                    let row = &mut y[(n + k) * out..][cols.clone()];
                    for (((y, a), sc), b) in row.iter_mut().zip(a).zip(scale).zip(bias) {
                        *y = *a as f32 * (sc * step[n + k]) + b;
                    }
                }
            };
            let mut n = 0;
            while n + 5 <= rows {
                put(n, &kernel::<F, 5>(&q[n * dim..], dim, w));
                n += 5;
            }
            while n < rows {
                put(n, &kernel::<F, 1>(&q[n * dim..], dim, w));
                n += 1;
            }
        }
    }

    #[inline(always)]
    fn all<const F: bool>(&self, x: &[f32], dim: usize) -> Vec<f32> {
        let mut y = vec![0.0; x.len() / dim * self.out];
        self.run::<F>(x, dim, &mut y);
        y
    }
}

#[inline(always)]
fn sum(x: &[f32], f: impl Fn(f32) -> f32) -> f32 {
    let mut a = [0.0f32; 16]; // dimensions are multiples of 16
    for c in x.chunks_exact(16) {
        for (a, v) in a.iter_mut().zip(c) {
            *a += f(*v);
        }
    }
    a.iter().sum::<f32>() + x.chunks_exact(16).remainder().iter().map(|v| f(*v)).sum::<f32>()
}

impl Norm {
    #[inline(always)]
    fn run(&self, x: &mut [f32]) {
        let n = x.len() as f32;
        let mean = sum(x, |v| v) / n;
        let var = sum(x, |v| (v - mean) * (v - mean)) / n;
        let inv = 1.0 / (var + 1e-12).sqrt();
        for ((v, g), b) in x.iter_mut().zip(&self.g).zip(&self.b) {
            *v = (*v - mean) * inv * g + b;
        }
    }
}

fn load(blob: &'static [u8]) -> Option<Model> {
    let mut r = Reader { blob, at: 0 };
    if r.bytes(4)? != MAGIC {
        return None;
    }
    let (dim, n, heads, ffn) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
    let (nw, np, hd, hh) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
    let threshold = r.floats(1)?[0];
    let (words, places, types, norm) = (r.table(nw, dim)?, r.table(np, dim)?, r.table(2, dim)?, r.norm(dim)?);
    let layers = (0..n)
        .map(|_| {
            Some(Layer {
                q: r.dense(dim, dim)?,
                k: r.dense(dim, dim)?,
                v: r.dense(dim, dim)?,
                o: r.dense(dim, dim)?,
                n1: r.norm(dim)?,
                up: r.dense(dim, ffn)?,
                down: r.dense(ffn, dim)?,
                n2: r.norm(dim)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let (head, head_bias) = (r.floats(dim)?, r.floats(1)?[0]);
    let hashed = r.table(BUCKETS as usize, hd)?;
    let (h1, h2) = (r.dense(hd, hh)?, r.dense(hh, 1)?);
    (r.at == blob.len()).then_some(Model { threshold, dim, heads, words, places, types, norm, layers, head, head_bias, hashed, h1, h2 })
}

impl Model {
    /// Reads every message first; quick.
    pub fn small() -> Option<&'static Model> {
        static M: OnceLock<Option<Model>> = OnceLock::new();
        M.get_or_init(|| load(include_bytes!("small.bin"))).as_ref()
    }

    /// Asked only when the small one is unsure.
    pub fn large() -> Option<&'static Model> {
        static M: OnceLock<Option<Model>> = OnceLock::new();
        M.get_or_init(|| load(include_bytes!("large.bin"))).as_ref()
    }

    /// Hidden states of the tokens listed in `want`.
    fn encode(&self, ids: &[u16], want: &[usize]) -> Vec<f32> {
        #[cfg(target_arch = "x86_64")]
        {
            #[target_feature(enable = "avx2,fma")]
            unsafe fn fast(m: &Model, ids: &[u16], want: &[usize]) -> Vec<f32> {
                m.encode_with::<true>(ids, want)
            }
            if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
                // SAFETY: both features were just detected
                return unsafe { fast(self, ids, want) };
            }
        }
        self.encode_with::<false>(ids, want)
    }

    #[inline(always)]
    fn encode_with<const F: bool>(&self, ids: &[u16], want: &[usize]) -> Vec<f32> {
        let d = self.dim;
        let mut x = vec![0.0f32; ids.len() * d];
        for (i, (row, id)) in x.chunks_exact_mut(d).zip(ids).enumerate() {
            self.words.add_to(*id as usize, row);
            self.places.add_to(i, row);
            self.types.add_to(want.contains(&i) as usize, row);
            self.norm.run(row);
        }
        let hs = d / self.heads;
        let root = 1.0 / (hs as f32).sqrt();
        for (li, l) in self.layers.iter().enumerate() {
            let last = li + 1 == self.layers.len();
            let (k, v) = (l.k.all::<F>(&x, d), l.v.all::<F>(&x, d));
            // the last layer is only read at the candidates
            let src: Vec<f32> = if last { want.iter().flat_map(|w| x[w * d..][..d].iter().copied()).collect() } else { x };
            let q = l.q.all::<F>(&src, d);
            // keys laid out by head and column, so that one query row scores all tokens in a vector loop
            let t = ids.len();
            let mut kt = vec![0.0f32; t * d];
            for (i, row) in k.chunks_exact(d).enumerate() {
                for (c, val) in row.iter().enumerate() {
                    kt[c * t + i] = *val;
                }
            }
            let mut ctx = vec![0.0f32; src.len()];
            let mut s = vec![0.0f32; t];
            for (q, ctx) in q.chunks_exact(d).zip(ctx.chunks_exact_mut(d)) {
                for h in 0..self.heads {
                    s.fill(0.0);
                    for c in h * hs..(h + 1) * hs {
                        let qc = q[c] * root;
                        for (a, b) in s.iter_mut().zip(&kt[c * t..][..t]) {
                            *a = fma::<F>(qc, *b, *a);
                        }
                    }
                    let top = s.iter().fold(f32::MIN, |a, b| if *b > a { *b } else { a });
                    s.iter_mut().for_each(|a| *a = exp::<F>(*a - top));
                    let total = sum(&s, |v| v);
                    let out = &mut ctx[h * hs..(h + 1) * hs];
                    for (a, row) in s.iter().zip(v.chunks_exact(d)) {
                        let a = a / total;
                        for (o, b) in out.iter_mut().zip(&row[h * hs..(h + 1) * hs]) {
                            *o = fma::<F>(a, *b, *o);
                        }
                    }
                }
            }
            let mut y = l.o.all::<F>(&ctx, d);
            y.iter_mut().zip(&src).for_each(|(a, b)| *a += b);
            y.chunks_exact_mut(d).for_each(|r| l.n1.run(r));
            let mut up = l.up.all::<F>(&y, d);
            gelu::<F>(&mut up);
            l.down.run::<F>(&up, l.up.out, &mut ctx);
            y.iter_mut().zip(&ctx).for_each(|(a, b)| *a += b);
            y.chunks_exact_mut(d).for_each(|r| l.n2.run(r));
            x = y;
        }
        x
    }

    /// One score per candidate; "no code" scores 0. Candidates cut from a long message are ruled out.
    pub fn score(&self, ids: &[u16], at: &[Option<usize>], feats: &[Vec<u16>]) -> Vec<f32> {
        let want: Vec<usize> = at.iter().flatten().copied().collect();
        if want.is_empty() {
            return vec![f32::NEG_INFINITY; at.len()];
        }
        let hidden = self.encode(ids, &want);
        let mut rows = hidden.chunks_exact(self.dim);
        at.iter()
            .zip(feats)
            .map(|(a, f)| {
                let Some(h) = a.and_then(|_| rows.next()) else { return f32::NEG_INFINITY };
                let sentence = h.iter().zip(&self.head).map(|(a, b)| a * b).sum::<f32>() + self.head_bias;
                let mut e = vec![0.0; self.hashed.dim];
                f.iter().for_each(|f| self.hashed.add_to(*f as usize, &mut e));
                let n = 1.0 / (f.len().max(1) as f32).sqrt();
                e.iter_mut().for_each(|v| *v *= n);
                let mut m = vec![0.0; self.h1.out];
                self.h1.run::<false>(&e, self.hashed.dim, &mut m);
                m.iter_mut().for_each(|v| *v = v.max(0.0));
                let mut o = [0.0];
                self.h2.run::<false>(&m, self.h1.out, &mut o);
                sentence + o[0]
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CPUs without AVX2 take the portable path; it must agree with the fast one.
    #[test]
    fn portable_path_matches_fast_path() {
        for m in [Model::small().unwrap(), Model::large().unwrap()] {
            for len in [1usize, 7, 40, 160] {
                let ids: Vec<u16> = (0..len).map(|i| (1000 + i * 7919 % 12000) as u16).collect();
                let want = [0, len / 2, len - 1];
                let (a, b) = (m.encode(&ids, &want), m.encode_with::<false>(&ids, &want));
                assert_eq!(a.len(), b.len());
                let gap = a.iter().zip(&b).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                println!("dim {} len {len}: largest gap {gap}", m.dim);
                assert!(gap < 0.05, "dim {} len {len}: {gap}", m.dim);
            }
        }
    }
}
