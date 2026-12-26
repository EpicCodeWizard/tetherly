//! File replay: .h264 paced at --replay-fps, and .vrec/.csrec through the real demuxer.

use super::{FrameSink, IngestSource, StatusFn};
use crate::frame::*;
use crate::nal::*;
use crate::options::Options;
use crate::precise_sleep::PreciseSleeper;
use crate::qpc::{freq, qpc, spin_until, us_to_ticks};
use crate::valeria::session::{Io, ValeriaSession, ValeriaStats};
use crate::valeria::vrec::VrecReader;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn create_for(path: &Path) -> Box<dyn IngestSource> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "vrec" || ext == "csrec" {
        Box::new(VrecReplay::default())
    } else {
        Box::new(AnnexBReplay::default())
    }
}

#[derive(Clone, Copy)]
pub struct Au {
    pub start: usize,
    pub end: usize,
    pub idr: bool,
}

/// Splits a stream into access units: an AU starts at an AUD, SPS, PPS or SEI that follows a
/// VCL NAL, or at a VCL NAL with first_mb == 0. SPS/PPS stay inside the AU they precede.
pub fn index_access_units(data: &[u8]) -> Vec<Au> {
    let mut nals = Vec::new();
    let mut p = 0;
    loop {
        p = find_start_code(data, p, data.len());
        if p >= data.len() {
            break;
        }
        nals.push(p);
        p += 3;
    }
    let mut aus = Vec::new();
    let (mut au_start, mut saw_vcl, mut idr) = (0usize, false, false);
    for &s in &nals {
        let sc = if s > 0 && data[s - 1] == 0 { s - 1 } else { s }; // 4-byte start code
        if s + 4 >= data.len() {
            break;
        }
        let t = data[s + 3] & 0x1F;
        let begins = saw_vcl
            && (matches!(t, NAL_AUD | NAL_SPS | NAL_PPS | NAL_SEI)
                || (is_vcl(t) && data[s + 4] & 0x80 != 0));
        if begins {
            aus.push(Au {
                start: au_start,
                end: sc,
                idr,
            });
            au_start = sc;
            saw_vcl = false;
            idr = false;
        }
        if is_vcl(t) {
            saw_vcl = true;
        }
        if t == NAL_IDR {
            idr = true;
        }
    }
    if saw_vcl {
        aus.push(Au {
            start: au_start,
            end: data.len(),
            idr,
        });
    }
    aus
}

#[derive(Default)]
pub struct AnnexBReplay {
    opt: Option<Options>,
    data: Vec<u8>,
    aus: Vec<Au>,
}

impl IngestSource for AnnexBReplay {
    fn open(&mut self, o: &Options, _sink: &mut dyn FrameSink) -> Result<(), String> {
        self.data = std::fs::read(&o.replay_path)
            .map_err(|_| format!("cannot open {}", o.replay_path.display()))?;
        self.aus = index_access_units(&self.data);
        if self.aus.is_empty() {
            return Err(format!(
                "no access units found in {}",
                o.replay_path.display()
            ));
        }
        crate::info!(
            "replay: {}, {} access units, {:.1} MB, paced at {:.2} fps{}",
            o.replay_path.display(),
            self.aus.len(),
            self.data.len() as f64 / 1048576.0,
            o.replay_fps,
            if o.replay_loop { ", looping" } else { "" }
        );
        self.opt = Some(o.clone());
        Ok(())
    }

    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<(), String> {
        let o = self.opt.as_ref().unwrap();
        let period = (freq() as f64 / o.replay_fps) as u64;
        let mut next = qpc();
        let mut seq = 0u64;
        let mut next_stall = if o.replay_stall_every != 0 {
            qpc() + o.replay_stall_every as u64 * freq()
        } else {
            u64::MAX
        };
        let mut sleeper = PreciseSleeper::new();
        loop {
            for a in &self.aus {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                // sleep to ~300 us before the frame time, then spin
                let margin = us_to_ticks(sleeper.margin_us()) as u64;
                if next > qpc() + margin {
                    sleeper.sleep_until(next - margin);
                }
                spin_until(next);
                if qpc() >= next_stall {
                    std::thread::sleep(std::time::Duration::from_millis(o.replay_stall_ms as u64));
                    next_stall = qpc() + o.replay_stall_every as u64 * freq();
                }
                let t = qpc();
                let mut r = FrameRecord {
                    seq,
                    bytes: (a.end - a.start) as u32,
                    flags: if a.idr { FR_IDR } else { 0 },
                    t_last_byte: t,
                    t_frame_complete: t,
                    t_annexb: t,
                    ..Default::default()
                };
                seq += 1;
                sink.on_picture(&self.data[a.start..a.end], &mut r);
                next += period;
                if next + 10 * period < qpc() {
                    next = qpc(); // fell far behind (debugger etc.)
                }
            }
            if !o.replay_loop {
                return Ok(());
            }
        }
    }
}

/// A recorded session's bulk-IN stream; replies are generated and discarded.
#[derive(Default)]
pub struct VrecReplay {
    opt: Option<Options>,
    reader: Option<VrecReader>,
    session: Option<ValeriaSession>,
    stats: Option<Arc<ValeriaStats>>,
}

impl IngestSource for VrecReplay {
    fn open(&mut self, o: &Options, _sink: &mut dyn FrameSink) -> Result<(), String> {
        let reader = VrecReader::open(&o.replay_path)?;
        let session = ValeriaSession::new(o.session_config(), 32 << 20)
            .map_err(|e| format!("session init: {e}"))?;
        crate::info!(
            "replay: {} (recording, {} chunks, {:.1} MB, {:.1} s)",
            o.replay_path.display(),
            reader.chunk_count(),
            reader.payload_bytes() as f64 / 1048576.0,
            reader.duration_s()
        );
        self.stats = Some(session.stats().clone());
        self.reader = Some(reader);
        self.session = Some(session);
        self.opt = Some(o.clone());
        Ok(())
    }

    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<(), String> {
        let o = self.opt.as_ref().unwrap();
        let reader = self.reader.as_mut().unwrap();
        let session = self.session.as_mut().unwrap();
        let mut sleeper = PreciseSleeper::new();
        loop {
            reader.rewind();
            session.reset_for_replay();
            let t0 = qpc();
            while let Some((off, len, rel_us)) = reader.next_in() {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let due = t0 + us_to_ticks(rel_us as f64) as u64;
                let margin = us_to_ticks(sleeper.margin_us()) as u64;
                if due > qpc() + margin {
                    sleeper.sleep_until(due - margin);
                }
                spin_until(due);
                let mut io = Io {
                    sink: &mut *sink,
                    replies: None,
                };
                if !session.on_bulk_in(&reader.bytes()[off..off + len], qpc(), &mut io) {
                    return Err(format!("demux failed: {}", session.last_error()));
                }
            }
            if !o.replay_loop {
                return Ok(());
            }
        }
    }

    fn status_fn(&self) -> StatusFn {
        let s = self.stats.clone();
        Box::new(move || s.as_ref().map(|s| s.status()).unwrap_or_default())
    }
}

pub fn feed_unpaced(path: &Path, o: &Options, sink: &mut dyn FrameSink) -> Result<(), String> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "vrec" || ext == "csrec" {
        let mut reader = VrecReader::open(path)?;
        let mut session = ValeriaSession::new(o.session_config(), 32 << 20)
            .map_err(|e| format!("session init: {e}"))?;
        session.reset_for_replay();
        while let Some((off, len, _)) = reader.next_in() {
            let mut io = Io {
                sink: &mut *sink,
                replies: None,
            };
            if !session.on_bulk_in(&reader.bytes()[off..off + len], qpc(), &mut io) {
                return Err(format!("demux failed: {}", session.last_error()));
            }
        }
        return Ok(());
    }
    let data = std::fs::read(path).map_err(|_| format!("cannot open {}", path.display()))?;
    for (seq, a) in index_access_units(&data).iter().enumerate() {
        let t = qpc();
        let mut r = FrameRecord {
            seq: seq as u64,
            t_last_byte: t,
            t_frame_complete: t,
            t_annexb: t,
            ..Default::default()
        };
        sink.on_picture(&data[a.start..a.end], &mut r);
    }
    Ok(())
}
