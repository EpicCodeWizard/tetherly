//! Colour conversion against the presenter's pixel shader math (float, then UNORM8 rounding),
//! plane repacking and scaling.

use gpu_cpu::color::{self, Rgb};
use gpu_cpu::decode::ColorInfo;
use gpu_cpu::scale::{Layout, Scaler};
use gpu_cpu::Planes;

/// `update_color_constants` + psMain of screen-mirror's presenter, chroma point-sampled at the
/// texel (what both paths do for 1:1 output: 4:2:0 chroma is replicated, no interpolation).
fn shader(y: u8, u: u8, v: u8, c: &ColorInfo, height: u32) -> [u8; 3] {
    let (mut kr, mut kb) = (0.2126f64, 0.0722f64);
    if c.matrix == 5 || c.matrix == 6 || (c.matrix == 2 && height < 720) {
        kr = 0.299;
        kb = 0.114;
    }
    let kg = 1.0 - kr - kb;
    let (ys, yo, cs, co) = if c.full_range {
        (1.0, 0.0, 1.0, -128.0 / 255.0)
    } else {
        (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0, -128.0 / 224.0)
    };
    let (a, b, cc, d) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb) * kb / kg, 2.0 * (1.0 - kr) * kr / kg, 2.0 * (1.0 - kb));
    let (yf, uf, vf) = (y as f64 / 255.0, u as f64 / 255.0, v as f64 / 255.0);
    let r = ys * yf + a * cs * vf + (yo + a * co);
    let g = ys * yf - b * cs * uf - cc * cs * vf + (yo - b * co - cc * co);
    let bl = ys * yf + d * cs * uf + (yo + d * co);
    let q = |x: f64| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
    [q(r), q(g), q(bl)]
}

fn test_image(w: usize, h: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut s = 0x9e37_79b9u32;
    let mut rnd = || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s as u8
    };
    let y = (0..w * h).map(|_| rnd()).collect();
    let u = (0..w * h / 4).map(|_| rnd()).collect();
    let v = (0..w * h / 4).map(|_| rnd()).collect();
    (y, u, v)
}

/// `nv12`: through the NV12 kernels instead of the I420 ones.
fn error_vs_shader(c: ColorInfo, nv12: bool) -> (u8, f64, f64) {
    let (w, h) = (256usize, 64usize);
    let (y, u, v) = test_image(w, h);
    let p = Planes { y: &y, u: &u, v: &v, stride_y: w, stride_u: w / 2, stride_v: w / 2, width: w as u32, height: h as u32 };
    let mut out = vec![0u8; w * h * 4];
    match nv12 {
        false => color::i420_to_rgb(&p, &c, Rgb::Bgra, &mut out, w * 4).unwrap(),
        true => {
            let mut nv = vec![0u8; w * h * 3 / 2];
            let (a, b) = nv.split_at_mut(w * h);
            color::i420_to_nv12(&p, a, w, b, w);
            let n = color::Nv12 { y: &nv[..w * h], uv: &nv[w * h..], stride_y: w, stride_uv: w, width: w as u32, height: h as u32 };
            color::nv12_to_rgb(&n, &c, Rgb::Bgra, &mut out, w * 4).unwrap()
        }
    }
    let (mut max, mut sum, mut off) = (0u8, 0u64, 0u64);
    for r in 0..h {
        for x in 0..w {
            // yuvutils clamps limited-range luma below 16 (sub-black) to 16; the shader does not.
            // Encoders keep luma >= 16, so those pixels are left out (see docs/API.md).
            if !c.full_range && y[r * w + x] < 16 {
                continue;
            }
            // shader height decides the matrix: pass the real one (1080) for BT.709 cases
            let want = shader(y[r * w + x], u[(r / 2) * w / 2 + x / 2], v[(r / 2) * w / 2 + x / 2], &c, 1080);
            let o = &out[(r * w + x) * 4..];
            for (k, &wv) in [o[2], o[1], o[0]].iter().zip(want.iter()) {
                let d = k.abs_diff(wv);
                max = max.max(d);
                sum += d as u64;
                off += (d != 0) as u64;
            }
            assert_eq!(o[3], 255);
        }
    }
    let n = (w * h * 3) as f64 * if c.full_range { 1.0 } else { 240.0 / 256.0 };
    (max, sum as f64 / n, off as f64 / n)
}

#[test]
fn bt709_limited_close_to_shader() {
    let c = ColorInfo { full_range: false, matrix: 1, primaries: 1, transfer: 1 };
    let (max, mean, off) = error_vs_shader(c, false);
    eprintln!("BT.709 limited, I420: max {max}, mean {mean:.4}, {:.2}% of values differ", off * 100.0);
    assert!(max <= 2 && mean < 0.5, "max {max} mean {mean}");
    let (max, mean, off) = error_vs_shader(c, true);
    eprintln!("BT.709 limited, NV12: max {max}, mean {mean:.4}, {:.2}% of values differ", off * 100.0);
    assert!(max <= 2 && mean < 0.5);
}

#[test]
fn bt709_full_close_to_shader() {
    let c = ColorInfo { full_range: true, matrix: 1, primaries: 1, transfer: 1 };
    let (max, mean, off) = error_vs_shader(c, true);
    eprintln!("BT.709 full, Balanced: max {max}, mean {mean:.4}, {:.2}% differ", off * 100.0);
    assert!(max <= 2 && mean < 0.5);
}

#[test]
fn bt601_limited_close_to_shader() {
    let c = ColorInfo { full_range: false, matrix: 6, primaries: 6, transfer: 6 };
    let (max, mean, off) = error_vs_shader(c, true);
    eprintln!("BT.601 limited, Balanced: max {max}, mean {mean:.4}, {:.2}% differ", off * 100.0);
    assert!(max <= 2 && mean < 0.5);
}

#[test]
fn nv12_and_i420_paths_agree() {
    let (w, h) = (130usize, 66usize); // odd chroma width, unaligned rows
    let (y, u, v) = test_image(w, h);
    let p = Planes { y: &y, u: &u, v: &v, stride_y: w, stride_u: w / 2, stride_v: w / 2, width: w as u32, height: h as u32 };
    let mut nv = vec![0u8; w * h * 3 / 2];
    let (ny, nuv) = nv.split_at_mut(w * h);
    color::i420_to_nv12(&p, ny, w, nuv, w);
    for r in 0..h / 2 {
        for x in 0..w / 2 {
            assert_eq!(nuv[r * w + 2 * x], u[r * w / 2 + x]);
            assert_eq!(nuv[r * w + 2 * x + 1], v[r * w / 2 + x]);
        }
    }
    let c = ColorInfo { full_range: false, matrix: 1, primaries: 1, transfer: 1 };
    let mut a = vec![0u8; w * h * 4];
    let mut b = vec![0u8; w * h * 4];
    color::i420_to_rgb(&p, &c, Rgb::Bgra, &mut a, w * 4).unwrap();
    let n = color::Nv12 { y: &nv[..w * h], uv: &nv[w * h..], stride_y: w, stride_uv: w, width: w as u32, height: h as u32 };
    color::nv12_to_rgb(&n, &c, Rgb::Bgra, &mut b, w * 4).unwrap();
    assert_eq!(a, b);
}

#[test]
fn interleave_all_lengths() {
    for n in 0..100 {
        let u: Vec<u8> = (0..n).map(|i| i as u8).collect();
        let v: Vec<u8> = (0..n).map(|i| 200 - i as u8).collect();
        let mut d = vec![0u8; 2 * n];
        color::interleave(&u, &v, &mut d);
        for i in 0..n {
            assert_eq!((d[2 * i], d[2 * i + 1]), (u[i], v[i]));
        }
    }
}

#[test]
fn box_downscale_is_the_footprint_average() {
    let (w, h) = (64u32, 32u32);
    let src: Vec<u8> = (0..w * h).map(|i| ((i * 37) % 256) as u8).collect();
    let mut dst = vec![0u8; (w / 2 * h / 2) as usize];
    Scaler::new().scale(Layout::Gray, &src, w, h, &mut dst, w / 2, h / 2, None).unwrap();
    for r in 0..h / 2 {
        for x in 0..w / 2 {
            let s = |rr: u32, xx: u32| src[(rr * w + xx) as usize] as u32;
            let avg = (s(2 * r, 2 * x) + s(2 * r, 2 * x + 1) + s(2 * r + 1, 2 * x) + s(2 * r + 1, 2 * x + 1)) as f64 / 4.0;
            let got = dst[(r * w / 2 + x) as usize] as f64;
            assert!((got - avg).abs() <= 1.0, "({x},{r}) {got} vs {avg}");
        }
    }
}

#[test]
fn hairline_keeps_its_weight_when_downscaled() {
    // a 1 px dark line on white, 1284 -> 430 wide: every output column it touches must darken,
    // and the total darkness must be preserved (no aliasing: never vanishes)
    let (w, h) = (1284u32, 8u32);
    for col in [100u32, 101, 102] {
        let mut src = vec![255u8; (w * h) as usize];
        for r in 0..h {
            src[(r * w + col) as usize] = 0;
        }
        let mut dst = vec![0u8; (430 * h) as usize];
        Scaler::new().scale(Layout::Gray, &src, w, h, &mut dst, 430, h, None).unwrap();
        let loss: u32 = dst[..430].iter().map(|&p| 255 - p as u32).sum();
        let want = 255.0 * 430.0 / 1284.0;
        assert!((loss as f64 - want).abs() < want * 0.1, "column {col}: darkness {loss} vs {want:.0}");
    }
}
