//! The gpu-core contract: [`BACKEND`] (`Backend`, kind `Cpu`, id "cpu"), its `FrameDecoder`
//! and its `ImageOps`.

use crate::color::{self, Nv12, Rgb};
use crate::decode::{ColorInfo, Codec, DecodeOptions, Decoder, OwnedFrame};
use crate::scale::{Layout, Scaler};
use crate::Planes;
use fast_image_resize::{FilterType, ResizeAlg};
use gpu_core::hw::{self, CpuFrame, FrameDecoder, KeptFrame};
use gpu_core::image::{Filter, ImageMut, ImageOps, ImageRef, PixelFormat, Yuv};
use gpu_core::{Backend, BackendInfo, Job, Kind};
use std::cell::RefCell;
use yuvutils_rs::{BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvPlanarImageMut, YuvRange};

pub struct CpuBackend;

pub static BACKEND: CpuBackend = CpuBackend;

static INFO: BackendInfo = BackendInfo { id: "cpu", name: "CPU", kind: Kind::Cpu };

impl Backend for CpuBackend {
    fn info(&self) -> &'static BackendInfo {
        &INFO
    }

    fn probe(&self) -> Result<(), String> {
        Ok(())
    }

    fn can(&self, job: Job) -> Result<(), String> {
        match job {
            Job::H264Decode | Job::HevcDecode | Job::ColorConvert | Job::Scale => Ok(()),
            // JPEG is in crate::jpeg; ImageOps has no codec methods yet
            Job::ImageCodec => Ok(()),
            // decoded pictures are already in host memory; D3D11 upload is crate::present
            Job::ReadbackToCpu | Job::CopyToD3d11 | Job::SharedTexture => {
                Err(format!("CPU: {} is a GPU device job (pictures are in host memory; see gpu_cpu::present)", job.name()))
            }
            Job::Audio => Err("CPU: audio not supported".into()),
        }
    }

    fn report(&self, _ordinal: u32, job: Job, _shared: bool) -> Result<String, String> {
        self.can(job).map(|()| crate::describe())
    }

    fn image(&self) -> Option<&'static dyn ImageOps> {
        Some(&IMAGE)
    }

    fn frame_decoder(&self, codec: hw::Codec) -> Result<Box<dyn FrameDecoder>, String> {
        let c = match codec {
            hw::Codec::H264 => Codec::H264,
            hw::Codec::Hevc => Codec::Hevc,
        };
        Ok(Box::new(CpuFrameDecoder::new(c)?))
    }
}

/// libavcodec behind the `FrameDecoder` contract: Annex B in, I420 out (libavcodec's pooled
/// buffers, no copy; [`FrameDecoder::decode_kept`] keeps them by reference).
pub struct CpuFrameDecoder {
    d: Decoder,
    /// The last picture (dropped at the next decode unless kept).
    last: Option<Kept>,
    /// Parameter sets waiting for the next access unit: H.264 refuses a packet without a picture.
    params: Vec<u8>,
}

/// A decoded picture by reference.
struct Kept {
    f: OwnedFrame,
    key: bool,
}

impl KeptFrame for Kept {
    fn frame(&self) -> CpuFrame<'_> {
        let (p, c) = (self.f.planes(), self.f.color());
        CpuFrame {
            width: p.width,
            height: p.height,
            y: p.y,
            y_stride: p.stride_y,
            uv: p.u,
            uv_stride: p.stride_u,
            v: Some(p.v),
            full_range: c.full_range,
            matrix: c.matrix,
            intra: self.key,
        }
    }
}

impl CpuFrameDecoder {
    pub fn new(codec: Codec) -> Result<Self, String> {
        Ok(CpuFrameDecoder { d: Decoder::new(codec, DecodeOptions::default())?, last: None, params: Vec::new() })
    }

    fn next(&mut self, annexb: &[u8]) -> Result<Option<Kept>, String> {
        self.last = None;
        let f = if self.params.is_empty() {
            self.d.decode(annexb, 0)?
        } else {
            let mut au = std::mem::take(&mut self.params);
            au.extend_from_slice(annexb);
            self.d.decode(&au, 0)?
        };
        let Some(f) = f else { return Ok(None) };
        let key = f.key();
        let f = f.take();
        let p = f.planes();
        if p.stride_u != p.stride_v {
            return Err("I420 with different U and V strides".into());
        }
        Ok(Some(Kept { f, key }))
    }
}

impl FrameDecoder for CpuFrameDecoder {
    fn params(&mut self, annexb: &[u8]) -> Result<(), String> {
        self.params.extend_from_slice(annexb);
        Ok(())
    }

    fn decode(&mut self, annexb: &[u8]) -> Result<Option<CpuFrame<'_>>, String> {
        self.last = self.next(annexb)?;
        Ok(self.last.as_ref().map(|k| k.frame()))
    }

    fn decode_kept(&mut self, annexb: &[u8]) -> Option<Result<Option<Box<dyn KeptFrame>>, String>> {
        Some(self.next(annexb).map(|k| k.map(|k| Box::new(k) as Box<dyn KeptFrame>)))
    }

    fn name(&self) -> String {
        crate::describe()
    }
}

pub struct CpuImage;

pub static IMAGE: CpuImage = CpuImage;

thread_local! {
    static SCALER: RefCell<Scaler> = RefCell::new(Scaler::new());
}

fn info(y: Yuv) -> ColorInfo {
    ColorInfo { full_range: y.full_range, matrix: y.matrix, primaries: 2, transfer: 2 }
}

/// Chroma plane geometry of an ImageRef/ImageMut: (chroma rows, U/UV stride, V offset).
fn chroma(format: PixelFormat, stride: usize, h: u32) -> (usize, usize) {
    let ch = h.div_ceil(2) as usize;
    match format {
        PixelFormat::Nv12 => (ch, stride),
        _ => (ch, stride.div_ceil(2)),
    }
}

fn planes<'a>(r: &ImageRef<'a>) -> Result<Planes<'a>, String> {
    let (ch, cs) = chroma(r.format, r.stride, r.height);
    let ys = r.stride * r.height as usize;
    if r.data.len() < ys + 2 * cs * ch {
        return Err(format!("I420 {}x{}: buffer too small", r.width, r.height));
    }
    Ok(Planes {
        y: &r.data[..ys],
        u: &r.data[ys..ys + cs * ch],
        v: &r.data[ys + cs * ch..ys + 2 * cs * ch],
        stride_y: r.stride,
        stride_u: cs,
        stride_v: cs,
        width: r.width,
        height: r.height,
    })
}

fn nv12<'a>(r: &ImageRef<'a>) -> Result<Nv12<'a>, String> {
    let ys = r.stride * r.height as usize;
    let ch = r.height.div_ceil(2) as usize;
    if r.data.len() < ys + r.stride * ch {
        return Err(format!("NV12 {}x{}: buffer too small", r.width, r.height));
    }
    Ok(Nv12 { y: &r.data[..ys], uv: &r.data[ys..ys + r.stride * ch], stride_y: r.stride, stride_uv: r.stride, width: r.width, height: r.height })
}

fn rgb(f: PixelFormat) -> Option<Rgb> {
    match f {
        PixelFormat::Bgra8 => Some(Rgb::Bgra),
        PixelFormat::Rgba8 => Some(Rgb::Rgba),
        _ => None,
    }
}

fn range(y: Yuv) -> YuvRange {
    if y.full_range {
        YuvRange::Full
    } else {
        YuvRange::Limited
    }
}

fn copy_rows(src: &[u8], ss: usize, dst: &mut [u8], ds: usize, row: usize, rows: usize) {
    for r in 0..rows {
        dst[r * ds..r * ds + row].copy_from_slice(&src[r * ss..r * ss + row]);
    }
}

fn rgb_of(f: PixelFormat) -> Result<Rgb, String> {
    match f {
        PixelFormat::Bgra8 => Ok(Rgb::Bgra),
        PixelFormat::Rgba8 => Ok(Rgb::Rgba),
        f => Err(format!("JPEG: {f:?} is not packed RGB")),
    }
}

impl ImageOps for CpuImage {
    fn jpeg_decode(&self, data: &[u8], format: PixelFormat) -> Result<(Vec<u8>, u32, u32), String> {
        crate::jpeg::decode(data, rgb_of(format)?)
    }

    fn jpeg_encode(&self, src: ImageRef<'_>, quality: u8) -> Result<Vec<u8>, String> {
        let rgb = rgb_of(src.format)?;
        crate::jpeg::encode(src.data, src.width, src.height, src.stride, rgb, quality, crate::jpeg::Subsampling::S420)
    }

    fn convert(&self, src: ImageRef<'_>, dst: &mut ImageMut<'_>, yuv: Yuv) -> Result<(), String> {
        use PixelFormat::*;
        if (src.width, src.height) != (dst.width, dst.height) {
            return Err("convert: sizes differ (scale first)".into());
        }
        let (w, h) = (src.width as usize, src.height as usize);
        let c = info(yuv);
        match (src.format, dst.format) {
            (a, b) if a == b => {
                if matches!(a, Bgra8 | Rgba8) {
                    copy_rows(src.data, src.stride, dst.data, dst.stride, w * 4, h);
                    return Ok(());
                }
                copy_rows(src.data, src.stride, dst.data, dst.stride, w, h);
                let (ch, ss) = chroma(a, src.stride, src.height);
                let (_, ds) = chroma(a, dst.stride, dst.height);
                let (sy, dy) = (src.stride * h, dst.stride * h);
                let (row, n) = if a == Nv12 { (w.div_ceil(2) * 2, 1) } else { (w.div_ceil(2), 2) };
                for k in 0..n {
                    copy_rows(&src.data[sy + k * ss * ch..], ss, &mut dst.data[dy + k * ds * ch..], ds, row, ch);
                }
                Ok(())
            }
            (I420, Bgra8 | Rgba8) => color::i420_to_rgb(&planes(&src)?, &c, rgb(dst.format).unwrap(), dst.data, dst.stride),
            (Nv12, Bgra8 | Rgba8) => color::nv12_to_rgb(&nv12(&src)?, &c, rgb(dst.format).unwrap(), dst.data, dst.stride),
            (I420, Nv12) => {
                let p = planes(&src)?;
                let (y, uv) = dst.data.split_at_mut(dst.stride * h);
                color::i420_to_nv12(&p, y, dst.stride, uv, dst.stride);
                Ok(())
            }
            (Nv12, I420) => {
                let n = nv12(&src)?;
                let (ch, cs) = chroma(I420, dst.stride, dst.height);
                let ds = dst.stride;
                let (y, rest) = dst.data.split_at_mut(ds * h);
                copy_rows(n.y, n.stride_y, y, ds, w, h);
                let (u, v) = rest.split_at_mut(cs * ch);
                for r in 0..ch {
                    let s = &n.uv[r * n.stride_uv..];
                    for x in 0..w.div_ceil(2) {
                        u[r * cs + x] = s[2 * x];
                        v[r * cs + x] = s[2 * x + 1];
                    }
                }
                Ok(())
            }
            (Bgra8 | Rgba8, Nv12) => {
                let m = color::matrix_for(&c, src.height);
                let ds = dst.stride;
                // yuvutils 0.8 wants the UV plane exactly `chroma width * rows`: a tight one, copied out
                let (cw, ch) = (w.div_ceil(2) * 2, h.div_ceil(2));
                let (y, uv) = dst.data.split_at_mut(ds * h);
                let mut tight = vec![0u8; cw * ch];
                let mut img = YuvBiPlanarImageMut { y_plane: BufferStoreMut::Borrowed(y), y_stride: ds as u32, uv_plane: BufferStoreMut::Borrowed(&mut tight), uv_stride: cw as u32, width: src.width, height: src.height };
                let mode = YuvConversionMode::Balanced;
                let r = if src.format == Bgra8 {
                    yuvutils_rs::bgra_to_yuv_nv12(&mut img, src.data, src.stride as u32, range(yuv), m, mode)
                } else {
                    yuvutils_rs::rgba_to_yuv_nv12(&mut img, src.data, src.stride as u32, range(yuv), m, mode)
                };
                r.map_err(|e| format!("RGB to NV12: {e:?}"))?;
                copy_rows(&tight, cw, uv, ds, cw, ch);
                Ok(())
            }
            (Bgra8 | Rgba8, I420) => {
                let m = color::matrix_for(&c, src.height);
                let (ch, cs) = chroma(I420, dst.stride, dst.height);
                let ds = dst.stride;
                let (y, rest) = dst.data.split_at_mut(ds * h);
                let (u, v) = rest.split_at_mut(cs * ch);
                let mut img = YuvPlanarImageMut {
                    y_plane: BufferStoreMut::Borrowed(y),
                    y_stride: ds as u32,
                    u_plane: BufferStoreMut::Borrowed(u),
                    u_stride: cs as u32,
                    v_plane: BufferStoreMut::Borrowed(&mut v[..cs * ch]),
                    v_stride: cs as u32,
                    width: src.width,
                    height: src.height,
                };
                let mode = YuvConversionMode::Balanced;
                let r = if src.format == Bgra8 {
                    yuvutils_rs::bgra_to_yuv420(&mut img, src.data, src.stride as u32, range(yuv), m, mode)
                } else {
                    yuvutils_rs::rgba_to_yuv420(&mut img, src.data, src.stride as u32, range(yuv), m, mode)
                };
                r.map_err(|e| format!("RGB to I420: {e:?}"))
            }
            (Bgra8, Rgba8) | (Rgba8, Bgra8) => {
                for r in 0..h {
                    let s = &src.data[r * src.stride..r * src.stride + w * 4];
                    let d = &mut dst.data[r * dst.stride..r * dst.stride + w * 4];
                    for (o, i) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                        o.copy_from_slice(&[i[2], i[1], i[0], i[3]]);
                    }
                }
                Ok(())
            }
            (a, b) => Err(format!("convert {a:?} to {b:?} not supported")),
        }
    }

    fn scale(&self, src: ImageRef<'_>, dst: &mut ImageMut<'_>, filter: Filter) -> Result<(), String> {
        use PixelFormat::*;
        if src.format != dst.format {
            return Err("scale: formats differ (convert first)".into());
        }
        let alg = match filter {
            Filter::Nearest => ResizeAlg::Nearest,
            Filter::Bilinear => ResizeAlg::Convolution(FilterType::Bilinear),
            Filter::Box => ResizeAlg::Convolution(FilterType::Box),
            Filter::Lanczos3 => ResizeAlg::Convolution(FilterType::Lanczos3),
        };
        // (layout, src offset, src stride, dst offset, dst stride, width, height) per plane
        let (sw, sh, dw, dh) = (src.width, src.height, dst.width, dst.height);
        let mut jobs = Vec::with_capacity(3);
        match src.format {
            Bgra8 | Rgba8 => jobs.push((Layout::Rgba, 0, src.stride, 0, dst.stride, sw, sh, dw, dh)),
            Nv12 => {
                jobs.push((Layout::Gray, 0, src.stride, 0, dst.stride, sw, sh, dw, dh));
                jobs.push((Layout::Uv, src.stride * sh as usize, src.stride, dst.stride * dh as usize, dst.stride, sw.div_ceil(2), sh.div_ceil(2), dw.div_ceil(2), dh.div_ceil(2)));
            }
            I420 => {
                let (sch, scs) = chroma(I420, src.stride, sh);
                let (dch, dcs) = chroma(I420, dst.stride, dh);
                let (sy, dy) = (src.stride * sh as usize, dst.stride * dh as usize);
                jobs.push((Layout::Gray, 0, src.stride, 0, dst.stride, sw, sh, dw, dh));
                for k in 0..2 {
                    jobs.push((Layout::Gray, sy + k * scs * sch, scs, dy + k * dcs * dch, dcs, sw.div_ceil(2), sh.div_ceil(2), dw.div_ceil(2), dh.div_ceil(2)));
                }
            }
        }
        SCALER.with(|s| {
            let mut s = s.borrow_mut();
            for (layout, so, ss, doff, ds, w0, h0, w1, h1) in jobs {
                let b = layout.bytes();
                let (srow, drow) = (w0 as usize * b, w1 as usize * b);
                // fast_image_resize wants packed planes: repack only when strides have padding
                let packed_src;
                let s_slice: &[u8] = if ss == srow {
                    &src.data[so..so + srow * h0 as usize]
                } else {
                    let mut v = vec![0u8; srow * h0 as usize];
                    copy_rows(&src.data[so..], ss, &mut v, srow, srow, h0 as usize);
                    packed_src = v;
                    &packed_src
                };
                if ds == drow {
                    s.scale(layout, s_slice, w0, h0, &mut dst.data[doff..doff + drow * h1 as usize], w1, h1, Some(alg))?;
                } else {
                    let mut v = vec![0u8; drow * h1 as usize];
                    s.scale(layout, s_slice, w0, h0, &mut v, w1, h1, Some(alg))?;
                    copy_rows(&v, drow, &mut dst.data[doff..], ds, drow, h1 as usize);
                }
            }
            Ok(())
        })
    }
}
