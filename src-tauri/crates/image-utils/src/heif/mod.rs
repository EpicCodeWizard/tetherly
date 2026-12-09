//! HEIF/HEIC photos to clipboard pixels without libvips: the container parsed here, the HEVC
//! tiles decoded through the `gpu` API (one hardware session, or CPU decoders on threads),
//! NV12 to BGRA through gpu's ImageOps, crop/rotation/mirror into a CF_DIB.
//! Anything this path does not take (10-bit, 4:4:4, alpha, other item types) returns `Err`
//! and the caller keeps its general converter.

pub mod container;
pub mod decode;
pub mod pixels;
pub mod png;

use std::time::{Duration, Instant};

pub use container::{parse, Image, Nclx, Transform};
pub use gpu::Pref;

/// Fits a 48 MP iPhone picture.
pub const MAX_PIXELS: u64 = 50_000_000;

/// Which decoder ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    Gpu,
    Cpu,
    /// Hardware session and CPU decoders together.
    Both,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// The user's hardware acceleration setting.
    pub pref: Pref,
    /// Worker threads (0: one per CPU in `cpus`, else per logical CPU; at most 8).
    pub threads: usize,
    /// CPU set ids the worker threads run on (empty: anywhere).
    pub cpus: Vec<u32>,
    /// When to also encode a PNG.
    pub png: Png,
}

/// When [`decode`] also encodes a PNG next to the CF_DIB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Png {
    Always,
    Never,
    /// Only when the photo carries an ICC profile: a CF_DIB cannot hold one, so colour-managed
    /// apps need the PNG's iCCP; without a profile the PNG adds nothing over the DIB.
    WithIcc,
}

impl Default for Options {
    fn default() -> Self {
        Options { pref: gpu::pref(), threads: 0, cpus: Vec::new(), png: Png::Always }
    }
}

/// How many worker threads and where they run.
#[derive(Clone, Debug, Default)]
pub struct Workers {
    pub threads: usize,
    pub cpus: Vec<u32>,
}

impl Workers {
    fn of(o: &Options) -> Workers {
        let n = match o.threads {
            0 if !o.cpus.is_empty() => o.cpus.len(),
            0 => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
            n => n,
        };
        Workers { threads: n.clamp(1, 8), cpus: o.cpus.clone() }
    }

    /// Puts the calling (new) thread on the CPU sets.
    pub fn place(&self) {
        if !self.cpus.is_empty() {
            tetherly_windows::thread::set_cpus(&self.cpus);
        }
    }
}

pub struct Decoded {
    pub width: u32,
    pub height: u32,
    /// Packed bottom-up 32-bit CF_DIB (40-byte header), alpha 255.
    pub dib: Vec<u8>,
    pub png: Option<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
    pub path: Path,
    /// e.g. "CPU 48 tiles on 8 threads" or "NVIDIA 48 tiles".
    pub decoder: String,
    pub stages: Vec<(&'static str, Duration)>,
}

/// The YUV matrix and range: the nclx box, else the stream's VUI, else BT.601 full range;
/// an unspecified matrix is BT.601 (what libheif does).
fn yuv(img: &Image, vui: Option<(bool, u8)>) -> Result<gpu::image_ops::Yuv, String> {
    let (matrix, full_range) = match (img.nclx, vui) {
        (Some(n), _) => (n.matrix, n.full_range),
        (None, Some((fr, m))) => (m as u16, fr),
        (None, None) => (6, true),
    };
    let matrix = match matrix {
        1 | 5 | 6 => matrix as u8,
        2 => 6,
        m => return Err(format!("YUV matrix {m}")),
    };
    Ok(gpu::image_ops::Yuv { full_range, matrix })
}

/// The tiles through the decoders `pref` allows. Auto and CPU: CPU decoders on the worker
/// threads (on the machines measured they match one hardware session, which also pays its
/// decoder creation and a first-use start; see docs). GPU: one hardware session; tiles it
/// cannot do go to the CPU decoders.
pub fn decode_tiles(img: &Image, o: &Options) -> Result<(decode::Grid, Path, String), String> {
    let w = Workers::of(o);
    let (g, i) = match o.pref {
        Pref::Gpu => decode::tiles(img, true, 0, &w)?,
        Pref::Auto | Pref::Cpu => decode::tiles(img, false, w.threads, &w)?,
    };
    let path = match (i.gpu_tiles > 0, i.cpu_tiles > 0) {
        (true, true) => Path::Both,
        (true, false) => Path::Gpu,
        _ => Path::Cpu,
    };
    Ok((g, path, i.summary()))
}

/// A HEIF file's primary image as a CF_DIB (and PNG when asked).
pub fn decode(bytes: &[u8], o: &Options) -> Result<Decoded, String> {
    let mut stages = Vec::new();
    let t = Instant::now();
    let img = parse(bytes)?;
    if img.nclx.is_some() {
        // a matrix the conversion lacks is refused before decoding
        yuv(&img, None)?;
    }
    stages.push(("heif parse", t.elapsed()));
    let t = Instant::now();
    let (grid, path, decoder) = decode_tiles(&img, o)?;
    let yuv = yuv(&img, grid.vui)?;
    stages.push(("heif decode", t.elapsed()));
    let t = Instant::now();
    let (ops, _) = pixels::image_ops(o.pref)?;
    let w = Workers::of(o);
    let bgra = pixels::to_bgra(&grid, &img, yuv, ops, &w)?;
    let grid_w = pixels::bgra_width(&grid, &img) as u32;
    drop(grid);
    stages.push(("heif colour", t.elapsed()));
    let t = Instant::now();
    let (gw, gh) = (grid_w, img.height.div_ceil(img.tile_h) * img.tile_h);
    let mut ts = Vec::with_capacity(img.transforms.len() + 1);
    if (gw, gh) != (img.width, img.height) {
        ts.push(Transform::Crop(0, 0, img.width, img.height));
    }
    ts.extend_from_slice(&img.transforms);
    let (dib, width, height) = pixels::to_dib(&bgra, gw, gh, &ts, &w);
    drop(bgra);
    stages.push(("heif dib", t.elapsed()));
    let want_png = match o.png {
        Png::Always => true,
        Png::Never => false,
        Png::WithIcc => img.icc.as_ref().is_some_and(|p| !p.is_empty()),
    };
    let png = if want_png {
        let t = Instant::now();
        let p = png::encode(&dib[pixels::DIB_HEADER..], width, height, img.icc.as_deref(), &w)?;
        stages.push(("heif png", t.elapsed()));
        Some(p)
    } else {
        None
    };
    Ok(Decoded { width, height, dib, png, icc: img.icc, path, decoder, stages })
}
