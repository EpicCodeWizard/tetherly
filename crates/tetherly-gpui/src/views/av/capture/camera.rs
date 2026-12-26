//! The camera preview's source: Tetherly's Media Foundation camera ("<phone> Webcam (Tether)",
//! else the DirectShow one if Media Foundation lists it) read with an `IMFSourceReader` that
//! converts to 32-bit BGRA. Frames larger than the preview needs are box-scaled down on this
//! thread, so the UI thread uploads a quarter of a 1080p frame.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::Report;
use crate::views::av::model::Phase;

/// Wider than this is scaled down by a whole factor (1920 becomes 960).
const MAX_W: u32 = 1280;

/// One picture, tightly packed BGRA rows.
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// The newest picture and spare buffers, shared by the thread and the UI.
#[derive(Default)]
pub struct FrameSlot {
    latest: Mutex<Option<Frame>>,
    spare: Mutex<Vec<Vec<u8>>>,
    pub pending: Arc<AtomicBool>,
}

impl FrameSlot {
    /// The UI's read: the newest picture, if one came since the last read.
    pub fn take(&self) -> Option<Frame> {
        self.pending.store(false, Ordering::Release);
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// A read picture's buffer back for reuse.
    pub fn recycle(&self, f: Frame) {
        let mut s = self.spare.lock().unwrap_or_else(|e| e.into_inner());
        if s.len() < 3 {
            s.push(f.data);
        }
    }

    fn buffer(&self, len: usize) -> Vec<u8> {
        let mut b = self.spare.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default();
        b.resize(len, 0);
        b
    }

    fn put(&self, f: Frame) {
        let old = self.latest.lock().unwrap_or_else(|e| e.into_inner()).replace(f);
        if let Some(old) = old {
            self.recycle(old);
        }
    }

    pub fn clear(&self) {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

/// A running camera preview; dropping it stops the thread.
pub struct CameraCapture {
    stop: Arc<AtomicBool>,
    #[cfg(windows)]
    source: Arc<Mutex<Option<imp::Source>>>,
}

impl CameraCapture {
    pub fn start(slot: Arc<FrameSlot>, report: Report) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        {
            let source = Arc::new(Mutex::new(None));
            let (s, src) = (stop.clone(), source.clone());
            let _ = std::thread::Builder::new().name("av-camera-preview".into()).spawn(move || imp::run(&s, &src, &slot, &report));
            CameraCapture { stop, source }
        }
        #[cfg(not(windows))]
        {
            let _ = slot;
            report.phase(Phase::Missing, "");
            CameraCapture { stop }
        }
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // a blocked ReadSample returns once its source shuts down; off the UI thread
        #[cfg(windows)]
        if let Some(src) = self.source.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = std::thread::Builder::new().name("av-camera-stop".into()).spawn(move || src.shutdown());
        }
    }
}

/// Copies `h` rows of `w` BGRA pixels from `src` (rows `pitch` bytes apart, negative for
/// bottom-up) into `dst`, box-averaging `f` x `f` blocks, with opaque alpha.
fn pack(src: *const u8, pitch: isize, w: u32, h: u32, f: u32, dst: &mut [u8]) {
    let (ow, oh) = ((w / f) as usize, (h / f) as usize);
    let f = f as usize;
    if f == 1 {
        for y in 0..oh {
            let row = unsafe { std::slice::from_raw_parts(src.offset(y as isize * pitch), ow * 4) };
            let out = &mut dst[y * ow * 4..(y + 1) * ow * 4];
            out.copy_from_slice(row);
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        return;
    }
    let n = (f * f) as u32;
    let mut acc = vec![0u32; ow * 3];
    for y in 0..oh {
        acc.iter_mut().for_each(|a| *a = 0);
        for dy in 0..f {
            let row = unsafe { std::slice::from_raw_parts(src.offset((y * f + dy) as isize * pitch), ow * f * 4) };
            for (x, a) in acc.chunks_exact_mut(3).enumerate() {
                for dx in 0..f {
                    let p = &row[(x * f + dx) * 4..];
                    a[0] += p[0] as u32;
                    a[1] += p[1] as u32;
                    a[2] += p[2] as u32;
                }
            }
        }
        let out = &mut dst[y * ow * 4..(y + 1) * ow * 4];
        for (px, a) in out.chunks_exact_mut(4).zip(acc.chunks_exact(3)) {
            px[0] = (a[0] / n) as u8;
            px[1] = (a[1] / n) as u8;
            px[2] = (a[2] / n) as u8;
            px[3] = 255;
        }
    }
}

/// One BT.709 limited-range pixel to BGRA.
#[inline(always)]
fn yuv(l: i32, u: i32, v: i32, px: &mut [u8]) {
    let (c, d, e) = (298 * (l - 16) + 128, u - 128, v - 128);
    px[0] = ((c + 541 * d) >> 8).clamp(0, 255) as u8;
    px[1] = ((c - 55 * d - 136 * e) >> 8).clamp(0, 255) as u8;
    px[2] = ((c + 459 * e) >> 8).clamp(0, 255) as u8;
    px[3] = 255;
}

/// Converts NV12 (`y` rows and the interleaved `uv` rows, both `pitch` bytes apart) of a `w` x
/// `h` picture to BGRA, a `f` x `f` luma average per pixel: one pass at the size shown, instead
/// of Media Foundation's full-size conversion.
fn nv12(y: *const u8, uv: *const u8, pitch: usize, w: u32, h: u32, f: u32, dst: &mut [u8]) {
    let (ow, oh, f) = ((w / f) as usize, (h / f) as usize, f as usize);
    if f == 2 {
        // the common case (1080p shown at 540): each pixel is one chroma sample and four luma
        for oy in 0..oh {
            let (r0, r1, c) = unsafe {
                (
                    std::slice::from_raw_parts(y.add(2 * oy * pitch), 2 * ow),
                    std::slice::from_raw_parts(y.add((2 * oy + 1) * pitch), 2 * ow),
                    std::slice::from_raw_parts(uv.add(oy * pitch), 2 * ow),
                )
            };
            let out = &mut dst[oy * ow * 4..(oy + 1) * ow * 4];
            for (((px, a), b), c) in out.chunks_exact_mut(4).zip(r0.chunks_exact(2)).zip(r1.chunks_exact(2)).zip(c.chunks_exact(2)) {
                let l = (a[0] as i32 + a[1] as i32 + b[0] as i32 + b[1] as i32 + 2) >> 2;
                yuv(l, c[0] as i32, c[1] as i32, px);
            }
        }
        return;
    }
    let n = (f * f) as i32;
    for oy in 0..oh {
        let crow = unsafe { std::slice::from_raw_parts(uv.add((oy * f / 2) * pitch), (ow * f).div_ceil(2) * 2) };
        let rows: Vec<&[u8]> = (0..f).map(|dy| unsafe { std::slice::from_raw_parts(y.add((oy * f + dy) * pitch), ow * f) }).collect();
        let out = &mut dst[oy * ow * 4..(oy + 1) * ow * 4];
        for (ox, px) in out.chunks_exact_mut(4).enumerate() {
            let sum: i32 = rows.iter().map(|r| r[ox * f..ox * f + f].iter().map(|v| *v as i32).sum::<i32>()).sum();
            let ci = (ox * f / 2) * 2;
            yuv(sum / n, crow[ci] as i32, crow[ci + 1] as i32, px);
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::core::{Interface, PWSTR};

    use super::super::{Com, RELOOK, Report, nap};
    use super::{Frame, FrameSlot, MAX_W, Phase, nv12, pack};
    use crate::i18n::tf;

    /// The media source, shut down from another thread to end a blocked read.
    pub struct Source(IMFMediaSource);
    // media sources are free-threaded; Shutdown is the only call made from elsewhere
    unsafe impl Send for Source {}

    impl Source {
        pub fn shutdown(self) {
            unsafe {
                let _ = self.0.Shutdown();
            }
        }
    }

    struct Mf;
    impl Mf {
        fn start() -> Option<Mf> {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).ok().map(|_| Mf) }
        }
    }
    impl Drop for Mf {
        fn drop(&mut self) {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }

    pub fn run(stop: &AtomicBool, source: &Mutex<Option<Source>>, slot: &FrameSlot, report: &Report) {
        let Some(_com) = Com::init() else {
            report.phase(Phase::Error, "COM");
            return;
        };
        let Some(_mf) = Mf::start() else {
            report.phase(Phase::Error, "Media Foundation");
            return;
        };
        report.phase(Phase::Looking, "");
        let mut missing_sent = false;
        while !stop.load(Ordering::Acquire) {
            let Some((activate, name)) = find() else {
                if !missing_sent {
                    report.phase(Phase::Missing, "");
                    missing_sent = true;
                }
                if !nap(stop, RELOOK) {
                    break;
                }
                continue;
            };
            match stream(stop, &activate, &name, source, slot, report) {
                // the camera went away or the stream ended
                Ok(()) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    report.phase(Phase::Missing, "");
                    missing_sent = true;
                }
                Err(e) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    report.phase(Phase::Error, e.message());
                    return;
                }
            }
            let _ = unsafe { activate.ShutdownObject() };
            if !nap(stop, RELOOK) {
                break;
            }
        }
        slot.clear();
    }

    /// The camera to preview: the Media Foundation one, else the DirectShow one.
    fn find() -> Option<(IMFActivate, String)> {
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1).ok()?;
            let attrs = attrs?;
            attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID).ok()?;
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut n = 0u32;
            MFEnumDeviceSources(&attrs, &mut list, &mut n).ok()?;
            let mut found: Vec<(IMFActivate, String)> = Vec::new();
            for i in 0..n as usize {
                if let Some(a) = (*list.add(i)).take() {
                    let name = friendly_name(&a);
                    found.push((a, name));
                }
            }
            if !list.is_null() {
                CoTaskMemFree(Some(list as *const _));
            }
            let pick = found
                .iter()
                .position(|(_, n)| n.contains("Webcam (Tether)"))
                .or_else(|| found.iter().position(|(_, n)| n.contains("Webcam (Tether fast)")))?;
            Some(found.swap_remove(pick))
        }
    }

    unsafe fn friendly_name(a: &IMFActivate) -> String {
        unsafe {
            let mut s = PWSTR::null();
            let mut len = 0u32;
            if a.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut s, &mut len).is_err() || s.is_null() {
                return String::new();
            }
            let out = s.to_string().unwrap_or_default();
            CoTaskMemFree(Some(s.0 as *const _));
            out
        }
    }

    struct Shape {
        /// the picture shown (the display aperture when the surface is padded)
        w: u32,
        h: u32,
        /// the surface's rows: NV12's chroma starts after them
        surface_h: u32,
        stride: i32,
        fps: Option<u32>,
        nv12: bool,
    }

    unsafe fn shape(reader: &IMFSourceReader, nv12: bool) -> windows::core::Result<Shape> {
        unsafe {
            let mt = reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;
            let size = mt.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (sw, sh) = ((size >> 32) as u32, size as u32);
            let bpp = if nv12 { 1 } else { 4 };
            let stride = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or((sw * bpp) as i32);
            let fps = mt.GetUINT64(&MF_MT_FRAME_RATE).ok().and_then(|r| {
                let (n, d) = ((r >> 32) as u32, r as u32);
                (d > 0 && n > 0).then(|| (n as f64 / d as f64).round() as u32)
            });
            // a decoder's 1088-row surface shows 1080 of them
            let mut area = MFVideoArea::default();
            let blob = std::slice::from_raw_parts_mut(&mut area as *mut MFVideoArea as *mut u8, std::mem::size_of::<MFVideoArea>());
            let (w, h) = match mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, blob, None) {
                Ok(()) if area.Area.cx > 0 && area.Area.cy > 0 => ((area.Area.cx as u32).min(sw), (area.Area.cy as u32).min(sh)),
                _ => (sw, sh),
            };
            Ok(Shape { w, h, surface_h: sh, stride, fps, nv12 })
        }
    }

    /// Streams until the camera goes away (Ok) or cannot open (Err).
    fn stream(
        stop: &AtomicBool,
        activate: &IMFActivate,
        name: &str,
        source: &Mutex<Option<Source>>,
        slot: &FrameSlot,
        report: &Report,
    ) -> windows::core::Result<()> {
        unsafe {
            let src: IMFMediaSource = activate.ActivateObject()?;
            *source.lock().unwrap_or_else(|e| e.into_inner()) = Some(Source(src.clone()));
            // the drop may have come between the look and the activation
            if stop.load(Ordering::Acquire) {
                let _ = src.Shutdown();
                return Ok(());
            }
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
            // a conversion only when the camera's format is neither NV12 nor BGRA
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromMediaSource(&src, &attrs)?;
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            reader.SetStreamSelection(video, true)?;
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            // NV12 is what the camera sends: converted here at the size shown, a quarter of the work
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            let mut is_nv12 = true;
            if reader.SetCurrentMediaType(video, None, &mt).is_err() {
                is_nv12 = false;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_ARGB32)?;
                if reader.SetCurrentMediaType(video, None, &mt).is_err() {
                    mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                    reader.SetCurrentMediaType(video, None, &mt)?;
                }
            }
            let mut sh = shape(&reader, is_nv12)?;
            report.phase(Phase::Waiting, name);
            let mut live = false;
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                let mut flags = 0u32;
                let mut sample: Option<IMFSample> = None;
                if reader.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample)).is_err() {
                    return Ok(());
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                    return Ok(());
                }
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                    sh = shape(&reader, is_nv12)?;
                }
                let Some(sample) = sample else { continue };
                if sh.w == 0 || sh.h == 0 {
                    continue;
                }
                // NV12 halves by at least 2 when wide, so a chroma sample covers each pixel
                let f = sh.w.div_ceil(MAX_W).max(1);
                let (ow, oh) = (sh.w / f, sh.h / f);
                let mut data = slot.buffer((ow * oh * 4) as usize);
                if copy(&sample, &sh, f, &mut data).is_err() {
                    slot.recycle(Frame { w: ow, h: oh, data });
                    continue;
                }
                slot.put(Frame { w: ow, h: oh, data });
                if !live {
                    live = true;
                    let detail = match sh.fps {
                        Some(fps) => tf("camera.previewSizeFps", &[("width", &sh.w), ("height", &sh.h), ("fps", &fps)]),
                        None => tf("camera.previewSize", &[("width", &sh.w), ("height", &sh.h)]),
                    };
                    report.phase(Phase::Live, detail.to_string());
                }
                report.data();
            }
        }
    }

    unsafe fn copy(sample: &IMFSample, sh: &Shape, f: u32, dst: &mut [u8]) -> windows::core::Result<()> {
        unsafe {
            let buf = sample.GetBufferByIndex(0)?;
            // a 2-D buffer knows its own pitch, bottom-up included
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                let mut scan0: *mut u8 = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut scan0, &mut pitch)?;
                if !scan0.is_null() {
                    if sh.nv12 && pitch > 0 && pitch as u32 >= sh.w {
                        let p = pitch as usize;
                        nv12(scan0, scan0.add(p * sh.surface_h as usize), p, sh.w, sh.h, f, dst);
                    } else if !sh.nv12 && pitch.unsigned_abs() >= sh.w * 4 {
                        pack(scan0, pitch as isize, sh.w, sh.h, f, dst);
                    }
                }
                b2.Unlock2D()?;
                return Ok(());
            }
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len))?;
            let pitch = sh.stride as isize;
            let a = pitch.unsigned_abs();
            if !p.is_null() {
                if sh.nv12 && pitch > 0 && a >= sh.w as usize && len as usize >= a * sh.surface_h as usize * 3 / 2 {
                    nv12(p, p.add(a * sh.surface_h as usize), a, sh.w, sh.h, f, dst);
                } else if !sh.nv12 && len as usize >= a * sh.h as usize && a >= (sh.w * 4) as usize {
                    let first = if pitch < 0 { p.add(a * (sh.h as usize - 1)) } else { p };
                    pack(first, pitch, sh.w, sh.h, f, dst);
                }
            }
            buf.Unlock()?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{nv12, pack};

    #[test]
    fn nv12_grey_and_red_convert_and_halve() {
        // 4x2 picture: luma 126 everywhere (mid grey), chroma neutral then red-ish
        let pitch = 4;
        let y = vec![126u8; pitch * 2];
        let uv = vec![128u8, 128, 90, 240];
        let mut out = vec![0u8; 2 * 1 * 4];
        nv12(y.as_ptr(), uv.as_ptr(), pitch, 4, 2, 2, &mut out);
        // grey: (126 - 16) * 1.164 = 128
        assert_eq!(&out[..4], &[128, 128, 128, 255]);
        // the second pixel reads the second chroma pair: more red than blue
        assert!(out[6] > out[4], "{:?}", &out[4..]);
        let mut full = vec![0u8; 4 * 2 * 4];
        nv12(y.as_ptr(), uv.as_ptr(), pitch, 4, 2, 1, &mut full);
        assert_eq!(&full[..4], &[128, 128, 128, 255]);
    }

    #[test]
    fn packing_halves_and_keeps_alpha_opaque() {
        // 4x2 pixels, bottom-up: pitch negative from the last row
        let mut src = vec![0u8; 4 * 2 * 4];
        for (i, px) in src.chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[i as u8 * 10, 0, 0, 0]);
        }
        let mut out = vec![0u8; 2 * 1 * 4];
        pack(src.as_ptr(), 16, 4, 2, 2, &mut out);
        // the first 2x2 block: pixels 0, 1, 4, 5 -> (0 + 10 + 40 + 50) / 4
        assert_eq!(out[0], 25);
        assert_eq!(out[3], 255);
        let mut same = vec![0u8; 4 * 2 * 4];
        pack(unsafe { src.as_ptr().add(16) }, -16, 4, 2, 1, &mut same);
        assert_eq!(same[0], 40);
        assert!(same.chunks_exact(4).all(|p| p[3] == 255));
    }
}
