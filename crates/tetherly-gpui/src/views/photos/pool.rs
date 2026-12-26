//! The process's image decode pool (GPUI-DESIGN.md 4.8): 4 to 6 plain threads, never GPUI's
//! background executor, so a long scroll's decodes never queue behind other work. Jobs are closures;
//! urgent ones (the viewer) jump the queue, and a job may carry a generation that, once stale,
//! drops it unrun (a scroll that moved on). Phone's avatars may use it too ([`submit`]).
//!
//! Decoding here gives BGRA `RenderImage`s ready for `img()`; nothing decodes on the UI thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use gpui_kit::{Image, ImageFormat, RenderImage, SvgRenderer};

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queued {
    job: Job,
    stale: Option<(Arc<AtomicU64>, u64)>,
}

#[derive(Default)]
struct Queue {
    hi: VecDeque<Queued>,
    lo: VecDeque<Queued>,
}

struct Pool {
    q: Mutex<Queue>,
    cv: Condvar,
}

fn pool() -> &'static Pool {
    static P: OnceLock<&'static Pool> = OnceLock::new();
    P.get_or_init(|| {
        let p: &'static Pool = Box::leak(Box::new(Pool { q: Mutex::new(Queue::default()), cv: Condvar::new() }));
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(4, 6);
        for i in 0..n {
            let _ = std::thread::Builder::new().name(format!("photos-decode-{i}")).spawn(move || worker(p));
        }
        p
    })
}

fn worker(p: &'static Pool) {
    loop {
        let next = {
            let mut q = p.q.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = q.hi.pop_front().or_else(|| q.lo.pop_front()) {
                    break j;
                }
                q = p.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        if let Some((generation, want)) = &next.stale
            && generation.load(Ordering::Relaxed) != *want
        {
            continue;
        }
        // a bad file must not take a worker down with it
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(next.job));
    }
}

/// Runs `job` on the pool. `urgent` goes ahead of everything queued; `stale` drops the job unrun
/// once the counter has moved past the value it had at submit time.
pub fn submit(urgent: bool, stale: Option<(Arc<AtomicU64>, u64)>, job: impl FnOnce() + Send + 'static) {
    let p = pool();
    let mut q = p.q.lock().unwrap_or_else(|e| e.into_inner());
    let item = Queued { job: Box::new(job), stale };
    if urgent { q.hi.push_back(item) } else { q.lo.push_back(item) }
    drop(q);
    p.cv.notify_one();
}

thread_local! {
    // only for the decoder's signature: no svg is ever drawn here
    static SVG: SvgRenderer = SvgRenderer::new(Arc::new(crate::assets::Assets));
}

fn sniff(b: &[u8]) -> Option<ImageFormat> {
    if b.starts_with(&[0xff, 0xd8]) {
        Some(ImageFormat::Jpeg)
    } else if b.starts_with(b"\x89PNG") {
        Some(ImageFormat::Png)
    } else if b.starts_with(b"GIF8") {
        Some(ImageFormat::Gif)
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if b.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else {
        None
    }
}

/// Encoded bytes to a BGRA image (EXIF orientation applied). Blocks: pool threads only.
pub fn decode(bytes: Vec<u8>) -> Result<Arc<RenderImage>, String> {
    let fmt = sniff(&bytes).ok_or("unknown image format")?;
    let img = Image::from_bytes(fmt, bytes);
    SVG.with(|s| img.to_image_data(s.clone())).map_err(|e| e.to_string())
}

/// [`decode`], then shrunk so the long edge is at most `max` pixels (originals: a 48 MP photo would
/// otherwise hold 190 MB of texture). Box filter by an integer factor, then the rest is left to the
/// GPU's sampler.
pub fn decode_max(bytes: Vec<u8>, max: u32) -> Result<Arc<RenderImage>, String> {
    let img = decode(bytes)?;
    let size = img.size(0);
    let (w, h) = (size.width.0.max(1) as u32, size.height.0.max(1) as u32);
    let f = w.max(h).div_ceil(max.max(1));
    if f <= 1 {
        return Ok(img);
    }
    let Some(src) = img.as_bytes(0) else { return Ok(img) };
    let (nw, nh) = ((w / f).max(1), (h / f).max(1));
    let mut out = vec![0u8; (nw * nh * 4) as usize];
    let area = f * f;
    for y in 0..nh {
        for x in 0..nw {
            let mut acc = [0u32; 4];
            for dy in 0..f {
                let row = ((y * f + dy) * w + x * f) as usize * 4;
                for dx in 0..f as usize {
                    let p = row + dx * 4;
                    acc[0] += src[p] as u32;
                    acc[1] += src[p + 1] as u32;
                    acc[2] += src[p + 2] as u32;
                    acc[3] += src[p + 3] as u32;
                }
            }
            let o = ((y * nw + x) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (acc[c] / area) as u8;
            }
        }
    }
    from_bgra(nw, nh, &out)
}

/// A BGRA buffer to an image. The image type only builds from the `image` crate's frames, which
/// this crate cannot name, so the pixels go through an uncompressed BMP (a copy, no compression).
pub fn from_bgra(w: u32, h: u32, bgra: &[u8]) -> Result<Arc<RenderImage>, String> {
    decode(bmp(w, h, bgra))
}

/// A 24 bit bottom-up BMP of top-down BGRA rows (alpha dropped: every frame here is opaque, and
/// 24 bit is the one layout every decoder reads the same way).
pub fn bmp(w: u32, h: u32, bgra: &[u8]) -> Vec<u8> {
    let row = (w as usize * 3).div_ceil(4) * 4;
    let header = 14 + 40;
    let size = header + row * h as usize;
    let mut b = Vec::with_capacity(size);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(size as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(header as u32).to_le_bytes());
    // BITMAPINFOHEADER
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(h as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    b.extend_from_slice(&((row * h as usize) as u32).to_le_bytes());
    b.extend_from_slice(&2835i32.to_le_bytes());
    b.extend_from_slice(&2835i32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    let pad = row - w as usize * 3;
    for y in (0..h as usize).rev() {
        let src = &bgra[y * w as usize * 4..(y + 1) * w as usize * 4];
        for px in src.chunks_exact(4) {
            b.extend_from_slice(&px[..3]);
        }
        b.extend(std::iter::repeat_n(0u8, pad));
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_round_trips_through_bmp() {
        let px = [10u8, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255];
        let img = from_bgra(2, 2, &px).expect("decodes");
        let s = img.size(0);
        assert_eq!((s.width.0, s.height.0), (2, 2));
        assert_eq!(img.as_bytes(0).unwrap(), &px);
    }
}
