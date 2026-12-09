//! CPU backend of the `gpu` crate: every GPU job done on the CPU when the user turns the GPU
//! off (or none can do it).
//!
//! - [`decode`]: H.264 and HEVC decode, static libavcodec (FFmpeg 8.1), low delay, slice threads.
//! - [`color`]: I420 / NV12 to BGRA / RGBA / RGB / BGR (yuvutils-rs, AVX2), I420 to NV12.
//! - [`scale`]: box downscale / bilinear upscale (fast_image_resize, AVX2), the presenter's filters.
//! - [`jpeg`]: JPEG decode and encode, static libjpeg-turbo 3.2 (NASM AVX2).
//! - [`present`]: decoded pictures into a D3D11 NV12 texture for the presenter.
//!
//! [`BACKEND`] implements gpu-core's `Backend` (id "cpu", kind `Cpu`) with a `FrameDecoder` and
//! `ImageOps`; `gpu` registers it last.

pub mod annexb;
pub mod backend;
pub mod color;
pub mod decode;
pub mod jpeg;
#[cfg(windows)]
pub mod present;
pub mod scale;

pub use backend::{CpuBackend, BACKEND};
pub use decode::{Codec, DecodeOptions, Decoder, Frame, OwnedFrame, Planes};

/// The SIMD the kernels use here, e.g. "AVX2+FMA" ("SSE4.1" on old CPUs, which still work).
pub fn simd() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx512bw") {
            return "AVX-512BW";
        }
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return "AVX2+FMA";
        }
        if std::is_x86_feature_detected!("sse4.1") {
            return "SSE4.1";
        }
    }
    "scalar"
}

/// One line for logs: library versions, SIMD, default threads.
pub fn describe() -> String {
    format!(
        "CPU backend: libavcodec {} (slice threads: H.264 {}, HEVC {}), libjpeg-turbo 3.2, {} kernels, {} logical CPUs",
        decode::libavcodec_version(),
        decode::default_threads(Codec::H264),
        decode::default_threads(Codec::Hevc),
        simd(),
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0)
    )
}
