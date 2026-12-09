//! NAL unit framing: Annex-B start-code scanning and AVCC length walking.

pub const NAL_SLICE: u8 = 1;
pub const NAL_DPA: u8 = 2;
pub const NAL_DPC: u8 = 4;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;
pub const NAL_END_SEQ: u8 = 10;
pub const NAL_END_STREAM: u8 = 11;
pub const NAL_FILLER: u8 = 12;
pub const NAL_SPS_EXT: u8 = 13;
pub const NAL_PREFIX: u8 = 14;
pub const NAL_SUBSET_SPS: u8 = 15;
pub const NAL_AUX_SLICE: u8 = 19;
pub const NAL_SLICE_EXT: u8 = 20;
pub const NAL_SLICE_EXT_DEPTH: u8 = 21;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalRef {
    /// Offset of the `00 00 01` before the header (for AVCC, of the rewritten length field).
    pub sc: usize,
    pub header: usize,
    /// One past the last payload byte (trailing zero bytes excluded).
    pub end: usize,
}

impl NalRef {
    #[inline]
    pub fn nal_type(&self, buf: &[u8]) -> u8 {
        buf[self.header] & 0x1F
    }
    #[inline]
    pub fn ref_idc(&self, buf: &[u8]) -> u8 {
        (buf[self.header] >> 5) & 3
    }
}

#[inline]
fn word_has_zero(w: u64) -> bool {
    (w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080) != 0
}

/// Offset of the next `00 00 01` at or after `from`, or None.
pub fn find_start_code(d: &[u8], from: usize) -> Option<usize> {
    let n = d.len();
    let mut i = from;
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::*;
        // 32 bytes per step; zero flags carry across blocks so split start codes are found
        let mut carry = 0u64; // zero flags of the two bytes before i (bit 0: i-2, bit 1: i-1)
        while i + 32 <= n {
            // SAFETY: i + 32 <= n, unaligned loads, SSE2 always present on x86_64.
            let (z, o) = unsafe {
                let p = d.as_ptr().add(i) as *const __m128i;
                let a = _mm_loadu_si128(p);
                let b = _mm_loadu_si128(p.add(1));
                let zero = _mm_setzero_si128();
                let one = _mm_set1_epi8(1);
                let z = (_mm_movemask_epi8(_mm_cmpeq_epi8(a, zero)) as u32 as u64)
                    | ((_mm_movemask_epi8(_mm_cmpeq_epi8(b, zero)) as u32 as u64) << 16);
                let o = (_mm_movemask_epi8(_mm_cmpeq_epi8(a, one)) as u32 as u64)
                    | ((_mm_movemask_epi8(_mm_cmpeq_epi8(b, one)) as u32 as u64) << 16);
                (z, o)
            };
            let zx = (z << 2) | carry; // bit k: byte i+k-2 is zero
            let hit = o & (zx >> 1) & zx;
            if hit != 0 {
                let p = hit.trailing_zeros() as usize;
                return Some(i + p - 2);
            }
            carry = (z >> 30) & 3;
            i += 32;
        }
        // back up so the scalar tail sees the carried zeros
        if carry != 0 && i >= from + 2 {
            i -= 2;
        }
    }
    while i + 3 <= n {
        if i + 8 <= n {
            let w = u64::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3], d[i + 4], d[i + 5], d[i + 6], d[i + 7]]);
            if !word_has_zero(w) {
                i += 8;
                continue;
            }
        }
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Iterates the NAL units of an Annex-B buffer, skipping bytes before the first start code.
pub struct AnnexB<'a> {
    d: &'a [u8],
    next: Option<usize>,
}

impl<'a> AnnexB<'a> {
    pub fn new(d: &'a [u8]) -> Self {
        AnnexB { d, next: find_start_code(d, 0) }
    }
}

impl Iterator for AnnexB<'_> {
    type Item = NalRef;
    fn next(&mut self) -> Option<NalRef> {
        loop {
            let sc = self.next?;
            let header = sc + 3;
            let following = find_start_code(self.d, header);
            self.next = following;
            let mut end = following.unwrap_or(self.d.len());
            while end > header && self.d[end - 1] == 0 {
                end -= 1;
            }
            if end > header {
                return Some(NalRef { sc, header, end });
            }
        }
    }
}

/// Rewrites 4-byte NAL lengths to `00 00 00 01` in place, calling `f` per NAL. False on a bad
/// length (earlier bytes already rewritten) or when `f` returns false.
pub fn avcc_to_annexb_in_place(buf: &mut [u8], mut f: impl FnMut(&[u8], NalRef) -> bool) -> bool {
    let n = buf.len();
    let mut o = 0usize;
    while o + 4 <= n {
        let l = u32::from_be_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]) as usize;
        if l == 0 || l > n - o - 4 {
            return false;
        }
        buf[o..o + 4].copy_from_slice(&[0, 0, 0, 1]);
        let header = o + 4;
        let mut end = header + l;
        while end > header + 1 && buf[end - 1] == 0 {
            end -= 1;
        }
        if !f(buf, NalRef { sc: o + 1, header, end }) {
            return false;
        }
        o = header + l;
    }
    o == n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(d: &[u8], from: usize) -> Option<usize> {
        (from..d.len().saturating_sub(2)).find(|&i| d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1)
    }

    #[test]
    fn scanner_matches_naive() {
        let mut x = 0x1234_5678u32;
        for len in 0..200usize {
            let mut d = vec![0u8; len];
            for b in d.iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *b = match x % 7 {
                    0..=2 => 0,
                    3 => 1,
                    _ => (x >> 8) as u8,
                };
            }
            for from in 0..len {
                assert_eq!(find_start_code(&d, from), naive(&d, from), "len {len} from {from}");
            }
        }
    }

    #[test]
    fn annexb_split() {
        let d = [0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 0, 1, 0x65, 9];
        let v: Vec<_> = AnnexB::new(&d).collect();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], NalRef { sc: 1, header: 4, end: 6 });
        assert_eq!(v[1], NalRef { sc: 6, header: 9, end: 12 });
        assert_eq!(v[2], NalRef { sc: 14, header: 17, end: 19 });
    }

    #[test]
    fn avcc_rewrite() {
        let mut d = vec![0, 0, 0, 2, 0x67, 1, 0, 0, 0, 1, 0x65];
        let mut seen = Vec::new();
        assert!(avcc_to_annexb_in_place(&mut d, |_, r| {
            seen.push(r);
            true
        }));
        assert_eq!(d, vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65]);
        assert_eq!(seen[1], NalRef { sc: 7, header: 10, end: 11 });
        let mut bad = vec![0, 0, 0, 9, 0x65];
        assert!(!avcc_to_annexb_in_place(&mut bad, |_, _| true));
    }
}
