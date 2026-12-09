//! Scaling on the CPU with fast_image_resize (AVX2 convolution, run-time dispatch).
//!
//! Downscale uses a box filter: every output pixel averages its whole source footprint, as the
//! presenter's footprint filter does (so 1-pixel iOS hairlines keep their weight). Upscale uses
//! bilinear, the shader's single tap.

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

/// Pixel layout of a plane to scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// One byte per pixel (a Y, U or V plane).
    Gray,
    /// Two bytes (NV12's UV plane).
    Uv,
    /// Four bytes (BGRA / RGBA; alpha is not premultiplied, it is scaled like a colour).
    Rgba,
}

impl Layout {
    fn pixel(self) -> PixelType {
        match self {
            Layout::Gray => PixelType::U8,
            Layout::Uv => PixelType::U8x2,
            Layout::Rgba => PixelType::U8x4,
        }
    }
    pub fn bytes(self) -> usize {
        match self {
            Layout::Gray => 1,
            Layout::Uv => 2,
            Layout::Rgba => 4,
        }
    }
}

/// The filter the presenter's shader would use for this size change.
pub fn presenter_alg(sw: u32, sh: u32, dw: u32, dh: u32) -> ResizeAlg {
    if dw < sw || dh < sh {
        ResizeAlg::Convolution(FilterType::Box)
    } else {
        ResizeAlg::Convolution(FilterType::Bilinear)
    }
}

/// Keeps the resizer's coefficient caches and scratch buffers between frames.
pub struct Scaler {
    r: Resizer,
}

impl Default for Scaler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scaler {
    pub fn new() -> Self {
        Scaler { r: Resizer::new() }
    }

    /// Scales a tightly packed plane (`src` = `sw * sh * bytes`, `dst` = `dw * dh * bytes`).
    #[allow(clippy::too_many_arguments)]
    pub fn scale(
        &mut self,
        layout: Layout,
        src: &[u8],
        sw: u32,
        sh: u32,
        dst: &mut [u8],
        dw: u32,
        dh: u32,
        alg: Option<ResizeAlg>,
    ) -> Result<(), String> {
        let pt = layout.pixel();
        let s = ImageRef::new(sw, sh, src, pt).map_err(|e| format!("source: {e:?}"))?;
        let mut d = Image::from_slice_u8(dw, dh, dst, pt).map_err(|e| format!("destination: {e:?}"))?;
        let opt = ResizeOptions::new().resize_alg(alg.unwrap_or_else(|| presenter_alg(sw, sh, dw, dh)));
        self.r.resize(&s, &mut d, &opt).map_err(|e| format!("resize: {e:?}"))
    }

    /// NV12 to a smaller (or larger) NV12, both tightly packed; width and height even.
    #[allow(clippy::too_many_arguments)]
    pub fn scale_nv12(
        &mut self,
        y: &[u8],
        uv: &[u8],
        sw: u32,
        sh: u32,
        dy: &mut [u8],
        duv: &mut [u8],
        dw: u32,
        dh: u32,
    ) -> Result<(), String> {
        self.scale(Layout::Gray, y, sw, sh, dy, dw, dh, None)?;
        self.scale(Layout::Uv, uv, sw / 2, sh / 2, duv, dw / 2, dh / 2, Some(presenter_alg(sw, sh, dw, dh)))
    }
}
