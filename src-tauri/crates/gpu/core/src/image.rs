//! Image and audio jobs a backend may accelerate ([`crate::Job::ColorConvert`],
//! [`crate::Job::Scale`], [`crate::Job::ImageCodec`], [`crate::Job::Audio`]). Every method has
//! a default that says "not supported", so a backend implements only what it does; callers go
//! through `gpu::image`, which picks the backend and falls back to the CPU.
//! New jobs are added here as default methods (owned by the image/audio work, see API.md).

/// Pixel layouts the jobs exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Bgra8,
    Rgba8,
    /// Y plane then interleaved UV at half resolution.
    Nv12,
    /// Y, U, V planes, chroma at half resolution.
    I420,
}

impl PixelFormat {
    /// Bytes of a tightly packed `w`x`h` image.
    pub fn bytes(self, w: u32, h: u32) -> usize {
        let (w, h) = (w as usize, h as usize);
        match self {
            PixelFormat::Bgra8 | PixelFormat::Rgba8 => w * h * 4,
            PixelFormat::Nv12 | PixelFormat::I420 => w * h + 2 * w.div_ceil(2) * h.div_ceil(2),
        }
    }
}

/// A borrowed image; `stride` is the first plane's row pitch in bytes, chroma planes follow
/// the first plane tightly (`stride * h`).
#[derive(Clone, Copy, Debug)]
pub struct ImageRef<'a> {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: &'a [u8],
}

#[derive(Debug)]
pub struct ImageMut<'a> {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: &'a mut [u8],
}

/// Resampling filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    #[default]
    Bilinear,
    /// Area average (downscaling).
    Box,
    Lanczos3,
}

/// YUV signal description for conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Yuv {
    pub full_range: bool,
    /// matrix_coefficients (1 = BT.709, 5/6 = BT.601).
    pub matrix: u8,
}

pub trait ImageOps: Sync {
    /// Scales `src` into `dst` (same format).
    fn scale(&self, src: ImageRef<'_>, dst: &mut ImageMut<'_>, filter: Filter) -> Result<(), String> {
        let _ = (src, dst, filter);
        Err("scale not supported".into())
    }

    /// Converts between formats (YUV <-> RGB uses `yuv`), same size.
    fn convert(&self, src: ImageRef<'_>, dst: &mut ImageMut<'_>, yuv: Yuv) -> Result<(), String> {
        let _ = (src, dst, yuv);
        Err("convert not supported".into())
    }

    /// Decodes a JPEG into packed `format` (Bgra8 or Rgba8): (pixels, width, height).
    fn jpeg_decode(&self, data: &[u8], format: PixelFormat) -> Result<(Vec<u8>, u32, u32), String> {
        let _ = (data, format);
        Err("JPEG decode not supported".into())
    }

    /// Encodes packed Bgra8 or Rgba8 pixels at `quality` (1-100, 4:2:0).
    fn jpeg_encode(&self, src: ImageRef<'_>, quality: u8) -> Result<Vec<u8>, String> {
        let _ = (src, quality);
        Err("JPEG encode not supported".into())
    }
}
