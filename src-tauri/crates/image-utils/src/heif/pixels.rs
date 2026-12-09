//! Decoded tiles to clipboard pixels: NV12 to BGRA through gpu's ImageOps, then crop, rotation
//! and mirror straight into a bottom-up CF_DIB.

use super::container::{Image, Transform};
use super::decode::Grid;
use gpu::image_ops::{ImageMut, ImageOps, ImageRef, PixelFormat, Yuv};
use gpu::{Job, Pref};

/// The first backend under `pref` with image jobs, else the CPU's (every job has a CPU path).
pub fn image_ops(pref: Pref) -> Result<(&'static dyn ImageOps, &'static str), String> {
    for p in [pref, Pref::Cpu] {
        for b in gpu::candidates(Job::ColorConvert, p) {
            if let Some(ops) = b.image() {
                return Ok((ops, b.info().name));
            }
        }
    }
    Err("no backend converts colour".into())
}

/// Width of the rows [`to_bgra`] returns: the picture's, rounded up to even for NV12's chroma.
pub fn bgra_width(grid: &Grid, img: &Image) -> usize {
    (img.width as usize).next_multiple_of(2).min(grid.stride())
}

/// NV12 tiles to BGRA rows [`bgra_width`] wide, one ImageOps call per tile row, in parallel;
/// only tile rows inside `img.height`. The padding columns of the right tiles are not converted.
pub fn to_bgra(grid: &Grid, img: &Image, yuv: Yuv, ops: &dyn ImageOps, workers: &super::Workers) -> Result<Vec<u8>, String> {
    let w = bgra_width(grid, img);
    let th = grid.tile_h as usize;
    let rows = (img.height as usize).div_ceil(th);
    let band = w * 4 * th;
    let mut out = Vec::with_capacity(band * rows);
    // every byte is written by the conversion
    #[allow(clippy::uninit_vec)]
    unsafe {
        out.set_len(band * rows)
    };
    let block = grid.block();
    let stride = grid.stride();
    std::thread::scope(|s| {
        let grid = &grid;
        let hs: Vec<_> = out
            .chunks_mut(band)
            .enumerate()
            .map(|(r, dst)| {
                let src = &grid.data[r * block..(r + 1) * block];
                s.spawn(move || {
                    workers.place();
                    let src = ImageRef { format: PixelFormat::Nv12, width: w as u32, height: th as u32, stride, data: src };
                    let mut dst = ImageMut { format: PixelFormat::Bgra8, width: w as u32, height: th as u32, stride: w * 4, data: dst };
                    ops.convert(src, &mut dst, yuv)
                })
            })
            .collect();
        hs.into_iter().try_for_each(|h| h.join().unwrap_or_else(|_| Err("convert thread panicked".into())))
    })?;
    Ok(out)
}

/// Output pixel (x, y) -> source pixel: `src = (ax x + bx y + cx, ay x + by y + cy)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Map {
    ax: i64,
    bx: i64,
    cx: i64,
    ay: i64,
    by: i64,
    cy: i64,
}

impl Map {
    /// Composes with `x = fx(x', y')`, `y = fy(x', y')` given as a map of its own.
    fn then(self, t: Map) -> Map {
        Map {
            ax: self.ax * t.ax + self.bx * t.ay,
            bx: self.ax * t.bx + self.bx * t.by,
            cx: self.ax * t.cx + self.bx * t.cy + self.cx,
            ay: self.ay * t.ax + self.by * t.ay,
            by: self.ay * t.bx + self.by * t.by,
            cy: self.ay * t.cx + self.by * t.cy + self.cy,
        }
    }
}

const ID: Map = Map { ax: 1, bx: 0, cx: 0, ay: 0, by: 1, cy: 0 };

/// The output size and the map from output to source pixels.
fn plan(w: u32, h: u32, transforms: &[Transform]) -> (u32, u32, Map) {
    let (mut w, mut h, mut m) = (w as i64, h as i64, ID);
    for t in transforms {
        match *t {
            Transform::Crop(l, tp, cw, ch) => {
                m = m.then(Map { cx: l as i64, cy: tp as i64, ..ID });
                (w, h) = (cw as i64, ch as i64);
            }
            Transform::Rotate(q) => {
                for _ in 0..q {
                    // anticlockwise: old x = w - 1 - y', old y = x'
                    m = m.then(Map { ax: 0, bx: -1, cx: w - 1, ay: 1, by: 0, cy: 0 });
                    (w, h) = (h, w);
                }
            }
            Transform::Mirror(true) => m = m.then(Map { ax: -1, cx: w - 1, ..ID }),
            Transform::Mirror(false) => m = m.then(Map { by: -1, cy: h - 1, ..ID }),
        }
    }
    (w as u32, h as u32, m)
}

pub const DIB_HEADER: usize = 40;

fn dib_header(dib: &mut [u8], width: u32, height: u32) {
    let size = width as usize * height as usize * 4;
    dib[..DIB_HEADER].fill(0);
    dib[0..4].copy_from_slice(&40i32.to_le_bytes());
    dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(height as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1i16.to_le_bytes());
    dib[14..16].copy_from_slice(&32i16.to_le_bytes());
    dib[20..24].copy_from_slice(&(size as i32).to_le_bytes());
    dib[24..28].copy_from_slice(&3780i32.to_le_bytes());
    dib[28..32].copy_from_slice(&3780i32.to_le_bytes());
}

/// BGRA rows of `src_w` to a packed bottom-up 32-bit CF_DIB (the layout `image::to_packed_dib`
/// writes) with `transforms` applied, in parallel bands of rows.
pub fn to_dib(src: &[u8], src_w: u32, src_h: u32, transforms: &[Transform], workers: &super::Workers) -> (Vec<u8>, u32, u32) {
    let (ow, oh, m) = plan(src_w, src_h, transforms);
    let row = ow as usize * 4;
    let mut dib = Vec::with_capacity(DIB_HEADER + row * oh as usize);
    // every byte is written below
    #[allow(clippy::uninit_vec)]
    unsafe {
        dib.set_len(DIB_HEADER + row * oh as usize)
    };
    dib_header(&mut dib, ow, oh);
    let sstride = src_w as i64 * 4;
    let threads = workers.threads.max(1);
    // bands of whole 64-row blocks
    let band_rows = (oh as usize).div_ceil(threads).div_ceil(64).max(1) * 64;
    let px = &mut dib[DIB_HEADER..];
    std::thread::scope(|s| {
        for (bi, band) in px.chunks_mut(band_rows * row).enumerate() {
            s.spawn(move || {
                workers.place();
                let k0 = bi * band_rows;
                let n = band.len() / row;
                // dib row k is output row oh - 1 - k
                let src_at = |x: i64, y: i64| -> i64 { (m.ax * x + m.bx * y + m.cx) * 4 + (m.ay * x + m.by * y + m.cy) * sstride };
                if m.ax == 1 && m.bx == 0 && m.ay == 0 && m.by == 1 {
                    for k in 0..n {
                        let y = oh as i64 - 1 - (k0 + k) as i64;
                        let o = src_at(0, y) as usize;
                        band[k * row..(k + 1) * row].copy_from_slice(&src[o..o + row]);
                    }
                    return;
                }
                let dx = m.ax * 4 + m.ay * sstride;
                for kb in (0..n).step_by(64) {
                    for xb in (0..ow as i64).step_by(64) {
                        let xe = (xb + 64).min(ow as i64);
                        for k in kb..(kb + 64).min(n) {
                            let y = oh as i64 - 1 - (k0 + k) as i64;
                            let mut o = src_at(xb, y);
                            let d = &mut band[k * row + xb as usize * 4..k * row + xe as usize * 4];
                            for p in d.chunks_exact_mut(4) {
                                // the map keeps every source offset inside src
                                p.copy_from_slice(&src[o as usize..o as usize + 4]);
                                o += dx;
                            }
                        }
                    }
                }
            });
        }
    });
    (dib, ow, oh)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(w: u32, h: u32) -> Vec<u8> {
        (0..w * h).flat_map(|i| [(i % 251) as u8, (i / 251) as u8, (i % 7) as u8, 255]).collect()
    }

    // reference: the transforms on a pixel grid, one at a time
    fn reference(px: &[u8], w: u32, h: u32, ts: &[Transform]) -> (Vec<u32>, u32, u32) {
        let mut g: Vec<u32> = px.chunks_exact(4).map(|p| u32::from_le_bytes(p.try_into().unwrap())).collect();
        let (mut w, mut h) = (w as usize, h as usize);
        for t in ts {
            let mut n = Vec::new();
            match *t {
                Transform::Crop(l, tp, cw, ch) => {
                    for y in 0..ch as usize {
                        for x in 0..cw as usize {
                            n.push(g[(y + tp as usize) * w + x + l as usize]);
                        }
                    }
                    (w, h) = (cw as usize, ch as usize);
                }
                Transform::Rotate(q) => {
                    for _ in 0..q {
                        // anticlockwise: top row becomes the left column, bottom-up
                        let mut r = vec![0; w * h];
                        for y in 0..h {
                            for x in 0..w {
                                r[(w - 1 - x) * h + y] = g[y * w + x];
                            }
                        }
                        g = r;
                        (w, h) = (h, w);
                    }
                    n = g.clone();
                }
                Transform::Mirror(lr) => {
                    for y in 0..h {
                        for x in 0..w {
                            n.push(if lr { g[y * w + w - 1 - x] } else { g[(h - 1 - y) * w + x] });
                        }
                    }
                }
            }
            g = n;
        }
        (g, w as u32, h as u32)
    }

    #[test]
    fn transforms_match_the_reference() {
        let (w, h) = (131, 77);
        let px = src(w, h);
        let cases: Vec<Vec<Transform>> = vec![
            vec![],
            vec![Transform::Rotate(1)],
            vec![Transform::Rotate(2)],
            vec![Transform::Rotate(3)],
            vec![Transform::Mirror(true)],
            vec![Transform::Mirror(false)],
            vec![Transform::Crop(3, 5, 100, 60)],
            vec![Transform::Crop(3, 5, 100, 60), Transform::Rotate(3), Transform::Mirror(true)],
            vec![Transform::Rotate(1), Transform::Crop(5, 1, 70, 120), Transform::Mirror(false)],
        ];
        for ts in cases {
            for threads in [1, 3] {
                let (dib, ow, oh) = to_dib(&px, w, h, &ts, &super::super::Workers { threads, cpus: Vec::new() });
                let (want, rw, rh) = reference(&px, w, h, &ts);
                assert_eq!((ow, oh), (rw, rh), "{ts:?}");
                for y in 0..oh as usize {
                    for x in 0..ow as usize {
                        let o = DIB_HEADER + ((oh as usize - 1 - y) * ow as usize + x) * 4;
                        assert_eq!(u32::from_le_bytes(dib[o..o + 4].try_into().unwrap()), want[y * ow as usize + x], "{ts:?} at {x},{y}");
                    }
                }
            }
        }
    }
}
