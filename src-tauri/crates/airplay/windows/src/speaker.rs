//! Audio output through the screen mirror's shared `LowLatencyOutput` (public API only):
//! IAudioClient3 at the engine's smallest period (classic shared mode as fallback), event
//! driven, MMCSS Pro Audio, a cushion that starts small and grows only on underruns, drop
//! rather than delay, its own resampler from the phone's 44.1 kHz, and reopening on a
//! device change. The volume is applied here, per packet.

use screen_mirror_windows::{LowLatencyConfig, LowLatencyOutput};

use crate::audio::{AudioSink, RATE};

/// Starting cushion; Wi-Fi bursts raise it (0.5 ms per underrun, at most 20 ms).
pub const CUSHION_MS: f64 = 5.0;

#[derive(Default)]
pub struct Speaker {
    out: Option<LowLatencyOutput>,
    failed: Option<String>,
    buf: Vec<i16>,
}

impl Speaker {
    /// Ring plus device audio in us, one sample per device period since the last call.
    pub fn drain_buffered(&self, f: impl FnMut(u32)) {
        if let Some(o) = &self.out {
            o.drain_buffered(f);
        }
    }

    fn ensure(&mut self) -> Option<&LowLatencyOutput> {
        if self.out.is_none() && self.failed.is_none() {
            match LowLatencyOutput::start(LowLatencyConfig { src_rate: RATE, cushion_ms: CUSHION_MS, ..Default::default() }) {
                Ok(o) => self.out = Some(o),
                Err(e) => self.failed = Some(e),
            }
        }
        self.out.as_ref()
    }
}

impl AudioSink for Speaker {
    fn prepare(&mut self) {
        self.ensure();
    }

    fn pcm(&mut self, samples: &[i16], gain: f32) {
        let mut buf = std::mem::take(&mut self.buf);
        let pcm: &[i16] = if gain == 1.0 {
            samples
        } else {
            buf.clear();
            buf.extend(samples.iter().map(|&s| (s as f32 * gain).clamp(-32768.0, 32767.0) as i16));
            &buf
        };
        if let Some(o) = self.ensure() {
            o.push_i16(pcm);
        }
        self.buf = buf;
    }

    fn describe(&self) -> String {
        match (&self.out, &self.failed) {
            (Some(o), _) => format!("audio out: {}", o.describe()),
            (None, Some(e)) => format!("audio out failed: {e}"),
            _ => String::new(),
        }
    }

    fn status(&self) -> String {
        let Some(o) = &self.out else { return String::new() };
        let s = o.stats();
        format!(
            "out {:.1}+{:.1} ms buffered (engine {:.1} ms, period {:.1} ms{}), cushion {:.1} ms, underruns {}, dropped {:.0} ms",
            s.ring_ms,
            s.device_ms,
            s.stream_latency_ms,
            s.device_period_ms,
            if s.low_latency { ", low latency" } else { "" },
            s.cushion_ms,
            s.underruns,
            s.dropped_ms
        )
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        if let Some(mut o) = self.out.take() {
            o.stop();
        }
    }
}
