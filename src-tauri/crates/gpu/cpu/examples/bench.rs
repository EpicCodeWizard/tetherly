//! Per-frame latency of every CPU job on the test recordings.
//! `cargo run --release --example bench [-- decode|color|jpeg|present]`

use gpu_cpu::color::{self, Rgb};
use gpu_cpu::scale::{Layout, Scaler};
use gpu_cpu::{annexb, jpeg, Codec, DecodeOptions, Decoder};
use std::path::PathBuf;
use std::time::Instant;

fn data(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/camera").join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

struct Stats(Vec<f64>);
impl Stats {
    fn line(&mut self, label: &str) {
        let v = &mut self.0;
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pct = |p: f64| v[((v.len() - 1) as f64 * p) as usize];
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "| {label:<44} | {mean:>7.3} | {:>7.3} | {:>7.3} | {:>7.3} | {:>7.3} |",
            pct(0.5),
            pct(0.95),
            pct(0.99),
            v[v.len() - 1]
        );
    }
}

fn header(t: &str) {
    println!("\n{t} (ms)\n| {:<44} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} |", "case", "mean", "p50", "p95", "p99", "max");
    println!("|{}|---------|---------|---------|---------|---------|", "-".repeat(46));
}

fn time<F: FnMut()>(n: usize, mut f: F) -> Stats {
    for _ in 0..3 {
        f();
    }
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        f();
        v.push(t.elapsed().as_secs_f64() * 1e3);
    }
    Stats(v)
}

fn decode_ffmpeg(codec: Codec, aus: &[&[u8]], opt: DecodeOptions) -> Stats {
    let mut v = Vec::new();
    // two passes, keep the second (warm caches, pools allocated)
    for pass in 0..2 {
        let mut d = Decoder::new(codec, opt).unwrap();
        v.clear();
        for (i, au) in aus.iter().enumerate() {
            let t = Instant::now();
            let got = d.decode(au, i as i64).unwrap().is_some();
            let ms = t.elapsed().as_secs_f64() * 1e3;
            if got || opt.frame_threads {
                v.push(ms);
            }
        }
        let _ = pass;
    }
    Stats(v)
}

#[cfg(feature = "bench-openh264")]
fn decode_openh264(aus: &[&[u8]], threads: i32) -> Stats {
    use openh264::decoder::{Decoder as O, DecoderConfig};
    use openh264::formats::YUVSource;
    let mut v = Vec::new();
    for _ in 0..2 {
        // openh264 marks threading experimental (unsafe)
        let cfg = unsafe { DecoderConfig::new().num_threads(threads as u32) };
        let api = openh264::OpenH264API::from_source();
        let mut d = O::with_api_config(api, cfg).unwrap();
        v.clear();
        for au in aus {
            let t = Instant::now();
            let r = d.decode(au).unwrap();
            if let Some(y) = r {
                std::hint::black_box(y.dimensions());
                v.push(t.elapsed().as_secs_f64() * 1e3);
            }
        }
    }
    Stats(v)
}

#[cfg(feature = "bench-libde265")]
mod de265 {
    use std::ffi::c_void;
    extern "C" {
        fn de265_new_decoder() -> *mut c_void;
        fn de265_start_worker_threads(d: *mut c_void, n: i32) -> i32;
        fn de265_push_NAL(d: *mut c_void, data: *const u8, len: i32, pts: i64, user: *mut c_void) -> i32;
        fn de265_decode(d: *mut c_void, more: *mut i32) -> i32;
        fn de265_get_next_picture(d: *mut c_void) -> *const c_void;
        fn de265_free_decoder(d: *mut c_void) -> i32;
        fn de265_flush_data(d: *mut c_void) -> i32;
        fn de265_set_parameter_bool(d: *mut c_void, p: i32, v: i32);
    }
    pub fn run(aus: &[&[u8]], threads: i32) -> super::Stats {
        let mut v = Vec::new();
        for _ in 0..2 {
            unsafe {
                let d = de265_new_decoder();
                // DE265_DECODER_PARAM_SUPPRESS_FAULTY_PICTURES = 1? keep defaults
                let _ = de265_set_parameter_bool;
                if threads > 0 {
                    de265_start_worker_threads(d, threads);
                }
                v.clear();
                for au in aus {
                    let t = std::time::Instant::now();
                    // push NALs without start codes
                    let mut i = 0;
                    let b = *au;
                    let mut starts = Vec::new();
                    while i + 3 <= b.len() {
                        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
                            starts.push(i + 3);
                            i += 3;
                        } else {
                            i += 1;
                        }
                    }
                    for (k, &s) in starts.iter().enumerate() {
                        let mut e = starts.get(k + 1).map(|&n| n - 3).unwrap_or(b.len());
                        while e > s && b[e - 1] == 0 {
                            e -= 1;
                        }
                        de265_push_NAL(d, b[s..].as_ptr(), (e - s) as i32, 0, std::ptr::null_mut());
                    }
                    // end of picture so it is output without waiting for the next AU
                    de265_flush_data(d);
                    let mut more = 1;
                    let mut got = false;
                    while more != 0 {
                        let e = de265_decode(d, &mut more);
                        if !de265_get_next_picture(d).is_null() {
                            got = true;
                        }
                        if e != 0 && more == 0 {
                            break;
                        }
                        if got {
                            break;
                        }
                    }
                    if got {
                        v.push(t.elapsed().as_secs_f64() * 1e3);
                    }
                }
                de265_free_decoder(d);
            }
        }
        super::Stats(v)
    }
}

fn bench_decode() {
    for (name, codec) in [("1080p60_4slice_aud.h264", Codec::H264), ("1080p60_hevc_aud.hevc", Codec::Hevc)] {
        let es = data(name);
        let aus = annexb::access_units(codec, &es);
        header(&format!("Decode latency per frame, {name} ({} AUs, AU in to picture out)", aus.len()));
        for t in [1, 2, 3, 4, 6, 8] {
            decode_ffmpeg(codec, &aus, DecodeOptions { threads: t, ..Default::default() })
                .line(&format!("FFmpeg {} low_delay, {t} slice threads", gpu_cpu::decode::libavcodec_version()));
        }
        decode_ffmpeg(codec, &aus, DecodeOptions { threads: 4, fast: true, ..Default::default() })
            .line("FFmpeg low_delay + flags2 fast, 4 slice");
        decode_ffmpeg(codec, &aus, DecodeOptions { threads: 4, frame_threads: true, low_delay: false, ..Default::default() })
            .line("FFmpeg 4 frame threads (adds 3 frames delay)");
        #[cfg(feature = "bench-openh264")]
        if codec == Codec::H264 {
            // its experimental thread option crashes on this stream
            decode_openh264(&aus, 0).line("openh264 2.6 (C build, single thread)");
        }
        #[cfg(feature = "bench-libde265")]
        if codec == Codec::Hevc {
            for t in [0, 4] {
                de265::run(&aus, t).line(&format!("libde265 ({t} worker threads)"));
            }
        }
    }
}

fn first_frame() -> (Vec<u8>, Vec<u8>, Vec<u8>, u32, u32, gpu_cpu::decode::ColorInfo) {
    let es = data("1080p60_4slice_aud.h264");
    let aus = annexb::access_units(Codec::H264, &es);
    let mut d = Decoder::new(Codec::H264, DecodeOptions::default()).unwrap();
    for (i, au) in aus.iter().enumerate().take(59) {
        d.decode(au, i as i64).unwrap();
    }
    let f = d.decode(aus[59], 59).unwrap().unwrap();
    let p = f.planes();
    let (w, h) = (p.width as usize, p.height as usize);
    let mut y = vec![0; w * h];
    let mut u = vec![0; w * h / 4];
    let mut v = vec![0; w * h / 4];
    for r in 0..h {
        y[r * w..(r + 1) * w].copy_from_slice(&p.y[r * p.stride_y..r * p.stride_y + w]);
    }
    for r in 0..h / 2 {
        u[r * w / 2..(r + 1) * w / 2].copy_from_slice(&p.u[r * p.stride_u..r * p.stride_u + w / 2]);
        v[r * w / 2..(r + 1) * w / 2].copy_from_slice(&p.v[r * p.stride_v..r * p.stride_v + w / 2]);
    }
    (y, u, v, w as u32, h as u32, f.color())
}

fn bench_color() {
    let (y, u, v, w, h, c) = first_frame();
    let p = gpu_cpu::Planes { y: &y, u: &u, v: &v, stride_y: w as usize, stride_u: w as usize / 2, stride_v: w as usize / 2, width: w, height: h };
    let (wu, hu) = (w as usize, h as usize);
    header(&format!("Colour conversion and scaling, {w}x{h} decoded frame"));
    let mut bgra = vec![0u8; wu * hu * 4];
    time(200, || color::i420_to_rgb(&p, &c, Rgb::Bgra, &mut bgra, wu * 4).unwrap()).line("I420 -> BGRA yuvutils (13-bit)");
    let mut rgb = vec![0u8; wu * hu * 3];
    time(200, || color::i420_to_rgb(&p, &c, Rgb::Rgb, &mut rgb, wu * 3).unwrap()).line("I420 -> RGB yuvutils Balanced");
    let mut nv = vec![0u8; wu * hu * 3 / 2];
    time(200, || {
        let (a, b) = nv.split_at_mut(wu * hu);
        color::i420_to_nv12(&p, a, wu, b, wu)
    })
    .line("I420 -> NV12 (AVX2 interleave)");
    let n12 = color::Nv12 { y: &nv[..wu * hu], uv: &nv[wu * hu..], stride_y: wu, stride_uv: wu, width: w, height: h };
    time(200, || color::nv12_to_rgb(&n12, &c, Rgb::Bgra, &mut bgra, wu * 4).unwrap()).line("NV12 -> BGRA yuvutils (13-bit)");
    // 4 threads on row bands (what a pool would do)
    time(200, || {
        let bands = 4u32;
        let rows = (h / bands + 1) & !1;
        std::thread::scope(|s| {
            let mut rest: &mut [u8] = &mut bgra;
            for b in 0..bands {
                let r0 = b * rows;
                let r1 = ((b + 1) * rows).min(h);
                let (mine, tail) = rest.split_at_mut(((r1 - r0) as usize) * wu * 4);
                rest = tail;
                let p = &p;
                let c = &c;
                s.spawn(move || {
                    let part = gpu_cpu::Planes { y: &p.y[r0 as usize * p.stride_y..], u: &p.u[(r0 / 2) as usize * p.stride_u..], v: &p.v[(r0 / 2) as usize * p.stride_v..], height: r1 - r0, ..*p };
                    color::i420_to_rgb(&part, c, Rgb::Bgra, mine, wu * 4).unwrap()
                });
            }
        })
    })
    .line("I420 -> BGRA Balanced, 4 scoped threads");
    let mut sc = Scaler::new();
    for (dw, dh) in [(960u32, 540u32), (1280, 720), (640, 360)] {
        let mut out = vec![0u8; (dw * dh * 4) as usize];
        time(100, || sc.scale(Layout::Rgba, &bgra, w, h, &mut out, dw, dh, None).unwrap()).line(&format!("BGRA box downscale -> {dw}x{dh}"));
    }
    let (mut oy, mut ouv) = (vec![0u8; 960 * 540], vec![0u8; 960 * 270]);
    time(100, || sc.scale_nv12(&nv[..wu * hu], &nv[wu * hu..], w, h, &mut oy, &mut ouv, 960, 540).unwrap()).line("NV12 box downscale -> 960x540");
    // a phone screen (1284x2778) into a ~430 px wide window, the mirror's case
    let (pw, ph) = (1284u32, 2778u32);
    let phone: Vec<u8> = (0..(pw * ph * 4) as usize).map(|i| (i * 7 % 251) as u8).collect();
    let mut out = vec![0u8; 430 * 930 * 4];
    time(100, || sc.scale(Layout::Rgba, &phone, pw, ph, &mut out, 430, 930, None).unwrap()).line("BGRA 1284x2778 box downscale -> 430x930");
    let mut up = vec![0u8; 2560 * 1440 * 4];
    time(50, || sc.scale(Layout::Rgba, &bgra, w, h, &mut up, 2560, 1440, None).unwrap()).line("BGRA bilinear upscale -> 2560x1440");
}

fn bench_jpeg() {
    let (y, u, v, w, h, c) = first_frame();
    let p = gpu_cpu::Planes { y: &y, u: &u, v: &v, stride_y: w as usize, stride_u: w as usize / 2, stride_v: w as usize / 2, width: w, height: h };
    let (wu, hu) = (w as usize, h as usize);
    let mut rgb = vec![0u8; wu * hu * 3];
    color::i420_to_rgb(&p, &c, Rgb::Rgb, &mut rgb, wu * 3).unwrap();
    let mut bgra = vec![0u8; wu * hu * 4];
    color::i420_to_rgb(&p, &c, Rgb::Bgra, &mut bgra, wu * 4).unwrap();
    header(&format!("JPEG, {w}x{h} decoded frame, quality 90, 4:2:0"));
    let mut enc = Vec::new();
    time(30, || enc = jpeg::encode(&rgb, w, h, wu * 3, Rgb::Rgb, 90, jpeg::Subsampling::S420).unwrap()).line(&format!("encode libjpeg-turbo RGB ({} KB)", enc.len() / 1024));
    let mut e2 = Vec::new();
    time(30, || e2 = jpeg::encode(&bgra, w, h, wu * 4, Rgb::Bgra, 90, jpeg::Subsampling::S420).unwrap()).line("encode libjpeg-turbo BGRA");
    time(30, || e2 = jpeg::encode_i420(&p, 90).unwrap()).line("encode libjpeg-turbo from I420 (no RGB)");
    let mut out = vec![0u8; wu * hu * 4];
    time(30, || {
        jpeg::decode_into(&enc, Rgb::Bgra, &mut out, wu * 4).unwrap();
    })
    .line("decode libjpeg-turbo -> BGRA");
    #[cfg(feature = "bench-rustjpeg")]
    {
        use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
        use zune_core::bytestream::ZCursor;
        use zune_core::colorspace::ColorSpace;
        use zune_core::options::DecoderOptions;
        let mut je = Vec::new();
        time(30, || {
            je.clear();
            let mut e = Encoder::new(&mut je, 90);
            e.set_sampling_factor(SamplingFactor::F_2_2);
            e.encode(&rgb, w as u16, h as u16, ColorType::Rgb).unwrap();
        })
        .line(&format!("encode jpeg-encoder 0.7 simd ({} KB)", je.len() / 1024));
        time(30, || {
            let o = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
            let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&enc[..]), o);
            d.decode_into(&mut out).unwrap();
        })
        .line("decode zune-jpeg 0.5 -> BGRA");
    }
}
#[cfg(windows)]
fn bench_present() {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    let (y, u, v, w, h, _) = first_frame();
    let p = gpu_cpu::Planes { y: &y, u: &u, v: &v, stride_y: w as usize, stride_u: w as usize / 2, stride_v: w as usize / 2, width: w, height: h };
    header(&format!("Present upload, {w}x{h} I420 into a dynamic NV12 texture (Map, interleave, Unmap)"));
    for (label, dt) in [("hardware adapter", D3D_DRIVER_TYPE_HARDWARE), ("WARP", D3D_DRIVER_TYPE_WARP)] {
        let (mut dev, mut ctx) = (None, None);
        let r = unsafe { D3D11CreateDevice(None, dt, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)) };
        if r.is_err() {
            println!("| {label}: no device");
            continue;
        }
        let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
        let mut up = gpu_cpu::present::Nv12Uploader::new(&dev, w, h, 3).unwrap();
        time(200, || {
            up.upload(&ctx, &p).unwrap();
        })
        .line(&format!("upload, {label}"));
    }
}

fn main() {
    let what = std::env::args().nth(1).unwrap_or_default();
    println!("{}", gpu_cpu::describe());
    if what.is_empty() || what == "decode" {
        bench_decode();
    }
    if what.is_empty() || what == "color" {
        bench_color();
    }
    if what.is_empty() || what == "jpeg" {
        bench_jpeg();
    }
    #[cfg(windows)]
    if what.is_empty() || what == "present" {
        bench_present();
    }
}
