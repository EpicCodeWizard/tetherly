//! Sample conversion between the wire formats and float32, and channel mapping.

use crate::wire;

pub fn to_float(input: &[u8], fmt: u8, samples: u32, out: &mut [f32]) {
    let n = samples as usize;
    match fmt {
        wire::F32 => {
            for (o, c) in out[..n].iter_mut().zip(input.chunks_exact(4)) {
                *o = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            }
        }
        wire::S16 => {
            for (o, c) in out[..n].iter_mut().zip(input.chunks_exact(2)) {
                *o = i16::from_le_bytes([c[0], c[1]]) as f32 * (1.0 / 32768.0);
            }
        }
        wire::S24 => {
            for (o, b) in out[..n].iter_mut().zip(input.chunks_exact(3)) {
                let v =
                    (((b[0] as u32) << 8 | (b[1] as u32) << 16 | (b[2] as u32) << 24) as i32) >> 8;
                *o = v as f32 * (1.0 / 8388608.0);
            }
        }
        wire::S32 => {
            for (o, c) in out[..n].iter_mut().zip(input.chunks_exact(4)) {
                let v = i32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                *o = (v as f64 * (1.0 / 2147483648.0)) as f32;
            }
        }
        _ => out[..n].fill(0.0),
    }
}

#[inline]
pub fn to_s16(x: f32) -> i16 {
    let mut v = x * 32768.0;
    v = v.clamp(-32768.0, 32767.0);
    (if v >= 0.0 { v + 0.5 } else { v - 0.5 }) as i16
}

/// Mono fans out, many to mono averages, otherwise 1:1 with extra outputs silent.
#[inline]
pub fn map_frame(src: &[f32], src_ch: u32, dst: &mut [f32], dst_ch: u32) {
    let (sc, dc) = (src_ch as usize, dst_ch as usize);
    if sc == dc {
        dst[..dc].copy_from_slice(&src[..dc]);
    } else if sc == 1 {
        dst[..dc].fill(src[0]);
    } else if dc == 1 {
        let s: f32 = src[..sc].iter().sum();
        dst[0] = s / sc as f32;
    } else {
        for c in 0..dc {
            dst[c] = if c < sc { src[c] } else { 0.0 };
        }
    }
}
