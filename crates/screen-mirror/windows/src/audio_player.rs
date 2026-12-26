//! The phone's audio on a Windows output: [`LowLatencyOutput`] (IAudioClient3 at the smallest
//! period, adaptive cushion, drift-correcting resampler) plus the shared device and volume
//! ([`crate::audio_settings`]) and the sender's own volume (AirPlay's slider) on top. Opened at
//! the first packet, reopened when the chosen device or the source rate changes. One producer
//! thread; nothing here blocks except opening the output.

use crate::audio_out::{LowLatencyConfig, LowLatencyOutput, LowLatencyStats};
use crate::audio_settings;

pub type LogFn = Box<dyn FnMut(&str) + Send>;

pub struct Player {
    rate: u32,
    out: Option<LowLatencyOutput>,
    generation: u64,
    /// The open failed for this generation: not retried until the device setting changes.
    failed: bool,
    sender_gain: f32,
    scratch: Vec<i16>,
    input: Vec<i16>,
    log: LogFn,
}

impl Player {
    pub fn new(rate: u32, log: LogFn) -> Player {
        Player { rate, out: None, generation: u64::MAX, failed: false, sender_gain: 1.0, scratch: Vec::new(), input: Vec::new(), log }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// A new source rate closes the output; the next packet opens it at that rate.
    pub fn set_rate(&mut self, rate: u32) {
        if rate != self.rate {
            self.rate = rate;
            self.out = None;
            self.failed = false;
        }
    }

    /// The sender's volume as a linear gain (0 mutes).
    pub fn set_sender_gain(&mut self, g: f32) {
        self.sender_gain = if g.is_finite() { g.clamp(0.0, 1.0) } else { 1.0 };
    }

    pub fn sender_gain(&self) -> f32 {
        self.sender_gain
    }

    /// Opens the output now (it otherwise opens at the first packet); false if it would not.
    pub fn open(&mut self) -> bool {
        self.ensure_open()
    }

    fn ensure_open(&mut self) -> bool {
        let gen_now = audio_settings::live_generation();
        if gen_now != self.generation {
            self.generation = gen_now;
            self.out = None;
            self.failed = false;
        }
        if self.out.is_some() {
            return true;
        }
        if self.failed {
            return false;
        }
        let (device, _) = audio_settings::live_device();
        let cfg = LowLatencyConfig { src_rate: self.rate, device, ..Default::default() };
        match LowLatencyOutput::start(cfg) {
            Ok(o) => {
                (self.log)(&format!("audio out: {}", o.describe()));
                self.out = Some(o);
                true
            }
            Err(e) => {
                (self.log)(&format!("audio out: {e}"));
                self.failed = true;
                false
            }
        }
    }

    /// Interleaved s16, mono or stereo.
    pub fn play_i16(&mut self, pcm: &[i16], channels: u32) {
        if pcm.is_empty() || !self.ensure_open() {
            return;
        }
        let gain = audio_settings::live_gain() * self.sender_gain;
        to_stereo_with_gain(pcm, channels, gain, &mut self.scratch);
        if let Some(o) = &self.out {
            o.push_i16(&self.scratch);
        }
    }

    /// Interleaved s16 little-endian bytes, mono or stereo (no alignment assumed).
    pub fn play_s16le(&mut self, pcm: &[u8], channels: u32) {
        let mut input = std::mem::take(&mut self.input);
        input.clear();
        input.extend(pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
        self.play_i16(&input, channels);
        self.input = input;
    }

    pub fn stats(&self) -> Option<LowLatencyStats> {
        self.out.as_ref().map(|o| o.stats())
    }

    /// Ring plus device audio in us, one sample per device period since the last call.
    pub fn drain_buffered(&self, f: impl FnMut(u32)) {
        if let Some(o) = &self.out {
            o.drain_buffered(f);
        }
    }

    /// Ends playback at once (the sender flushed or the session ended).
    pub fn close(&mut self) {
        self.out = None;
    }
}

/// Mono is duplicated to both sides; the gain saturates instead of wrapping. 1.0 copies as is.
pub fn to_stereo_with_gain(pcm: &[i16], channels: u32, gain: f32, out: &mut Vec<i16>) {
    out.clear();
    let g = gain.clamp(0.0, 4.0);
    let apply = |s: i16| -> i16 {
        if g == 1.0 { s } else { (s as f32 * g).round().clamp(-32768.0, 32767.0) as i16 }
    };
    if channels == 1 {
        out.reserve(pcm.len() * 2);
        for &s in pcm {
            let v = apply(s);
            out.push(v);
            out.push(v);
        }
    } else {
        // stereo, or more channels folded to the first two
        let ch = channels.max(2) as usize;
        out.reserve(pcm.len() / ch * 2);
        for f in pcm.chunks_exact(ch) {
            out.push(apply(f[0]));
            out.push(apply(f[1]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_gain_and_mono_upmix() {
        let mut out = Vec::new();
        to_stereo_with_gain(&[100, -100, 32767, -32768], 2, 1.0, &mut out);
        assert_eq!(out, [100, -100, 32767, -32768]);
        to_stereo_with_gain(&[100, -100, 30000, -30000], 2, 0.5, &mut out);
        assert_eq!(out, [50, -50, 15000, -15000]);
        to_stereo_with_gain(&[30000, -30000], 2, 2.0, &mut out);
        assert_eq!(out, [32767, -32768], "saturates");
        to_stereo_with_gain(&[7, 9], 1, 1.0, &mut out);
        assert_eq!(out, [7, 7, 9, 9]);
        to_stereo_with_gain(&[1, 2, 3, 4, 5, 6], 3, 1.0, &mut out);
        assert_eq!(out, [1, 2, 4, 5]);
        to_stereo_with_gain(&[1, 2, 3], 2, 0.0, &mut out);
        assert_eq!(out, [0, 0], "a partial frame is dropped");
    }
}
