//! Annex-B start-code scanning over a contiguous buffer: `find*` return the first complete
//! `00 00 01` offset, or `end`. The one scanner for access units outside the parameter-set
//! parser (`params::nal` walks NALs inside the parser, start codes split across its 32-byte
//! blocks included). The camera's assembler uses the AVX2 variant picked once at start
//! ([`pick_scanner`], measured by the camera bench); the screen mirror the scalar one
//! ([`find_start_code`]).

pub type FindStartCodeFn = unsafe fn(*const u8, usize, usize) -> usize;

/// # Safety
/// `buf[from..end]` must be readable.
pub unsafe fn find_start_code_scalar(buf: *const u8, from: usize, end: usize) -> usize {
    if end < 3 {
        return end;
    }
    let mut i = from;
    unsafe {
        while i + 2 < end {
            if *buf.add(i + 2) > 1 {
                i += 3; // neither of the next two positions can start here
                continue;
            }
            if *buf.add(i) == 0 && *buf.add(i + 1) == 0 && *buf.add(i + 2) == 1 {
                return i;
            }
            i += 1;
        }
    }
    end
}

/// First "00 00 01" at or after `from` that ends before `end`, else `end` (the scalar scan).
/// Panics if `end` is past the buffer.
#[inline]
pub fn find_start_code(buf: &[u8], from: usize, end: usize) -> usize {
    let b = &buf[..end];
    // SAFETY: the scan reads b[from..end] only
    unsafe { find_start_code_scalar(b.as_ptr(), from, end) }
}

/// Two 32-byte loads per step of 62; the ones mask is built only where a zero pair exists.
///
/// # Safety
/// `buf[from..end]` must be readable and the CPU must have AVX2.
#[target_feature(enable = "avx2,bmi1")]
pub unsafe fn find_start_code_avx2(buf: *const u8, from: usize, end: usize) -> usize {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    let mut i = from;
    unsafe {
        let zero = _mm256_setzero_si256();
        let one = _mm256_set1_epi8(1);
        while i + 64 <= end {
            let a = _mm256_loadu_si256(buf.add(i) as *const __m256i);
            let b = _mm256_loadu_si256(buf.add(i + 32) as *const __m256i);
            let z = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, zero)) as u32 as u64)
                | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, zero)) as u32 as u64) << 32);
            let zz = z & (z >> 1);
            if zz != 0 {
                let o = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, one)) as u32 as u64)
                    | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, one)) as u32 as u64) << 32);
                let cand = zz & (o >> 2) & 0x3FFF_FFFF_FFFF_FFFF;
                if cand != 0 {
                    return i + cand.trailing_zeros() as usize;
                }
            }
            i += 62;
        }
        find_start_code_avx2_step30(buf, i, end)
    }
}

/// 32-byte loads stepping by 30; kept for the tail and for `--bench`.
///
/// # Safety
/// `buf[from..end]` must be readable and the CPU must have AVX2.
#[target_feature(enable = "avx2,bmi1")]
pub unsafe fn find_start_code_avx2_step30(buf: *const u8, from: usize, end: usize) -> usize {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    let mut i = from;
    unsafe {
        let zero = _mm256_setzero_si256();
        let one = _mm256_set1_epi8(1);
        while i + 32 <= end {
            let v = _mm256_loadu_si256(buf.add(i) as *const __m256i);
            let z = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, zero)) as u32;
            if z != 0 {
                let o = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, one)) as u32;
                let cand = z & (z >> 1) & (o >> 2) & 0x3FFF_FFFF;
                if cand != 0 {
                    return i + _tzcnt_u32(cand) as usize;
                }
            }
            i += 30;
        }
        find_start_code_scalar(buf, i, end)
    }
}

pub fn pick_scanner() -> FindStartCodeFn {
    if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("bmi1") {
        find_start_code_avx2
    } else {
        find_start_code_scalar
    }
}

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

#[inline]
pub fn is_vcl(t: u8) -> bool {
    (1..=5).contains(&t)
}

/// Stand-in for HEVC VPS in the H.264 type space: 15 (subset SPS) also starts a new AU there.
pub const NAL_VPS: u8 = 15;

/// HEVC NAL type mapped onto the H.264 type the assembler acts on: IDR_W_RADL, IDR_N_LP and CRA
/// are IDR, other VCL types a slice, VPS/SPS/PPS/AUD/prefix SEI their counterparts, the rest 12.
#[inline]
pub fn hevc_class(t: u8) -> u8 {
    match t {
        19..=21 => NAL_IDR,
        0..=31 => NAL_SLICE,
        32 => NAL_VPS,
        33 => NAL_SPS,
        34 => NAL_PPS,
        35 => NAL_AUD,
        39 => NAL_SEI,
        _ => 12,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_codes() {
        let b = [9u8, 0, 0, 1, 0x65, 0, 0, 0, 1, 0x41, 7];
        assert_eq!(find_start_code(&b, 0, b.len()), 1);
        assert_eq!(find_start_code(&b, 2, b.len()), 6);
        assert_eq!(find_start_code(&b, 7, b.len()), b.len());
        assert_eq!(find_start_code(&b, 0, 3), 3);
    }
}
