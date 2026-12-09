//! JPEG on the CPU: static libjpeg-turbo 3.2 (TurboJPEG API, NASM AVX2 kernels) through
//! `jpegshim.c`. Beat zune-jpeg / jpeg-encoder here: 2.3 vs 3.3 ms decode, 3.2 vs 11 ms encode
//! (1080p, see docs/API.md).

use crate::color::Rgb;
use std::cell::RefCell;
use std::ffi::{c_void, CStr};

extern "C" {
    fn jpg_new(decompress: i32) -> *mut c_void;
    fn jpg_destroy(h: *mut c_void);
    fn jpg_error(h: *mut c_void) -> *const i8;
    fn jpg_free(b: *mut u8);
    fn jpg_encode(h: *mut c_void, px: *const u8, w: i32, pitch: i32, ht: i32, fmt: i32, q: i32, sub: i32, out: *mut *mut u8, size: *mut usize) -> i32;
    fn jpg_encode_i420(h: *mut c_void, y: *const u8, u: *const u8, v: *const u8, sy: i32, su: i32, sv: i32, w: i32, ht: i32, q: i32, out: *mut *mut u8, size: *mut usize) -> i32;
    fn jpg_header(h: *mut c_void, b: *const u8, n: usize, w: *mut i32, ht: *mut i32) -> i32;
    fn jpg_decode(h: *mut c_void, b: *const u8, n: usize, dst: *mut u8, pitch: i32, fmt: i32) -> i32;
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { jpg_destroy(self.0) };
    }
}

thread_local! {
    // TurboJPEG handles are single-threaded; one pair per thread, made on first use
    static ENC: RefCell<Option<Handle>> = const { RefCell::new(None) };
    static DEC: RefCell<Option<Handle>> = const { RefCell::new(None) };
}

fn with<R>(dec: bool, f: impl FnOnce(*mut c_void) -> Result<R, String>) -> Result<R, String> {
    let cell = if dec { &DEC } else { &ENC };
    cell.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            let h = unsafe { jpg_new(dec as i32) };
            if h.is_null() {
                return Err("TurboJPEG: out of memory".into());
            }
            *c = Some(Handle(h));
        }
        f(c.as_ref().unwrap().0)
    })
}

fn err(h: *mut c_void, what: &str) -> String {
    let s = unsafe { CStr::from_ptr(jpg_error(h)) };
    format!("JPEG {what}: {}", s.to_string_lossy())
}

fn fmt(out: Rgb) -> i32 {
    match out {
        Rgb::Bgra => 0,
        Rgb::Rgba => 1,
        Rgb::Rgb => 2,
        Rgb::Bgr => 3,
    }
}

/// Width and height without decoding the image.
pub fn dimensions(data: &[u8]) -> Result<(u32, u32), String> {
    with(true, |h| {
        let (mut w, mut ht) = (0, 0);
        if unsafe { jpg_header(h, data.as_ptr(), data.len(), &mut w, &mut ht) } < 0 {
            return Err(err(h, "headers"));
        }
        Ok((w as u32, ht as u32))
    })
}

/// Decodes into `dst` with row pitch `stride` (at least `width * out.bytes()`); `dst` must
/// hold `stride * height` bytes (see [`dimensions`]).
pub fn decode_into(data: &[u8], out: Rgb, dst: &mut [u8], stride: usize) -> Result<(u32, u32), String> {
    with(true, |h| {
        let (mut w, mut ht) = (0, 0);
        if unsafe { jpg_header(h, data.as_ptr(), data.len(), &mut w, &mut ht) } < 0 {
            return Err(err(h, "headers"));
        }
        let (wu, hu) = (w as usize, ht as usize);
        if stride < wu * out.bytes() || dst.len() < stride * hu {
            return Err(format!("JPEG decode: {w}x{ht} does not fit the buffer"));
        }
        if unsafe { jpg_decode(h, data.as_ptr(), data.len(), dst.as_mut_ptr(), stride as i32, fmt(out)) } < 0 {
            return Err(err(h, "decode"));
        }
        Ok((w as u32, ht as u32))
    })
}

/// Decodes to tightly packed pixels: (pixels, width, height).
pub fn decode(data: &[u8], out: Rgb) -> Result<(Vec<u8>, u32, u32), String> {
    let (w, h) = dimensions(data)?;
    let stride = w as usize * out.bytes();
    let mut px = vec![0u8; stride * h as usize];
    decode_into(data, out, &mut px, stride)?;
    Ok((px, w, h))
}

/// Chroma subsampling of an encoded JPEG.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Subsampling {
    /// 4:2:0, the usual photo/video choice.
    #[default]
    S420,
    S422,
    S444,
}

fn take(h: *mut c_void, r: i32, buf: *mut u8, size: usize, what: &str) -> Result<Vec<u8>, String> {
    if r < 0 {
        if !buf.is_null() {
            unsafe { jpg_free(buf) };
        }
        return Err(err(h, what));
    }
    let v = unsafe { std::slice::from_raw_parts(buf, size) }.to_vec();
    unsafe { jpg_free(buf) };
    Ok(v)
}

/// Encodes packed pixels with row pitch `stride`; quality 1..=100.
pub fn encode(px: &[u8], width: u32, height: u32, stride: usize, input: Rgb, quality: u8, sub: Subsampling) -> Result<Vec<u8>, String> {
    if stride < width as usize * input.bytes() || px.len() < stride * (height as usize - 1) + width as usize * input.bytes() {
        return Err(format!("JPEG encode: buffer too small for {width}x{height}"));
    }
    let s = match sub {
        Subsampling::S420 => 0,
        Subsampling::S422 => 1,
        Subsampling::S444 => 2,
    };
    with(false, |h| {
        let (mut buf, mut size) = (std::ptr::null_mut(), 0usize);
        let r = unsafe { jpg_encode(h, px.as_ptr(), width as i32, stride as i32, height as i32, fmt(input), quality.clamp(1, 100) as i32, s, &mut buf, &mut size) };
        take(h, r, buf, size, "encode")
    })
}

/// Encodes an I420 picture as a 4:2:0 JPEG without going through RGB. JPEG (JFIF) means
/// full-range BT.601 YCbCr, so this is exact only for such pictures; others need
/// [`crate::color::i420_to_rgb`] then [`encode`] (or colours shift slightly).
pub fn encode_i420(p: &crate::Planes, quality: u8) -> Result<Vec<u8>, String> {
    with(false, |h| {
        let (mut buf, mut size) = (std::ptr::null_mut(), 0usize);
        let r = unsafe {
            jpg_encode_i420(h, p.y.as_ptr(), p.u.as_ptr(), p.v.as_ptr(), p.stride_y as i32, p.stride_u as i32, p.stride_v as i32, p.width as i32, p.height as i32, quality.clamp(1, 100) as i32, &mut buf, &mut size)
        };
        take(h, r, buf, size, "encode")
    })
}
