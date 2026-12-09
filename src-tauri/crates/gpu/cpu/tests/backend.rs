//! The gpu-core contract: Backend answers, FrameDecoder output (NV12, bit-exact with the GPU),
//! ImageOps conversions and scaling, JPEG round trip.

use gpu_core::hw::Codec;
use gpu_core::image::{Filter, ImageMut, ImageRef, PixelFormat, Yuv};
use gpu_core::{Backend, Job, Kind};
use gpu_cpu::{annexb, jpeg, BACKEND};
use md5::{Digest, Md5};
use std::path::PathBuf;

fn data(name: &str) -> Option<Vec<u8>> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/camera").join(name)).ok()
}

#[test]
fn backend_answers() {
    let b: &dyn Backend = &BACKEND;
    assert_eq!(b.info().id, "cpu");
    assert_eq!(b.info().kind, Kind::Cpu);
    b.probe().unwrap();
    for j in [Job::H264Decode, Job::HevcDecode, Job::ColorConvert, Job::Scale, Job::ImageCodec] {
        b.can(j).unwrap();
    }
    for j in [Job::ReadbackToCpu, Job::CopyToD3d11, Job::SharedTexture, Job::Audio] {
        assert!(b.can(j).is_err());
    }
    assert!(b.report(0, Job::H264Decode, false).unwrap().contains("libavcodec"));
    assert!(b.image().is_some());
}

fn frame_decoder_matches_gpu(file: &str, codec: Codec) {
    let Some(es) = data(file) else { return };
    let want: Vec<String> = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(format!("{file}.gpu.md5")))
        .unwrap()
        .lines()
        .map(|s| s.trim().to_string())
        .collect();
    let c = if codec == Codec::H264 { gpu_cpu::Codec::H264 } else { gpu_cpu::Codec::Hevc };
    let mut d = BACKEND.frame_decoder(codec).unwrap();
    let mut n = 0;
    for (i, au) in annexb::access_units(c, &es).iter().enumerate() {
        let f = d.decode(au).unwrap().expect("a picture per access unit");
        let (w, ht) = (f.width as usize, f.height as usize);
        let v = f.v.expect("I420");
        let mut h = Md5::new();
        for r in 0..ht {
            h.update(&f.y[r * f.y_stride..r * f.y_stride + w]);
        }
        let mut row = vec![0u8; w];
        for r in 0..ht / 2 {
            let o = r * f.uv_stride;
            gpu_cpu::color::interleave(&f.uv[o..o + w / 2], &v[o..o + w / 2], &mut row);
            h.update(&row);
        }
        assert_eq!(format!("{:x}", h.finalize()), want[i], "{file} picture {i}");
        assert!(!f.full_range);
        n += 1;
    }
    assert_eq!(n, want.len());
}

#[test]
fn frame_decoder_h264() {
    frame_decoder_matches_gpu("1080p60_4slice_aud.h264", Codec::H264);
}

#[test]
fn frame_decoder_hevc() {
    frame_decoder_matches_gpu("1080p60_hevc_aud.hevc", Codec::Hevc);
}

fn gradient(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) * 127 / (w + h)) as u8, 255]);
        }
    }
    v
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse = a.iter().zip(b).map(|(&x, &y)| (x as f64 - y as f64).powi(2)).sum::<f64>() / a.len() as f64;
    if mse == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (255.0f64 * 255.0 / mse).log10()
}

#[test]
fn image_ops_round_trips() {
    let ops = BACKEND.image().unwrap();
    let (w, h) = (322u32, 182u32);
    let bgra = gradient(w, h);
    let yuv = Yuv { full_range: false, matrix: 1 };
    let src = ImageRef { format: PixelFormat::Bgra8, width: w, height: h, stride: w as usize * 4, data: &bgra };
    for f in [PixelFormat::Nv12, PixelFormat::I420] {
        let mut mid = vec![0u8; f.bytes(w, h)];
        ops.convert(src, &mut ImageMut { format: f, width: w, height: h, stride: w as usize, data: &mut mid }, yuv).unwrap();
        let mut back = vec![0u8; bgra.len()];
        let m = ImageRef { format: f, width: w, height: h, stride: w as usize, data: &mid };
        ops.convert(m, &mut ImageMut { format: PixelFormat::Bgra8, width: w, height: h, stride: w as usize * 4, data: &mut back }, yuv).unwrap();
        let p = psnr(&bgra, &back);
        eprintln!("BGRA -> {f:?} -> BGRA: PSNR {p:.1} dB");
        assert!(p > 38.0, "{f:?}: {p}");
    }
    // NV12 <-> I420 lossless
    let mut nv = vec![0u8; PixelFormat::Nv12.bytes(w, h)];
    ops.convert(src, &mut ImageMut { format: PixelFormat::Nv12, width: w, height: h, stride: w as usize, data: &mut nv }, yuv).unwrap();
    let mut i4 = vec![0u8; nv.len()];
    ops.convert(ImageRef { format: PixelFormat::Nv12, width: w, height: h, stride: w as usize, data: &nv }, &mut ImageMut { format: PixelFormat::I420, width: w, height: h, stride: w as usize, data: &mut i4 }, yuv).unwrap();
    let mut nv2 = vec![0u8; nv.len()];
    ops.convert(ImageRef { format: PixelFormat::I420, width: w, height: h, stride: w as usize, data: &i4 }, &mut ImageMut { format: PixelFormat::Nv12, width: w, height: h, stride: w as usize, data: &mut nv2 }, yuv).unwrap();
    assert_eq!(nv, nv2);
    // RGBA <-> BGRA swap
    let mut rgba = vec![0u8; bgra.len()];
    ops.convert(src, &mut ImageMut { format: PixelFormat::Rgba8, width: w, height: h, stride: w as usize * 4, data: &mut rgba }, yuv).unwrap();
    assert_eq!((rgba[0], rgba[2]), (bgra[2], bgra[0]));
}

#[test]
fn image_ops_scale_all_formats() {
    let ops = BACKEND.image().unwrap();
    let (w, h, dw, dh) = (640u32, 360u32, 320u32, 180u32);
    let bgra = gradient(w, h);
    let mut small = vec![0u8; (dw * dh * 4) as usize];
    let src = ImageRef { format: PixelFormat::Bgra8, width: w, height: h, stride: w as usize * 4, data: &bgra };
    ops.scale(src, &mut ImageMut { format: PixelFormat::Bgra8, width: dw, height: dh, stride: dw as usize * 4, data: &mut small }, Filter::Box).unwrap();
    let want = gradient(dw, dh);
    assert!(psnr(&small, &want) > 35.0);
    // padded strides
    let mut padded = vec![0u8; (dw as usize * 4 + 64) * dh as usize];
    ops.scale(src, &mut ImageMut { format: PixelFormat::Bgra8, width: dw, height: dh, stride: dw as usize * 4 + 64, data: &mut padded }, Filter::Bilinear).unwrap();
    for f in [PixelFormat::Nv12, PixelFormat::I420] {
        let mut yuv = vec![128u8; f.bytes(w, h)];
        let mut out = vec![0u8; f.bytes(dw, dh)];
        ops.scale(ImageRef { format: f, width: w, height: h, stride: w as usize, data: &yuv }, &mut ImageMut { format: f, width: dw, height: dh, stride: dw as usize, data: &mut out }, Filter::Box).unwrap();
        assert!(out.iter().all(|&v| v == 128), "{f:?}");
        yuv.clear();
    }
}

#[test]
fn jpeg_round_trip() {
    let (w, h) = (1280u32, 720u32);
    let bgra = gradient(w, h);
    let enc = jpeg::encode(&bgra, w, h, w as usize * 4, gpu_cpu::color::Rgb::Bgra, 92, jpeg::Subsampling::S444).unwrap();
    assert_eq!(jpeg::dimensions(&enc).unwrap(), (w, h));
    let (back, bw, bh) = jpeg::decode(&enc, gpu_cpu::color::Rgb::Bgra).unwrap();
    assert_eq!((bw, bh), (w, h));
    let p = psnr(&bgra, &back);
    eprintln!("JPEG q92 4:4:4 PSNR {p:.1} dB, {} KB", enc.len() / 1024);
    assert!(p > 38.0);
    assert!(jpeg::decode(&enc[..100], gpu_cpu::color::Rgb::Rgb).is_err());
    // from another thread too (per-thread handles)
    std::thread::spawn(move || jpeg::decode(&enc, gpu_cpu::color::Rgb::Rgb).unwrap()).join().unwrap();
}

/// NV12 with rows wider than the picture (a decoder's or a grid's padded stride), both ways.
#[test]
fn image_ops_padded_nv12_stride() {
    let ops = BACKEND.image().unwrap();
    let (w, h, stride) = (322u32, 182u32, 384usize);
    let bgra = gradient(w, h);
    let yuv = Yuv { full_range: false, matrix: 1 };
    let src = ImageRef { format: PixelFormat::Bgra8, width: w, height: h, stride: w as usize * 4, data: &bgra };
    let mut tight = vec![0u8; PixelFormat::Nv12.bytes(w, h)];
    ops.convert(src, &mut ImageMut { format: PixelFormat::Nv12, width: w, height: h, stride: w as usize, data: &mut tight }, yuv).unwrap();
    let ch = h.div_ceil(2) as usize;
    let mut padded = vec![0u8; stride * (h as usize + ch)];
    ops.convert(src, &mut ImageMut { format: PixelFormat::Nv12, width: w, height: h, stride, data: &mut padded }, yuv).unwrap();
    for r in 0..h as usize + ch {
        assert_eq!(&padded[r * stride..r * stride + w as usize], &tight[r * w as usize..(r + 1) * w as usize], "row {r}");
    }
    let mut a = vec![0u8; bgra.len()];
    let mut b = vec![0u8; bgra.len()];
    ops.convert(ImageRef { format: PixelFormat::Nv12, width: w, height: h, stride: w as usize, data: &tight }, &mut ImageMut { format: PixelFormat::Bgra8, width: w, height: h, stride: w as usize * 4, data: &mut a }, yuv).unwrap();
    ops.convert(ImageRef { format: PixelFormat::Nv12, width: w, height: h, stride, data: &padded }, &mut ImageMut { format: PixelFormat::Bgra8, width: w, height: h, stride: w as usize * 4, data: &mut b }, yuv).unwrap();
    assert_eq!(a, b);
}
