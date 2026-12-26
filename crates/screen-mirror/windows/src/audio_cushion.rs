//! Phone audio between T0 and the WASAPI render thread: a lock-free PCM ring and a PI cushion
//! that holds the ring's trough at a target by resampling, and drops late audio at once.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const SRC_RATE: u32 = 48000;
/// How far the trough may sit above the cushion before the excess is dropped (a drop is audible).
const LATE_SLACK_MS: f64 = 1.0;
/// A packet this close before a device period counts as late for that period's trough.
const SLIP_US: u64 = 1500;

pub fn now_us() -> u64 {
    crate::qpc::ticks_to_us(crate::qpc::qpc() as i64) as u64
}

pub struct PcmRing {
    buf: UnsafeCell<Box<[u32]>>, // one stereo s16 frame per slot
    mask: u64,
    head: AtomicU64,
    tail: AtomicU64,
    pub overflow: AtomicU64,
    pub max_push: AtomicU32,
    last_push_us: AtomicU64,
    last_push_frames: AtomicU32,
}

unsafe impl Sync for PcmRing {}
unsafe impl Send for PcmRing {}

impl PcmRing {
    pub fn new(frames_pow2: usize) -> PcmRing {
        assert!(frames_pow2.is_power_of_two());
        PcmRing {
            buf: UnsafeCell::new(vec![0u32; frames_pow2].into_boxed_slice()),
            mask: frames_pow2 as u64 - 1,
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            overflow: AtomicU64::new(0),
            max_push: AtomicU32::new(0),
            last_push_us: AtomicU64::new(0),
            last_push_frames: AtomicU32::new(0),
        }
    }

    pub fn capacity(&self) -> u64 {
        self.mask + 1
    }

    pub fn push(&self, pcm: &[u8]) -> u32 {
        self.push_at(pcm, now_us())
    }

    /// Reserves room for `frames`; the excess counts as overflow. Returns (head, frames that fit).
    fn reserve(&self, frames: u64) -> (u64, u64) {
        self.max_push.fetch_max(frames as u32, Ordering::Relaxed);
        let h = self.head.load(Ordering::Relaxed);
        let free = self.capacity() - (h - self.tail.load(Ordering::Acquire));
        if frames > free {
            self.overflow.fetch_add(frames - free, Ordering::Relaxed);
        }
        (h, frames.min(free))
    }

    fn commit(&self, h: u64, n: u64, at_us: u64) -> u32 {
        self.last_push_frames.store(n as u32, Ordering::Relaxed);
        self.last_push_us.store(at_us, Ordering::Relaxed);
        self.head.store(h + n, Ordering::Release);
        n as u32
    }

    /// One packet of packed frames (left in the low 16 bits), e.g. converted from float.
    pub fn push_frames_at(&self, frames: impl ExactSizeIterator<Item = u32>, at_us: u64) -> u32 {
        let (h, n) = self.reserve(frames.len() as u64);
        let buf = unsafe { (*self.buf.get()).as_mut_ptr() };
        for (k, v) in frames.take(n as usize).enumerate() {
            unsafe { *buf.add(((h + k as u64) & self.mask) as usize) = v };
        }
        self.commit(h, n, at_us)
    }

    pub fn push_at(&self, pcm: &[u8], at_us: u64) -> u32 {
        let (h, n) = self.reserve((pcm.len() / 4) as u64);
        let at = h & self.mask;
        let first = n.min(self.capacity() - at);
        unsafe {
            let ring = (*self.buf.get()).as_mut_ptr() as *mut u8;
            std::ptr::copy_nonoverlapping(
                pcm.as_ptr(),
                ring.add(at as usize * 4),
                first as usize * 4,
            );
            std::ptr::copy_nonoverlapping(
                pcm.as_ptr().add(first as usize * 4),
                ring,
                (n - first) as usize * 4,
            );
        }
        self.commit(h, n, at_us)
    }

    pub fn fill(&self) -> u64 {
        self.head.load(Ordering::Acquire) - self.tail.load(Ordering::Acquire)
    }

    #[inline]
    fn frame(&self, i: u64) -> (f32, f32) {
        let t = self.tail.load(Ordering::Relaxed);
        let v = unsafe {
            *(*self.buf.get())
                .as_ptr()
                .add(((t + i) & self.mask) as usize)
        };
        (
            (v as u16 as i16) as f32 * (1.0 / 32768.0),
            ((v >> 16) as u16 as i16) as f32 * (1.0 / 32768.0),
        )
    }

    fn advance(&self, n: u64) -> u64 {
        let n = n.min(self.fill());
        self.tail.fetch_add(n, Ordering::Release);
        n
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CushionConfig {
    pub target_ms: f64,
    pub max_ppm: f64,
    /// 1000 ppm/ms with 250 ppm/ms/s: critically damped, about 2 s time constant.
    pub gain_ppm_per_ms: f64,
    pub integral_ppm_per_ms_s: f64,
    /// Must span the beat of device period against packet interval, or the trough reads high.
    pub window_ms: f64,
    pub horizon: usize,
    pub grow_ms: f64,
    pub max_target_ms: f64,
}

impl Default for CushionConfig {
    fn default() -> Self {
        CushionConfig {
            target_ms: 2.0,
            max_ppm: 2000.0,
            gain_ppm_per_ms: 500.0,
            integral_ppm_per_ms_s: 60.0,
            window_ms: 250.0,
            horizon: 4,
            grow_ms: 0.5,
            max_target_ms: 20.0,
        }
    }
}

pub struct Cushion {
    cfg: CushionConfig,
    src_rate: u32,
    dst_rate: u32,
    period: u32,
    base_step: f64,
    pos: f64,
    /// The frame just before the ring's tail (the resampler's left tap).
    prev: (f32, f32),
    primed: bool,
    target_ms: f64,
    ppm: f64,
    integral: f64,
    trough: i64,
    window_left: i64,
    hist: [i64; 16],
    hist_n: usize,
    last_trough_ms: f64,
    pub underruns: u64,
    pub dropped: u64,
}

impl Cushion {
    pub fn new(cfg: CushionConfig, dst_rate: u32, period_frames: u32) -> Cushion {
        Cushion::with_rates(cfg, SRC_RATE, dst_rate, period_frames)
    }

    pub fn with_rates(cfg: CushionConfig, src_rate: u32, dst_rate: u32, period_frames: u32) -> Cushion {
        let mut c = Cushion {
            cfg,
            src_rate,
            dst_rate,
            period: period_frames.max(1),
            base_step: src_rate as f64 / dst_rate as f64,
            pos: 0.0,
            prev: (0.0, 0.0),
            primed: false,
            target_ms: cfg.target_ms,
            ppm: 0.0,
            integral: 0.0,
            trough: i64::MAX,
            window_left: 0,
            hist: [0; 16],
            hist_n: 0,
            last_trough_ms: 0.0,
            underruns: 0,
            dropped: 0,
        };
        c.reset_window();
        c
    }

    fn reset_history(&mut self) {
        self.hist_n = 0;
        self.reset_window();
    }

    fn reset_window(&mut self) {
        self.trough = i64::MAX;
        self.window_left = (self.cfg.window_ms * self.dst_rate as f64 / 1000.0) as i64;
    }

    fn ms_to_src(&self, ms: f64) -> f64 {
        ms * self.src_rate as f64 / 1000.0
    }

    pub fn target_ms(&self) -> f64 {
        self.target_ms
    }
    pub fn ppm(&self) -> f64 {
        self.ppm
    }
    pub fn primed(&self) -> bool {
        self.primed
    }
    pub fn last_trough_ms(&self) -> f64 {
        self.last_trough_ms
    }
    pub fn period_ms(&self) -> f64 {
        self.period as f64 * 1000.0 / self.dst_rate as f64
    }

    pub fn render(&mut self, ring: &PcmRing, out: &mut [f32], frames: u32, now_us: u64) -> u32 {
        let out = &mut out[..frames as usize * 2];
        let need = frames as f64 * self.base_step * (1.0 + self.cfg.max_ppm * 1e-6) + 2.0;
        let target = self.ms_to_src(self.target_ms);
        let fill = ring.fill() as f64;
        // primed right after a packet landed (top of the sawtooth): keep a packet above the cushion
        let packet = ring.max_push.load(Ordering::Relaxed) as f64;
        if !self.primed {
            if fill + 1e-9 < need + target + packet {
                out.fill(0.0);
                return 0;
            }
            let keep = (need + target + packet + 0.5) as u64;
            self.dropped += ring.advance(ring.fill().saturating_sub(keep));
            self.primed = true;
            self.pos = 0.0;
            self.prev = ring.frame(0);
            self.reset_history();
        } else {
            let hard = (2.0 * packet).max(self.ms_to_src(30.0));
            if fill - need > target + hard {
                let keep = (need + target + packet) as u64;
                self.dropped += ring.advance(ring.fill().saturating_sub(keep));
                self.reset_history();
            }
        }
        let step = self.base_step * (1.0 + self.ppm * 1e-6);
        let avail = ring.fill();
        let mut i = 0usize;
        while i < frames as usize {
            let i0 = self.pos as u64;
            if i0 + 2 >= avail {
                break;
            }
            let frac = (self.pos - i0 as f64) as f32;
            let p0 = if i0 == 0 { self.prev } else { ring.frame(i0 - 1) };
            let (l, r) = hermite(p0, ring.frame(i0), ring.frame(i0 + 1), ring.frame(i0 + 2), frac);
            out[i * 2] = l;
            out[i * 2 + 1] = r;
            self.pos += step;
            i += 1;
        }
        let used = self.pos as u64;
        if used != 0 && used <= avail {
            self.prev = ring.frame(used - 1);
        }
        ring.advance(used);
        self.pos -= used as f64;
        if i < frames as usize {
            out[i * 2..].fill(0.0);
            self.underruns += 1;
            self.primed = false;
            if self.target_ms + self.cfg.grow_ms <= self.cfg.max_target_ms {
                self.target_ms += self.cfg.grow_ms;
            }
            return frames - i as u32;
        }
        let mut left = ring.fill() as i64;
        let slip = SLIP_US.max((self.period_ms() * 1000.0) as u64);
        if now_us.saturating_sub(ring.last_push_us.load(Ordering::Relaxed)) < slip {
            left -= ring.last_push_frames.load(Ordering::Relaxed) as i64;
        }
        self.trough = self.trough.min(left);
        self.window_left -= frames as i64;
        if self.window_left <= 0 {
            self.end_window(ring);
        }
        0
    }

    fn end_window(&mut self, ring: &PcmRing) {
        let k = self.cfg.horizon.clamp(1, self.hist.len());
        self.hist[self.hist_n % k] = self.trough;
        self.hist_n += 1;
        let trough = *self.hist[..self.hist_n.min(k)].iter().min().unwrap();
        let trough_ms = trough as f64 * 1000.0 / self.src_rate as f64;
        self.last_trough_ms = trough_ms;
        let win_s = self.cfg.window_ms / 1000.0;
        // late audio: drop the excess now rather than slew it off at 2 ms per second
        if self.hist_n >= k && trough_ms > self.target_ms + LATE_SLACK_MS {
            let excess = (trough - self.ms_to_src(self.target_ms) as i64).max(0) as u64;
            self.dropped += ring.advance(excess);
            self.reset_history();
            self.ppm = self.integral; // the proportional part answered the excess just dropped
            return;
        }
        let err = trough_ms - self.target_ms;
        let max = self.cfg.max_ppm;
        let p = err * self.cfg.gain_ppm_per_ms;
        // anti-windup: no integration while the output is pinned in the error's direction
        if (p + self.integral).abs() < max || (p + self.integral).signum() != err.signum() {
            self.integral =
                (self.integral + err * self.cfg.integral_ppm_per_ms_s * win_s).clamp(-max, max);
        }
        self.ppm = (p + self.integral).clamp(-max, max);
        self.reset_window();
    }
}

/// 4-point, 3rd-order Hermite between `p1` and `p2`. Half a sample off at 48 kHz it loses 0.5 dB
/// at 10 kHz where linear interpolation loses 2 dB.
#[inline]
fn hermite(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), t: f32) -> (f32, f32) {
    let h = |a: f32, b: f32, c: f32, d: f32| {
        let c1 = 0.5 * (c - a);
        let c2 = a - 2.5 * b + 2.0 * c - 0.5 * d;
        let c3 = 0.5 * (d - a) + 1.5 * (b - c);
        ((c3 * t + c2) * t + c1) * t + b
    };
    (h(p0.0, p1.0, p2.0, p3.0), h(p0.1, p1.1, p2.1, p3.1))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SimResult {
    pub underruns: u64,
    pub dropped_ms: f64,
    pub max_delay_ms: f64,
    pub mean_delay_ms: f64,
    pub final_ppm: f64,
    pub final_target_ms: f64,
}

pub fn simulate(
    dst_rate: u32,
    period: u32,
    packet: u32,
    offset_ppm: f64,
    jitter_ms: f64,
    seconds: f64,
    cfg: CushionConfig,
) -> SimResult {
    let ring = PcmRing::new(1 << 15);
    let mut c = Cushion::new(cfg, dst_rate, period);
    let pkt_s = packet as f64 / SRC_RATE as f64 / (1.0 + offset_ppm * 1e-6);
    let per_s = period as f64 / dst_rate as f64;
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    let mut next_rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let bytes: Vec<u8> = (0..packet * 4).map(|k| (k * 7) as u8).collect();
    let mut out = vec![0f32; period as usize * 2];
    let (mut k, mut m) = (0u64, 1u64);
    let mut next_pkt = next_rand() * jitter_ms / 1000.0;
    let (mut sum, mut n, mut max) = (0.0, 0u64, 0f64);
    let mut underruns_settled = 0;
    loop {
        let t_render = m as f64 * per_s;
        if t_render > seconds {
            break;
        }
        if next_pkt <= t_render {
            ring.push_at(&bytes, (next_pkt * 1e6) as u64);
            k += 1;
            next_pkt = (k as f64 * pkt_s + next_rand() * jitter_ms / 1000.0).max(next_pkt);
            continue;
        }
        c.render(&ring, &mut out, period, (t_render * 1e6) as u64);
        if t_render > 1.0 {
            let d = ring.fill() as f64 * 1000.0 / SRC_RATE as f64;
            sum += d;
            n += 1;
            max = max.max(d);
            underruns_settled = c.underruns;
        }
        m += 1;
    }
    SimResult {
        underruns: underruns_settled,
        dropped_ms: c.dropped as f64 * 1000.0 / SRC_RATE as f64,
        max_delay_ms: max,
        mean_delay_ms: if n != 0 { sum / n as f64 } else { 0.0 },
        final_ppm: c.ppm,
        final_target_ms: c.target_ms,
    }
}

pub fn self_check() -> Result<String, String> {
    let cases = [
        // dst rate, period, packet, clock offset, jitter
        (48000, 480, 1024, -500.0, 1.0),
        (48000, 128, 480, 300.0, 1.5),
        (44100, 448, 480, 800.0, 1.5),
    ];
    let mut worst = 0f64;
    for (rate, period, packet, ppm, jit) in cases {
        let r = simulate(
            rate,
            period,
            packet,
            ppm,
            jit,
            60.0,
            CushionConfig::default(),
        );
        let bound = CushionConfig::default().target_ms
            + packet as f64 * 1000.0 / SRC_RATE as f64
            + period as f64 * 1000.0 / rate as f64
            + jit
            + 1.0;
        if r.underruns != 0 || r.max_delay_ms > bound {
            return Err(format!(
                "{rate} Hz, period {period}, packets of {packet}, {ppm:+} ppm, jitter {jit} ms: {} underruns, delay up to {:.1} ms (limit {bound:.1})",
                r.underruns, r.max_delay_ms
            ));
        }
        worst = worst.max(r.max_delay_ms);
    }
    Ok(format!(
        "3 synthetic 60 s streams with jitter and clock offset, 0 underruns, ring delay at most {worst:.1} ms"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAR: u64 = u64::MAX / 2;

    fn pcm(frames: u32, v: i16) -> Vec<u8> {
        (0..frames)
            .flat_map(|_| [v.to_le_bytes(), v.to_le_bytes()].concat())
            .collect()
    }

    #[test]
    fn ring_push_and_overflow() {
        let r = PcmRing::new(8);
        assert_eq!(r.push(&pcm(5, 1)), 5);
        assert_eq!(r.push(&pcm(5, 2)), 3);
        assert_eq!(r.overflow.load(Ordering::Relaxed), 2);
        assert_eq!(r.fill(), 8);
        assert_eq!(r.frame(0).0, 1.0 / 32768.0);
        assert_eq!(r.frame(7).1, 2.0 / 32768.0);
        assert_eq!(r.advance(10), 8);
        assert_eq!(r.max_push.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn primes_then_plays_samples() {
        let r = PcmRing::new(1 << 12);
        let mut c = Cushion::new(CushionConfig::default(), 48000, 96);
        let mut out = vec![1f32; 192];
        r.push(&pcm(50, 1000));
        assert_eq!(c.render(&r, &mut out, 96, FAR), 0);
        assert!(!c.primed() && out.iter().all(|&x| x == 0.0)); // not enough for a period plus cushion yet
        for _ in 0..10 {
            r.push(&pcm(100, 1000));
        }
        assert_eq!(c.render(&r, &mut out, 96, FAR), 0);
        assert!(c.primed());
        assert!(out.iter().all(|&x| (x - 1000.0 / 32768.0).abs() < 1e-6));
        let left_ms = r.fill() as f64 / 48.0;
        assert!((3.0..=5.5).contains(&left_ms), "{left_ms}");
        assert!(c.dropped >= 700, "{}", c.dropped);
    }

    #[test]
    fn underrun_counts_and_grows() {
        let r = PcmRing::new(1 << 12);
        let mut c = Cushion::new(CushionConfig::default(), 48000, 480);
        let mut out = vec![0f32; 960];
        for _ in 0..3 {
            r.push(&pcm(300, 1));
        }
        assert_eq!(c.render(&r, &mut out, 480, FAR), 0);
        assert!(c.primed());
        assert!(c.render(&r, &mut out, 480, FAR) > 0);
        assert_eq!(c.underruns, 1);
        assert!(!c.primed());
        assert_eq!(c.target_ms(), 2.5);
    }

    #[test]
    fn late_audio_is_dropped_to_the_newest() {
        let r = PcmRing::new(1 << 15);
        let mut c = Cushion::new(CushionConfig::default(), 48000, 128);
        let mut out = vec![0f32; 256];
        // Steady 10 ms packets, then one extra 20 ms of audio that would play late forever.
        let mut pushed = 0u64;
        let mut rendered = 0u64;
        for step in 0..48000u64 {
            let t = step; // in source frames
            let us = t * 1_000_000 / 48000;
            if t >= pushed * 480 {
                r.push_at(&pcm(480, 3), us);
                if pushed == 100 {
                    r.push_at(&pcm(960, 3), us);
                }
                pushed += 1;
            }
            if t >= (rendered + 1) * 128 + 1000 {
                c.render(&r, &mut out, 128, us);
                rendered += 1;
            }
        }
        assert_eq!(c.underruns, 0);
        assert!(c.dropped >= 600, "dropped {}", c.dropped);
        assert!(
            r.fill() as f64 / 48.0 <= 2.0 + 10.0 + 2.7 + 1.0,
            "{}",
            r.fill()
        );
    }

    #[test]
    fn synthetic_streams_have_no_underruns_and_bounded_delay() {
        self_check().unwrap();
    }

    #[test]
    fn clock_offset_is_absorbed() {
        for ppm in [-800.0, -200.0, 0.0, 200.0, 800.0] {
            let r = simulate(48000, 128, 480, ppm, 0.5, 60.0, CushionConfig::default());
            assert_eq!(r.underruns, 0, "{ppm}: {r:?}");
            // The integral settles at the offset (sign: positive ppm consumes faster).
            assert!((r.final_ppm - ppm).abs() < 300.0, "{ppm}: {r:?}");
            assert!(r.max_delay_ms < 2.0 + 10.0 + 2.7 + 2.0, "{ppm}: {r:?}");
        }
    }

    #[test]
    fn grid_of_devices_and_packets() {
        let mut bad = Vec::new();
        for (rate, period) in [
            (48000, 128),
            (48000, 144),
            (48000, 480),
            (44100, 441),
            (44100, 128),
        ] {
            for packet in [480, 960, 1024] {
                for ppm in [-300.0, 0.0, 300.0] {
                    for jit in [0.0, 0.7, 1.5] {
                        let r = simulate(
                            rate,
                            period,
                            packet,
                            ppm,
                            jit,
                            40.0,
                            CushionConfig::default(),
                        );
                        let bound = 2.0
                            + packet as f64 / 48.0
                            + period as f64 * 1000.0 / rate as f64
                            + jit
                            + 1.0;
                        if r.underruns != 0 || r.max_delay_ms > bound {
                            bad.push(format!("{rate}/{period} pkt {packet} {ppm} ppm jit {jit}: {r:?} bound {bound:.1}"));
                        }
                    }
                }
            }
        }
        assert!(
            bad.is_empty(),
            "{}",
            bad.join(
                "
"
            )
        );
    }

    /// Worst error (dBFS) and gain (dB) of `hz` resampled from `src` to `dst` at -6 dBFS.
    fn resample_error(src: u32, dst: u32, hz: f64) -> (f64, f64) {
        let r = PcmRing::new(1 << 16);
        let n = src as usize; // 1 s
        let tone: Vec<u32> = (0..n)
            .map(|k| {
                let v = (0.5 * (2.0 * std::f64::consts::PI * hz * k as f64 / src as f64).sin() * 32767.0) as i16;
                (v as u16 as u32) | ((v as u16 as u32) << 16)
            })
            .collect();
        let mut packets = tone.chunks(480); // packet sized, as the phone sends them
        let mut pushed = 0usize;
        // no drift correction, so the step is exactly src/dst
        let cfg = CushionConfig { max_ppm: 0.0, ..Default::default() };
        let mut c = Cushion::with_rates(cfg, src, dst, 128);
        let mut out = vec![0f32; 256];
        let (mut worst, mut peak, mut done) = (0f64, 0f64, 0usize);
        for _ in 0..(dst as usize / 2 / 128) {
            // stay about 15 ms ahead of what plays (more would count as a burst and be dropped)
            let next = c.dropped as f64 + done as f64 * src as f64 / dst as f64;
            while (pushed as f64) < next + 700.0 {
                let p = packets.next().expect("tone ran out");
                pushed += r.push_frames_at(p.iter().copied(), 0) as usize;
            }
            assert_eq!(c.render(&r, &mut out, 128, FAR), 0);
            for k in 0..128 {
                let pos = c.dropped as f64 + (done + k) as f64 * src as f64 / dst as f64;
                let want = 0.5 * (2.0 * std::f64::consts::PI * hz * pos / src as f64).sin();
                let got = out[k * 2] as f64;
                worst = worst.max((got - want).abs());
                peak = peak.max(got.abs());
            }
            done += 128;
        }
        (20.0 * worst.max(1e-12).log10(), 20.0 * (peak / 0.5).log10())
    }

    #[test]
    fn resampler_is_clean() {
        // same rate, no drift: bit exact apart from s16 rounding
        let (e, _) = resample_error(48000, 48000, 1000.0);
        assert!(e < -85.0, "48k->48k 1 kHz error {e:.1} dBFS");
        for (src, dst) in [(48000, 44100), (44100, 48000)] {
            let (e1, _) = resample_error(src, dst, 1000.0);
            let (e10, g10) = resample_error(src, dst, 10000.0);
            eprintln!("{src}->{dst}: 1 kHz error {e1:.1} dBFS, 10 kHz error {e10:.1} dBFS, gain {g10:+.2} dB");
            assert!(e1 < -70.0, "{src}->{dst} 1 kHz error {e1:.1} dBFS");
            assert!(g10.abs() < 1.0, "{src}->{dst} 10 kHz gain {g10:.2} dB");
        }
    }

    #[test]
    fn float_and_packed_pushes_agree() {
        let r = PcmRing::new(16);
        assert_eq!(r.push_frames_at([0x8000_7fffu32, 1].into_iter(), 5), 2);
        assert_eq!(r.frame(0), (32767.0 / 32768.0, -1.0));
        assert_eq!(r.max_push.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn heavy_jitter_grows_then_holds() {
        // 6 ms of jitter against a 2 ms target: a few underruns while the target grows, then none.
        let r = simulate(48000, 128, 480, 300.0, 6.0, 30.0, CushionConfig::default());
        assert!(r.final_target_ms <= 20.0);
        let r2 = simulate(
            48000,
            128,
            480,
            300.0,
            6.0,
            30.0,
            CushionConfig {
                target_ms: r.final_target_ms,
                ..Default::default()
            },
        );
        assert_eq!(r2.underruns, 0, "{r:?} {r2:?}");
    }
}
