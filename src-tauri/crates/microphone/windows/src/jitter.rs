//! Jitter buffer with drift compensation for an output whose clock is not the phone's: a linear
//! resampler nudged by a PI controller that holds the cushion left after each render at the target.

use crate::pcm;

#[derive(Clone, Copy, Debug)]
pub struct JitterConfig {
    pub target_ms: f64,
    pub catch_up_ms: f64,
    pub max_ppm: f64,
    /// With the integral gain: critically damped, ~2.5 s time constant (1000 ppm = 1 ms/s).
    pub gain_ppm_per_ms: f64,
    pub integral_ppm_per_ms_s: f64,
    pub auto_grow: bool,
    pub grow_ms: f64,
    pub max_target_ms: f64,
    /// Seconds without an underrun before a grown target steps down (0 = never).
    pub shrink_after_s: f64,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            target_ms: 4.0,
            catch_up_ms: 60.0,
            max_ppm: 2000.0,
            gain_ppm_per_ms: 400.0,
            integral_ppm_per_ms_s: 40.0,
            auto_grow: true,
            grow_ms: 0.5,
            max_target_ms: 40.0,
            shrink_after_s: 0.0,
        }
    }
}

pub struct JitterBuffer {
    cfg: JitterConfig,
    fifo: Vec<f32>,
    cap: u64,
    head: u64,
    tail: u64,
    pos: f64,
    base_step: f64,
    avg_fill: f64,
    target_ms: f64,
    ppm: f64,
    integral: f64,
    src_rate: u32,
    src_ch: u32,
    dst_rate: u32,
    dst_ch: u32,
    primed: bool,
    underruns: u64,
    catch_ups: u64,
    dropped: u64,
    clean_frames: u64,
    shrinks: u64,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self {
            cfg: JitterConfig::default(),
            fifo: Vec::new(),
            cap: 0,
            head: 0,
            tail: 0,
            pos: 0.0,
            base_step: 1.0,
            avg_fill: 0.0,
            target_ms: 0.0,
            ppm: 0.0,
            integral: 0.0,
            src_rate: 48000,
            src_ch: 1,
            dst_rate: 48000,
            dst_ch: 2,
            primed: false,
            underruns: 0,
            catch_ups: 0,
            dropped: 0,
            clean_frames: 0,
            shrinks: 0,
        }
    }
}

impl JitterBuffer {
    pub fn configure(
        &mut self,
        src_rate: u32,
        src_channels: u32,
        dst_rate: u32,
        dst_channels: u32,
        c: &JitterConfig,
    ) {
        self.cfg = *c;
        self.src_rate = src_rate;
        self.src_ch = src_channels;
        self.dst_rate = dst_rate;
        self.dst_ch = dst_channels;
        self.cap = 1 << 16;
        self.fifo.clear();
        self.fifo
            .resize(self.cap as usize * self.src_ch as usize, 0.0);
        self.head = 0;
        self.tail = 0;
        self.pos = 0.0;
        self.primed = false;
        self.avg_fill = 0.0;
        self.target_ms = c.target_ms;
        self.base_step = src_rate as f64 / dst_rate as f64;
        self.ppm = 0.0;
        self.integral = 0.0;
        self.clean_frames = 0;
    }

    /// Interleaved float32 at the source rate and channel count.
    pub fn push(&mut self, input: &[f32], frames: u32) {
        let free = self.cap - (self.head - self.tail);
        if frames as u64 > free {
            let drop = frames as u64 - free;
            self.tail += drop;
            self.dropped += drop;
        }
        let ch = self.src_ch as usize;
        let mask = self.cap - 1;
        for i in 0..frames as u64 {
            let at = ((self.head + i) & mask) as usize * ch;
            let from = i as usize * ch;
            self.fifo[at..at + ch].copy_from_slice(&input[from..from + ch]);
        }
        self.head += frames as u64;
    }

    /// Writes exactly `frames`; returns how many had to be silence (0 in steady state).
    pub fn render(&mut self, out: &mut [f32], frames: u32) -> u32 {
        let dch = self.dst_ch as usize;
        let need = frames as f64 * self.base_step * (1.0 + self.cfg.max_ppm * 1e-6) + 2.0;
        let target_frames = self.target_ms * self.src_rate as f64 / 1000.0;
        let fill = (self.head - self.tail) as f64;
        if !self.primed {
            if fill + 1e-9 >= need + target_frames {
                let keep = (need + target_frames + 0.5) as u64;
                if (fill as u64) > keep {
                    self.dropped = self.dropped.wrapping_add(fill as u64 - keep);
                    self.tail = self.head - keep;
                }
                self.primed = true;
                self.avg_fill = self.target_ms;
                self.pos = 0.0;
            } else {
                out[..frames as usize * dch].fill(0.0);
                return 0;
            }
        }
        if self.cfg.catch_up_ms > 0.0
            && (fill - need) * 1000.0 / self.src_rate as f64 > self.cfg.catch_up_ms
        {
            let keep = (need + target_frames) as u64;
            self.tail = self
                .tail
                .wrapping_add((self.head - self.tail).wrapping_sub(keep));
            self.dropped = self.dropped.wrapping_add((fill as u64).wrapping_sub(keep));
            self.catch_ups += 1;
            self.avg_fill = self.target_ms;
        }
        let err = self.avg_fill - self.target_ms;
        self.integral +=
            err * self.cfg.integral_ppm_per_ms_s * frames as f64 / self.dst_rate as f64;
        self.integral = self.integral.clamp(-self.cfg.max_ppm, self.cfg.max_ppm);
        let ppm = (err * self.cfg.gain_ppm_per_ms + self.integral)
            .clamp(-self.cfg.max_ppm, self.cfg.max_ppm);
        self.ppm = ppm;
        let step = self.base_step * (1.0 + ppm * 1e-6);
        let sch = self.src_ch as usize;
        let mask = self.cap - 1;
        let mut mixed = [0f32; 8];
        let mut i = 0usize;
        while i < frames as usize {
            let i0 = self.pos as u64;
            if self.tail + i0 + 1 >= self.head {
                break;
            }
            let frac = self.pos - i0 as f64;
            let f0 = ((self.tail + i0) & mask) as usize * sch;
            let f1 = ((self.tail + i0 + 1) & mask) as usize * sch;
            for c in 0..sch.min(8) {
                let a = self.fifo[f0 + c];
                let b = self.fifo[f1 + c];
                mixed[c] = (a as f64 + (b - a) as f64 * frac) as f32;
            }
            pcm::map_frame(
                &mixed,
                self.src_ch,
                &mut out[i * dch..i * dch + dch],
                self.dst_ch,
            );
            self.pos += step;
            i += 1;
        }
        let used = self.pos as u64;
        self.tail += used;
        self.pos -= used as f64;
        self.avg_fill += 0.02 * (self.fill_ms() - self.avg_fill);
        if i < frames as usize {
            out[i * dch..frames as usize * dch].fill(0.0);
            self.underruns += 1;
            self.primed = false;
            self.clean_frames = 0;
            if self.cfg.auto_grow && self.target_ms + self.cfg.grow_ms <= self.cfg.max_target_ms {
                self.target_ms += self.cfg.grow_ms;
            }
            return frames - i as u32;
        }
        self.clean_frames += frames as u64;
        if self.cfg.shrink_after_s > 0.0
            && self.target_ms > self.cfg.target_ms
            && self.clean_frames as f64 >= self.cfg.shrink_after_s * self.dst_rate as f64
        {
            self.target_ms = (self.target_ms - self.cfg.grow_ms).max(self.cfg.target_ms);
            self.clean_frames = 0;
            self.shrinks += 1;
        }
        0
    }

    pub fn shrinks(&self) -> u64 {
        self.shrinks
    }

    pub fn reset(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.pos = 0.0;
        self.primed = false;
    }

    pub fn fill_frames(&self) -> u64 {
        self.head - self.tail
    }
    pub fn fill_ms(&self) -> f64 {
        if self.src_rate != 0 {
            (self.head - self.tail) as f64 * 1000.0 / self.src_rate as f64
        } else {
            0.0
        }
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
    pub fn underruns(&self) -> u64 {
        self.underruns
    }
    pub fn catch_ups(&self) -> u64 {
        self.catch_ups
    }
    pub fn dropped_frames(&self) -> u64 {
        self.dropped
    }
    pub fn src_rate(&self) -> u32 {
        self.src_rate
    }
    pub fn src_channels(&self) -> u32 {
        self.src_ch
    }
}

/// Fixed-ratio linear resampler with channel mapping; the filter's reader logic (jitter.h).
pub struct StreamResampler {
    prev: [f32; 8],
    src_ch: u32,
    dst_ch: u32,
    step: f64,
    pos: f64,
    same: bool,
    have_prev: bool,
}

impl Default for StreamResampler {
    fn default() -> Self {
        Self {
            prev: [0.0; 8],
            src_ch: 1,
            dst_ch: 1,
            step: 1.0,
            pos: 0.0,
            same: true,
            have_prev: false,
        }
    }
}

impl StreamResampler {
    pub fn configure(&mut self, src_rate: u32, src_ch: u32, dst_rate: u32, dst_ch: u32) {
        self.src_ch = src_ch;
        self.dst_ch = dst_ch;
        self.step = src_rate as f64 / dst_rate as f64;
        self.same = src_rate == dst_rate;
        self.pos = 0.0;
        self.have_prev = false;
    }

    pub fn process(&mut self, input: &[f32], n: u32, out: &mut [f32], max_out: u32) -> u32 {
        let (sc, dc) = (self.src_ch as usize, self.dst_ch as usize);
        if self.same {
            let m = n.min(max_out) as usize;
            for i in 0..m {
                pcm::map_frame(
                    &input[i * sc..],
                    self.src_ch,
                    &mut out[i * dc..i * dc + dc],
                    self.dst_ch,
                );
            }
            return m as u32;
        }
        let mut o = 0u32;
        let mut mixed = [0f32; 8];
        for i in 0..n as usize {
            let cur = &input[i * sc..i * sc + sc];
            if !self.have_prev {
                self.prev[..sc].copy_from_slice(cur);
                self.have_prev = true;
                continue;
            }
            while self.pos < 1.0 && o < max_out {
                for c in 0..sc.min(8) {
                    let a = self.prev[c];
                    mixed[c] = (a as f64 + (cur[c] - a) as f64 * self.pos) as f32;
                }
                let at = o as usize * dc;
                pcm::map_frame(&mixed, self.src_ch, &mut out[at..at + dc], self.dst_ch);
                o += 1;
                self.pos += self.step;
            }
            self.pos -= 1.0;
            self.prev[..sc].copy_from_slice(cur);
        }
        o
    }

    pub fn max_output(&self, n: u32) -> u32 {
        (n as f64 / self.step) as u32 + 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(jb: &mut JitterBuffer, ms: u32, starve: bool) {
        let mut out = vec![0f32; 48];
        for _ in 0..ms {
            if !starve {
                jb.push(&[0.1f32; 48], 48);
            }
            jb.render(&mut out, 48);
        }
    }

    #[test]
    fn grown_target_shrinks_back_after_a_clean_stretch() {
        let cfg = JitterConfig {
            target_ms: 2.0,
            shrink_after_s: 1.0,
            ..Default::default()
        };
        let mut jb = JitterBuffer::default();
        jb.configure(48000, 1, 48000, 1, &cfg);
        run(&mut jb, 100, false);
        run(&mut jb, 5, true); // one underrun: 2.0 -> 2.5
        assert_eq!(jb.target_ms(), 2.5);
        run(&mut jb, 2100, false);
        assert_eq!(jb.target_ms(), 2.0, "back to the configured target");
        assert!(jb.shrinks() >= 1);
        run(&mut jb, 3000, false);
        assert_eq!(jb.target_ms(), 2.0, "never below the configured target");
    }

    #[test]
    fn shrink_off_keeps_the_old_behaviour() {
        let cfg = JitterConfig {
            target_ms: 2.0,
            ..Default::default()
        };
        let mut jb = JitterBuffer::default();
        jb.configure(48000, 1, 48000, 1, &cfg);
        run(&mut jb, 100, false);
        run(&mut jb, 5, true);
        run(&mut jb, 5000, false);
        assert_eq!(jb.target_ms(), 2.5);
    }
}
