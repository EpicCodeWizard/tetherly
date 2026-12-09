//! Colour conversion and plane repacking on the CPU: yuvutils-rs (AVX2 kernels picked at run
//! time) for YUV to RGB, own AVX2 for I420 to NV12.
//!
//! Matrix and range follow the presenter's pixel shader (`update_color_constants` in
//! screen-mirror's presenter): BT.709 unless the stream says BT.601 (matrix 5 or 6, or
//! unspecified below 720 lines); full or limited range as signalled.

use crate::decode::{ColorInfo, Planes};
use yuvutils_rs::{
    YuvBiPlanarImage, YuvConversionMode, YuvPlanarImage, YuvRange, YuvStandardMatrix,
};

/// The shader's matrix choice for a picture of `height` lines.
pub fn matrix_for(c: &ColorInfo, height: u32) -> YuvStandardMatrix {
    if c.matrix == 5 || c.matrix == 6 || (c.matrix == 2 && height != 0 && height < 720) {
        YuvStandardMatrix::Bt601
    } else {
        YuvStandardMatrix::Bt709
    }
}

fn range(c: &ColorInfo) -> YuvRange {
    if c.full_range {
        YuvRange::Full
    } else {
        YuvRange::Limited
    }
}

fn planar<'a>(p: &Planes<'a>) -> YuvPlanarImage<'a, u8> {
    YuvPlanarImage {
        y_plane: p.y,
        y_stride: p.stride_y as u32,
        u_plane: p.u,
        u_stride: p.stride_u as u32,
        v_plane: p.v,
        v_stride: p.stride_v as u32,
        width: p.width,
        height: p.height,
    }
}

/// An NV12 picture in memory (Y plane, interleaved UV plane at half height).
#[derive(Clone, Copy, Debug)]
pub struct Nv12<'a> {
    pub y: &'a [u8],
    pub uv: &'a [u8],
    pub stride_y: usize,
    pub stride_uv: usize,
    pub width: u32,
    pub height: u32,
}

fn biplanar<'a>(p: &Nv12<'a>) -> YuvBiPlanarImage<'a, u8> {
    YuvBiPlanarImage {
        y_plane: p.y,
        y_stride: p.stride_y as u32,
        uv_plane: p.uv,
        uv_stride: p.stride_uv as u32,
        width: p.width,
        height: p.height,
    }
}

/// Output pixel layout of the RGB conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rgb {
    /// B, G, R, 255 (DXGI_FORMAT_B8G8R8A8_UNORM).
    Bgra,
    Rgba,
    Rgb,
    Bgr,
}

impl Rgb {
    pub fn bytes(self) -> usize {
        match self {
            Rgb::Bgra | Rgb::Rgba => 4,
            Rgb::Rgb | Rgb::Bgr => 3,
        }
    }
}


fn i420_rgb(img: &YuvPlanarImage<u8>, c: &ColorInfo, m: YuvStandardMatrix, out: Rgb, dst: &mut [u8], stride: usize) -> Result<(), String> {
    let (r, s) = (range(c), stride as u32);
    match out {
        Rgb::Bgra => yuvutils_rs::yuv420_to_bgra(img, dst, s, r, m),
        Rgb::Rgba => yuvutils_rs::yuv420_to_rgba(img, dst, s, r, m),
        Rgb::Rgb => yuvutils_rs::yuv420_to_rgb(img, dst, s, r, m),
        Rgb::Bgr => yuvutils_rs::yuv420_to_bgr(img, dst, s, r, m),
    }
    .map_err(|e| format!("I420 to {out:?}: {e:?}"))
}

/// I420 (a decoded picture) to packed RGB; `dst` holds `stride * height` bytes. Planar input
/// always runs the 13-bit (Balanced) kernels.
pub fn i420_to_rgb(p: &Planes, c: &ColorInfo, out: Rgb, dst: &mut [u8], stride: usize) -> Result<(), String> {
    i420_rgb(&planar(p), c, matrix_for(c, p.height), out, dst, stride)
}

/// Rows `r0..r1` (even) of [`i420_to_rgb`], for splitting one picture across threads; `dst`
/// starts at row `r0`.
pub fn i420_to_rgb_rows(p: &Planes, c: &ColorInfo, out: Rgb, dst: &mut [u8], stride: usize, r0: u32, r1: u32) -> Result<(), String> {
    debug_assert!(r0.is_multiple_of(2) && r1 > r0);
    let r1 = r1.min(p.height);
    let (a, b) = (r0 as usize, (r0 / 2) as usize);
    let part = Planes { y: &p.y[a * p.stride_y..], u: &p.u[b * p.stride_u..], v: &p.v[b * p.stride_v..], height: r1 - r0, ..*p };
    // the matrix follows the whole picture's height
    i420_rgb(&planar(&part), c, matrix_for(c, p.height), out, dst, stride)
}

/// NV12 to packed RGB (13-bit kernels; yuvutils' 6-bit Fast mode wraps around on some inputs
/// and is not used).
pub fn nv12_to_rgb(p: &Nv12, c: &ColorInfo, out: Rgb, dst: &mut [u8], stride: usize) -> Result<(), String> {
    // yuvutils 0.8 wants the UV plane exactly `chroma width * rows` long: repack a padded one
    let (cw, ch) = (p.width.div_ceil(2) as usize * 2, p.height.div_ceil(2) as usize);
    let tight;
    let uv = if p.stride_uv == cw {
        p.uv.get(..cw * ch).ok_or("NV12: UV plane too small")?
    } else {
        if p.uv.len() < (ch - 1) * p.stride_uv + cw {
            return Err("NV12: UV plane too small".into());
        }
        tight = (0..ch).flat_map(|r| &p.uv[r * p.stride_uv..r * p.stride_uv + cw]).copied().collect::<Vec<u8>>();
        &tight[..]
    };
    let img = biplanar(&Nv12 { uv, stride_uv: cw, ..*p });
    let (r, m, mode, s) = (range(c), matrix_for(c, p.height), YuvConversionMode::Balanced, stride as u32);
    match out {
        Rgb::Bgra => yuvutils_rs::yuv_nv12_to_bgra(&img, dst, s, r, m, mode),
        Rgb::Rgba => yuvutils_rs::yuv_nv12_to_rgba(&img, dst, s, r, m, mode),
        Rgb::Rgb => yuvutils_rs::yuv_nv12_to_rgb(&img, dst, s, r, m, mode),
        Rgb::Bgr => yuvutils_rs::yuv_nv12_to_bgr(&img, dst, s, r, m, mode),
    }
    .map_err(|e| format!("NV12 to {out:?}: {e:?}"))
}
/// I420 to NV12 (the layout D3D11 video textures, the presenter and the camera's IPC slot
/// use). Lossless. Rows past the source are not touched.
pub fn i420_to_nv12(p: &Planes, dst_y: &mut [u8], stride_y: usize, dst_uv: &mut [u8], stride_uv: usize) {
    let (w, h) = (p.width as usize, p.height as usize);
    for r in 0..h {
        dst_y[r * stride_y..r * stride_y + w].copy_from_slice(&p.y[r * p.stride_y..r * p.stride_y + w]);
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for r in 0..ch {
        let u = &p.u[r * p.stride_u..r * p.stride_u + cw];
        let v = &p.v[r * p.stride_v..r * p.stride_v + cw];
        interleave(u, v, &mut dst_uv[r * stride_uv..r * stride_uv + 2 * cw]);
    }
}

/// `d[2i] = u[i]`, `d[2i + 1] = v[i]`.
pub fn interleave(u: &[u8], v: &[u8], d: &mut [u8]) {
    let n = u.len().min(v.len()).min(d.len() / 2);
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        i = unsafe { interleave_avx2(u.as_ptr(), v.as_ptr(), d.as_mut_ptr(), n) };
    }
    while i < n {
        d[2 * i] = u[i];
        d[2 * i + 1] = v[i];
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn interleave_avx2(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
    use std::arch::x86_64::*;
    let mut i = 0;
    while i + 32 <= n {
        let a = _mm256_loadu_si256(u.add(i) as *const __m256i);
        let b = _mm256_loadu_si256(v.add(i) as *const __m256i);
        let lo = _mm256_unpacklo_epi8(a, b);
        let hi = _mm256_unpackhi_epi8(a, b);
        // unpack works per 128-bit lane: put the lanes back in order
        _mm256_storeu_si256(d.add(2 * i) as *mut __m256i, _mm256_permute2x128_si256(lo, hi, 0x20));
        _mm256_storeu_si256(d.add(2 * i + 32) as *mut __m256i, _mm256_permute2x128_si256(lo, hi, 0x31));
        i += 32;
    }
    i
}