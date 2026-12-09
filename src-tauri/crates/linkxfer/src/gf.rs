//! GF(256) arithmetic and the systematic Cauchy Reed-Solomon erasure code used for repair.
//!
//! A block has `k` source symbols (index 0..k-1, k <= 128) of equal length. Repair symbol `j`
//! (0..127, wire index 128 + j) is the sum over i of `c(j, i) * source_i` with the Cauchy
//! coefficient `c(j, i) = 1 / (x_j ^ y_i)`, `x_j = j`, `y_i = 255 - i` (all distinct, so every square
//! sub-matrix is invertible: any `k` distinct symbols of a block recover it, an MDS code). The
//! field is GF(2^8) modulo 0x11d. The Swift twin is `GF256.swift`.

pub const MAX_K: usize = 128;
pub const REPAIR_BASE: u8 = 128;

const fn tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    let mut j = 255;
    while j < 512 {
        exp[j] = exp[j - 255];
        j += 1;
    }
    (exp, log)
}

static T: ([u8; 512], [u8; 256]) = tables();

#[inline]
pub fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        T.0[T.1[a as usize] as usize + T.1[b as usize] as usize]
    }
}

#[inline]
pub fn inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    T.0[255 - T.1[a as usize] as usize]
}

/// Cauchy coefficient of repair `j` for source `i`.
#[inline]
pub fn coeff(j: u8, i: usize) -> u8 {
    inv(j ^ (255 - i as u8))
}

fn mul_row(c: u8) -> [u8; 256] {
    let mut r = [0u8; 256];
    for (x, o) in r.iter_mut().enumerate() {
        *o = mul(c, x as u8);
    }
    r
}

/// dst ^= c * src
pub fn axpy(dst: &mut [u8], c: u8, src: &[u8]) {
    if c == 0 {
        return;
    }
    if c == 1 {
        for (d, s) in dst.iter_mut().zip(src) {
            *d ^= *s;
        }
        return;
    }
    let row = mul_row(c);
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= row[*s as usize];
    }
}

fn scale(dst: &mut [u8], c: u8) {
    let row = mul_row(c);
    for d in dst.iter_mut() {
        *d = row[*d as usize];
    }
}

/// Repair symbol `j` of the block whose source symbols are `src` (equal lengths).
pub fn encode_repair(src: &[&[u8]], j: u8) -> Vec<u8> {
    let t = src.first().map_or(0, |s| s.len());
    let mut out = vec![0u8; t];
    for (i, s) in src.iter().enumerate() {
        axpy(&mut out, coeff(j, i), s);
    }
    out
}

/// Recovers the `k` source symbols from received `(wire index, symbol)` pairs, or None when fewer
/// than `k` distinct symbols are present. Duplicate indices are ignored.
pub fn decode(k: usize, rx: &[(u8, &[u8])]) -> Option<Vec<Vec<u8>>> {
    if k == 0 || k > MAX_K {
        return None;
    }
    let t = rx.first()?.1.len();
    let mut src: Vec<Option<Vec<u8>>> = vec![None; k];
    let mut reps: Vec<(u8, &[u8])> = Vec::new();
    let mut seen_rep = [false; 128];
    for &(idx, s) in rx {
        if s.len() != t {
            return None;
        }
        if (idx as usize) < k {
            if src[idx as usize].is_none() {
                src[idx as usize] = Some(s.to_vec());
            }
        } else if idx >= REPAIR_BASE && !seen_rep[(idx - REPAIR_BASE) as usize] {
            seen_rep[(idx - REPAIR_BASE) as usize] = true;
            reps.push((idx - REPAIR_BASE, s));
        }
    }
    let missing: Vec<usize> = (0..k).filter(|i| src[*i].is_none()).collect();
    let m = missing.len();
    if m > reps.len() {
        return None;
    }
    if m > 0 {
        // each used repair: r_j - sum(known) = sum over missing c(j,i) s_i
        let mut a: Vec<Vec<u8>> = Vec::with_capacity(m);
        let mut b: Vec<Vec<u8>> = Vec::with_capacity(m);
        for &(j, r) in reps.iter().take(m) {
            let mut rhs = r.to_vec();
            for (i, s) in src.iter().enumerate() {
                if let Some(s) = s {
                    axpy(&mut rhs, coeff(j, i), s);
                }
            }
            a.push(missing.iter().map(|&i| coeff(j, i)).collect());
            b.push(rhs);
        }
        // Gauss-Jordan over GF(256)
        for col in 0..m {
            let piv = (col..m).find(|&r| a[r][col] != 0)?;
            a.swap(col, piv);
            b.swap(col, piv);
            let ip = inv(a[col][col]);
            for x in a[col].iter_mut() {
                *x = mul(*x, ip);
            }
            scale(&mut b[col], ip);
            for r in 0..m {
                if r != col && a[r][col] != 0 {
                    let f = a[r][col];
                    let (rowc, rowa) = if r < col { let (l, h) = a.split_at_mut(col); (&h[0], &mut l[r]) } else { let (l, h) = a.split_at_mut(r); (&l[col], &mut h[0]) };
                    for (x, y) in rowa.iter_mut().zip(rowc.iter()) {
                        *x ^= mul(f, *y);
                    }
                    let (bc, br) = if r < col { let (l, h) = b.split_at_mut(col); (&h[0], &mut l[r]) } else { let (l, h) = b.split_at_mut(r); (&l[col], &mut h[0]) };
                    axpy(br, f, bc);
                }
            }
        }
        for (n, &i) in missing.iter().enumerate() {
            src[i] = Some(std::mem::take(&mut b[n]));
        }
    }
    Some(src.into_iter().map(|s| s.expect("filled")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_laws() {
        assert_eq!(mul(2, 128), 0x1d);
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1);
        }
        assert_eq!(mul(0x57, 0x83), mul(0x83, 0x57));
    }

    fn block(k: usize, t: usize) -> Vec<Vec<u8>> {
        (0..k).map(|i| (0..t).map(|b| (i * 31 + b * 7 + 3) as u8).collect()).collect()
    }

    #[test]
    fn any_k_symbols_recover_the_block() {
        let (k, t) = (10usize, 37usize);
        let src = block(k, t);
        let refs: Vec<&[u8]> = src.iter().map(|v| &v[..]).collect();
        let reps: Vec<Vec<u8>> = (0..6u8).map(|j| encode_repair(&refs, j)).collect();
        // lose sources 0, 3, 4, 9 and use four repairs
        let mut rx: Vec<(u8, &[u8])> = vec![];
        for i in [1usize, 2, 5, 6, 7, 8] {
            rx.push((i as u8, &src[i][..]));
        }
        for j in [5usize, 0, 3, 1] {
            rx.push((REPAIR_BASE + j as u8, &reps[j][..]));
        }
        assert_eq!(decode(k, &rx).unwrap(), src);
        // all repairs, no sources
        let mut rx2: Vec<(u8, &[u8])> = vec![];
        let more: Vec<Vec<u8>> = (0..10u8).map(|j| encode_repair(&refs, j)).collect();
        for (j, r) in more.iter().enumerate() {
            rx2.push((REPAIR_BASE + j as u8, &r[..]));
        }
        assert_eq!(decode(k, &rx2).unwrap(), src);
        // one short
        assert!(decode(k, &rx[..9]).is_none());
    }

    #[test]
    fn k_128_round_trip() {
        let (k, t) = (128usize, 16usize);
        let src = block(k, t);
        let refs: Vec<&[u8]> = src.iter().map(|v| &v[..]).collect();
        let reps: Vec<Vec<u8>> = (0..20u8).map(|j| encode_repair(&refs, j)).collect();
        let mut rx: Vec<(u8, &[u8])> = (20..128).map(|i| (i as u8, &src[i][..])).collect();
        for (j, r) in reps.iter().enumerate() {
            rx.push((REPAIR_BASE + j as u8, &r[..]));
        }
        assert_eq!(decode(k, &rx).unwrap(), src);
    }
}
