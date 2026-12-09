//! HEVC tiles into one NV12 buffer: one hardware session through `gpu::open` and/or CPU frame
//! decoders on threads, all taking tiles from one counter.

use super::container::Image;
use gpu::hw::{Codec, CpuFrame, DecodeStatus, DecoderOptions, Device, FrameDecoder, HostCopy, HwDecoder, ParserSink, Pic, SeqFormat};
use gpu::{DeviceOptions, Job, Kind, Pref, WaitMode};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The decoded tiles: one NV12 block per tile row (Y rows, then their UV rows), so each block
/// is a valid NV12 picture of `cols * tile_w` x `tile_h`.
pub struct Grid {
    pub tile_w: u32,
    pub tile_h: u32,
    pub rows: u32,
    pub cols: u32,
    pub data: Vec<u8>,
    /// (full range, matrix) the stream's VUI signals.
    pub vui: Option<(bool, u8)>,
}

impl Grid {
    fn new(img: &Image) -> Result<Grid, String> {
        if !img.tile_w.is_multiple_of(2) || !img.tile_h.is_multiple_of(2) {
            return Err("odd tile size".into());
        }
        let mut g = Grid { tile_w: img.tile_w, tile_h: img.tile_h, rows: img.rows, cols: img.cols, data: Vec::new(), vui: None };
        let n = g.block() * g.rows as usize;
        g.data = Vec::with_capacity(n);
        // every byte is written by a tile
        #[allow(clippy::uninit_vec)]
        unsafe {
            g.data.set_len(n)
        };
        Ok(g)
    }

    pub fn stride(&self) -> usize {
        (self.cols * self.tile_w) as usize
    }

    /// Bytes of one tile row.
    pub fn block(&self) -> usize {
        self.stride() * self.tile_h as usize * 3 / 2
    }

    /// (Y, UV) offsets of tile `i`.
    fn tile_offsets(&self, i: usize) -> (usize, usize) {
        let (r, c) = (i / self.cols as usize, i % self.cols as usize);
        let y = r * self.block() + c * self.tile_w as usize;
        (y, y + self.stride() * self.tile_h as usize)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DecodeInfo {
    pub gpu: Option<String>,
    pub gpu_tiles: usize,
    /// Why the hardware session stopped, if it did.
    pub gpu_error: Option<String>,
    /// Device and session open, then until the first tile was read back.
    pub gpu_open: Duration,
    pub gpu_first: Duration,
    pub cpu_threads: usize,
    pub cpu_tiles: usize,
    pub total: Duration,
}

impl DecodeInfo {
    pub fn summary(&self) -> String {
        let mut v = Vec::new();
        if let Some(g) = &self.gpu {
            v.push(format!("{g} {} tiles", self.gpu_tiles));
        }
        if self.cpu_threads > 0 {
            v.push(format!("CPU {} tiles on {} threads", self.cpu_tiles, self.cpu_threads));
        }
        if let Some(e) = &self.gpu_error {
            v.push(format!("GPU stopped: {e}"));
        }
        v.join(", ")
    }
}

fn check_format(img: &Image) -> Result<(), String> {
    let h = &img.hvcc;
    if h.chroma_format != 1 || h.bit_depth_luma != 8 || h.bit_depth_chroma != 8 {
        return Err(format!("HEVC {}-bit chroma format {}", h.bit_depth_luma, h.chroma_format));
    }
    Ok(())
}

/// The tiles and where they go, shared by every decoder.
struct Work<'a> {
    img: &'a Image,
    base: *mut u8,
    stride: usize,
    offsets: Vec<(usize, usize)>,
    next: AtomicUsize,
    done: AtomicUsize,
    /// Tiles a stopped decoder had taken.
    orphans: Mutex<Vec<usize>>,
    vui: Mutex<Option<(bool, u8)>>,
}

// tiles are disjoint: each is written by the one decoder that took it
unsafe impl Sync for Work<'_> {}

impl Work<'_> {
    fn claim(&self) -> Option<usize> {
        let i = self.next.fetch_add(1, Relaxed);
        if i < self.offsets.len() {
            return Some(i);
        }
        self.orphans.lock().unwrap().pop()
    }

    fn left(&self) -> bool {
        self.next.load(Relaxed) < self.offsets.len() || !self.orphans.lock().unwrap().is_empty()
    }

    /// Copies tile `i` (Y and interleaved UV rows, or I420 when `v` is set).
    ///
    /// # Safety
    /// The caller took tile `i`; the planes hold `tile_h` (`tile_h / 2`) rows at their strides.
    unsafe fn put(&self, i: usize, y: &[u8], ys: usize, uv: &[u8], uvs: usize, v: Option<&[u8]>) {
        let (tw, th) = (self.img.tile_w as usize, self.img.tile_h as usize);
        let (yo, uvo) = self.offsets[i];
        unsafe {
            for r in 0..th {
                std::ptr::copy_nonoverlapping(y[r * ys..r * ys + tw].as_ptr(), self.base.add(yo + r * self.stride), tw);
            }
            for r in 0..th / 2 {
                let d = std::slice::from_raw_parts_mut(self.base.add(uvo + r * self.stride), tw);
                match v {
                    None => d.copy_from_slice(&uv[r * uvs..r * uvs + tw]),
                    Some(v) => {
                        let (u, v) = (&uv[r * uvs..r * uvs + tw / 2], &v[r * uvs..r * uvs + tw / 2]);
                        for ((p, &a), &b) in d.chunks_exact_mut(2).zip(u).zip(v) {
                            p[0] = a;
                            p[1] = b;
                        }
                    }
                }
            }
        }
        self.done.fetch_add(1, Relaxed);
    }
}

// hardware session

const MAP_AT_ONCE: usize = 4;

/// The parser's callbacks and the readback, on the GPU worker's thread.
struct Session<'a> {
    dec: &'a dyn HwDecoder,
    hc: &'a dyn HostCopy,
    work: &'a Work<'a>,
    /// Pinned room for `MAP_AT_ONCE` tiles, or null (read back straight into the grid).
    staging: *mut u8,
    surfaces: i32,
    seq: bool,
    /// Tiles parsed, in order; the decode callback takes the front.
    queue: VecDeque<usize>,
    /// (surface, tile) decoded and not yet read back.
    pending: Vec<(i32, usize)>,
    tiles: usize,
    first: Option<Instant>,
    err: Option<String>,
}

impl Session<'_> {
    fn drain(&mut self) -> Result<(), String> {
        let (tw, th) = (self.work.img.tile_w, self.work.img.tile_h);
        let tile_bytes = (tw * th * 3 / 2) as usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        let pending = std::mem::take(&mut self.pending);
        for (n, chunk) in pending.chunks(MAP_AT_ONCE).enumerate() {
            let mut mapped = Vec::with_capacity(MAP_AT_ONCE);
            let mut res = Ok(());
            for (k, &(idx, tile)) in chunk.iter().enumerate() {
                let st = self.dec.wait_decode_status(idx, &|| Instant::now() < deadline);
                if st != DecodeStatus::Success {
                    res = Err(format!("tile {tile}: decode status {st:?}"));
                    break;
                }
                let (s, p, pitch) = self.dec.map(idx, self.hc.stream());
                if !s.ok() {
                    res = Err(format!("map: {}", self.dec.device().error_text(s)));
                    break;
                }
                mapped.push(p);
                let (dst, stride, uv) = if self.staging.is_null() {
                    let (yo, uvo) = self.work.offsets[tile];
                    (unsafe { self.work.base.add(yo) }, self.work.stride as u32, uvo - yo)
                } else {
                    (unsafe { self.staging.add(k * tile_bytes) }, tw, (tw * th) as usize)
                };
                let bytes = uv + stride as usize * (th as usize / 2);
                let s = unsafe { self.hc.queue_readback(dst, p, pitch, tw, th, stride, uv as u32, bytes as u32, false, false) };
                if !s.ok() {
                    res = Err(format!("readback: {}", self.dec.device().error_text(s)));
                    break;
                }
            }
            if !mapped.is_empty() {
                let s = self.hc.wait_done(true);
                if res.is_ok() && !s.ok() {
                    res = Err(format!("readback wait: {}", self.dec.device().error_text(s)));
                }
            }
            for p in mapped {
                self.dec.unmap(p);
            }
            if let Err(e) = res {
                // what was not read back goes to the other decoders
                self.work.orphans.lock().unwrap().extend(pending[n * MAP_AT_ONCE..].iter().map(|p| p.1));
                return Err(e);
            }
            for (k, &(_, tile)) in chunk.iter().enumerate() {
                if self.staging.is_null() {
                    self.work.done.fetch_add(1, Relaxed);
                } else {
                    let t = unsafe { std::slice::from_raw_parts(self.staging.add(k * tile_bytes), tile_bytes) };
                    let (y, uv) = t.split_at((tw * th) as usize);
                    unsafe { self.work.put(tile, y, tw as usize, uv, tw as usize, None) };
                }
            }
            self.tiles += chunk.len();
            self.first.get_or_insert_with(Instant::now);
        }
        Ok(())
    }

    fn fail(&mut self, e: String) -> i32 {
        self.err.get_or_insert(e);
        0
    }
}

impl ParserSink for Session<'_> {
    fn sequence(&mut self, f: &SeqFormat) -> i32 {
        let (w, h) = ((f.display_area.r - f.display_area.l) as u32, (f.display_area.b - f.display_area.t) as u32);
        if !f.is_420_8bit() || (w, h) != (self.work.img.tile_w, self.work.img.tile_h) {
            return self.fail(format!("tile stream {w}x{h}, chroma {}, {}-bit", f.chroma_format, 8 + f.bit_depth_luma_minus8));
        }
        if self.seq {
            return self.surfaces;
        }
        self.work.vui.lock().unwrap().get_or_insert((f.full_range, f.matrix));
        // room for a batch of tiles before the first readback
        let mut f2 = *f;
        f2.min_num_decode_surfaces = f.min_num_decode_surfaces.max(12);
        let o = DecoderOptions { output_surfaces: MAP_AT_ONCE as u32, square_max: false };
        match self.dec.create_decoder(&f2, f.display_area, (w, h), &o) {
            Ok(c) => {
                self.surfaces = c.num_surfaces as i32;
                self.seq = true;
                self.surfaces
            }
            Err(e) => self.fail(e),
        }
    }

    fn decode(&mut self, pic: Pic) -> i32 {
        let Some(tile) = self.queue.pop_front() else { return self.fail("a picture with no tile".into()) };
        // a surface still waiting for its readback is about to be reused, or the batch is full
        if self.pending.iter().any(|p| p.0 == pic.idx) || self.pending.len() as i32 >= self.surfaces - 2 {
            if let Err(e) = self.drain() {
                self.work.orphans.lock().unwrap().push(tile);
                return self.fail(e);
            }
        }
        let s = self.dec.decode_picture(pic);
        if !s.ok() {
            self.work.orphans.lock().unwrap().push(tile);
            return self.fail(format!("decode_picture: {}", self.dec.device().error_text(s)));
        }
        self.pending.push((pic.idx, tile));
        1
    }
}

/// The device, decode session and readback queue; torn down on a thread of its own when
/// dropped, so the picture does not wait for it.
struct Hw {
    dev: Arc<dyn Device>,
    dec: Option<Box<dyn HwDecoder>>,
    hc: Option<Box<dyn HostCopy>>,
}

impl Drop for Hw {
    fn drop(&mut self) {
        let (Some(dec), hc) = (self.dec.take(), self.hc.take()) else { return };
        let dev = self.dev.clone();
        let td = move || {
            let _cur = dev.enter();
            dec.teardown(&mut || {
                if let Some(hc) = &hc {
                    hc.destroy_events();
                    hc.free_staging();
                }
            });
        };
        // a thread that cannot start leaves the session to process exit
        let _ = std::thread::Builder::new().name("heif-gpu-teardown".into()).spawn(td);
    }
}

/// Takes tiles into one hardware session until none are left. Tiles it took and could not
/// finish go back to the others. `Pref::Gpu`: never the CPU bridge.
fn gpu_worker(work: &Work, info: &Mutex<DecodeInfo>) -> Result<(), String> {
    let t0 = Instant::now();
    let dev = gpu::open(Job::HevcDecode, Pref::Gpu, &DeviceOptions { ordinal: 0, wait: WaitMode::BlockingSync })?;
    if dev.backend().kind == Kind::Cpu {
        return Err("no hardware HEVC decoder".into());
    }
    info.lock().unwrap().gpu = Some(dev.backend().name.to_string());
    if !work.left() {
        return Ok(());
    }
    let _cur = dev.enter();
    let mut hw = Hw { dev: dev.clone(), dec: None, hc: None };
    hw.dec = Some(dev.clone().decoder()?);
    hw.hc = Some(dev.clone().host_copy()?);
    let (dec, hc) = (hw.dec.as_deref().unwrap(), hw.hc.as_deref().unwrap());
    let img = work.img;
    let room = MAP_AT_ONCE * (img.tile_w * img.tile_h * 3 / 2) as usize;
    let staging = if hc.alloc_staging(room) { hc.staging() } else { std::ptr::null_mut() };
    info.lock().unwrap().gpu_open = t0.elapsed();
    let raw = Box::into_raw(Box::new(Session {
        dec,
        hc,
        work,
        staging,
        surfaces: 0,
        seq: false,
        queue: VecDeque::new(),
        pending: Vec::new(),
        tiles: 0,
        first: None,
        err: None,
    }));
    // the parser calls back through this pointer; this thread touches the session only
    // between parse calls, through the same pointer, and frees it after the parser is gone
    let sink: *mut (dyn ParserSink + '_) = raw;
    let sink: *mut dyn ParserSink = unsafe { std::mem::transmute(sink) };
    let res = dec.create_parser(Codec::Hevc, sink).and_then(|()| {
        let (mut au, mut tile) = (Vec::new(), Vec::new());
        while let Some(i) = work.claim() {
            if let Err(e) = img.tile_annexb(i, &mut tile) {
                work.orphans.lock().unwrap().push(i);
                return Err(e);
            }
            au.clear();
            let s = unsafe { &mut *raw };
            if !s.seq && s.queue.is_empty() {
                au.extend_from_slice(&img.hvcc.params);
            }
            au.extend_from_slice(&tile);
            s.queue.push_back(i);
            let st = dec.parse(&au, true, i as i64);
            let s = unsafe { &mut *raw };
            if let Some(e) = s.err.take() {
                return Err(e);
            }
            if !st.ok() {
                return Err(format!("parse: {}", dev.error_text(st)));
            }
        }
        dec.flush();
        let s = unsafe { &mut *raw };
        if let Some(e) = s.err.take() {
            return Err(e);
        }
        s.drain()
    });
    dec.destroy_parser();
    let mut s = unsafe { Box::from_raw(raw) };
    // tiles parsed but never decoded, or decoded and never read back
    work.orphans.lock().unwrap().extend(s.queue.drain(..));
    if res.is_err() {
        work.orphans.lock().unwrap().extend(s.pending.drain(..).map(|p| p.1));
    }
    let mut i = info.lock().unwrap();
    i.gpu_tiles = s.tiles;
    if let Some(f) = s.first {
        i.gpu_first = f - t0;
    }
    res
}

// CPU

/// Takes tiles into a CPU frame decoder (libavcodec through gpu's CPU backend).
fn cpu_worker(work: &Work, backend: &'static dyn gpu::Backend) -> Result<usize, String> {
    let open = || -> Result<Box<dyn FrameDecoder>, String> {
        let mut d = backend.frame_decoder(Codec::Hevc)?;
        d.params(&work.img.hvcc.params)?;
        Ok(d)
    };
    let mut d = open()?;
    let (tw, th) = (work.img.tile_w, work.img.tile_h);
    let take = |i: usize, f: CpuFrame| -> Result<(), String> {
        work.vui.lock().unwrap().get_or_insert((f.full_range, f.matrix));
        if (f.width, f.height) != (tw, th) {
            return Err(format!("tile {i}: {}x{}", f.width, f.height));
        }
        unsafe { work.put(i, f.y, f.y_stride, f.uv, f.uv_stride, f.v) };
        Ok(())
    };
    // a stream that declares reordering holds each picture back
    let mut delayed = false;
    let (mut au, mut n) = (Vec::new(), 0);
    while let Some(i) = work.claim() {
        let r = (|| -> Result<(), String> {
            work.img.tile_annexb(i, &mut au)?;
            if delayed {
                d = open()?;
            }
            if let Some(f) = d.decode(&au)? {
                return take(i, f);
            }
            // the same picture again pushes the first copy out; the next tile needs a fresh decoder
            delayed = true;
            let f = d.decode(&au)?.ok_or_else(|| format!("tile {i}: no picture"))?;
            take(i, f)
        })();
        if let Err(e) = r {
            work.orphans.lock().unwrap().push(i);
            return Err(e);
        }
        n += 1;
    }
    Ok(n)
}

/// CPU decoders on `n` threads (placed on `w`'s CPU sets) until no tile is left: (tiles each
/// decoded, the last error).
fn cpu_workers(work: &Work, backend: &'static dyn gpu::Backend, n: usize, w: &super::Workers) -> (usize, Option<String>) {
    let res: Vec<Result<usize, String>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..n)
            .map(|_| {
                sc.spawn(|| {
                    w.place();
                    cpu_worker(work, backend)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("CPU worker panicked".into()))).collect()
    });
    res.into_iter().fold((0, None), |(k, e), r| match r {
        Ok(t) => (k + t, e),
        Err(x) => (k, Some(x)),
    })
}

/// Every tile, through one hardware session (`hw`) and/or `cpu_threads` CPU decoders taking
/// tiles from one counter. Tiles the hardware could not finish go to `w.threads` CPU decoders.
pub fn tiles(img: &Image, hw: bool, cpu_threads: usize, w: &super::Workers) -> Result<(Grid, DecodeInfo), String> {
    check_format(img)?;
    let t0 = Instant::now();
    let mut grid = Grid::new(img)?;
    let n = img.tiles.len();
    let work = Work {
        img,
        base: grid.data.as_mut_ptr(),
        stride: grid.stride(),
        offsets: (0..n).map(|i| grid.tile_offsets(i)).collect(),
        next: AtomicUsize::new(0),
        done: AtomicUsize::new(0),
        orphans: Mutex::new(Vec::new()),
        vui: Mutex::new(None),
    };
    let info = Mutex::new(DecodeInfo::default());
    let cpu = gpu::choose(Job::HevcDecode, Pref::Cpu);
    let cpu_threads = if cpu.is_ok() { cpu_threads.min(n) } else { 0 };
    let (gpu_res, (cpu_tiles, mut cpu_err)) = std::thread::scope(|sc| {
        // not placed: it mostly waits on the device
        let g = hw.then(|| sc.spawn(|| gpu_worker(&work, &info)));
        let c = match (&cpu, cpu_threads) {
            (Ok(b), 1..) => cpu_workers(&work, *b, cpu_threads, w),
            _ => (0, None),
        };
        (g.map(|h| h.join().unwrap_or_else(|_| Err("GPU worker panicked".into()))), c)
    });
    let mut info = info.into_inner().unwrap();
    (info.cpu_threads, info.cpu_tiles) = (cpu_threads, cpu_tiles);
    if let Some(Err(e)) = gpu_res {
        info.gpu_error = Some(e);
    }
    // the hardware stopped with tiles left
    if let (Ok(b), None, true) = (&cpu, &cpu_err, work.left()) {
        let k = w.threads.clamp(1, n);
        let (t, e) = cpu_workers(&work, *b, k, w);
        info.cpu_tiles += t;
        info.cpu_threads = info.cpu_threads.max(k);
        cpu_err = e;
    }
    let done = work.done.load(Relaxed);
    if done != n {
        let why = [info.gpu_error.clone().map(|e| format!("GPU: {e}")), cpu_err.or(cpu.err()).map(|e| format!("CPU: {e}"))];
        let why: Vec<String> = why.into_iter().flatten().collect();
        return Err(format!("{done} of {n} tiles decoded ({})", why.join("; ")));
    }
    info.total = t0.elapsed();
    grid.vui = work.vui.into_inner().unwrap();
    Ok((grid, info))
}
