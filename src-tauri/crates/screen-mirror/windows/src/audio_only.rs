//! Screen audio over the cable: the QuickTime screen-capture session with audio only.
//!
//! The session sends HPA1 (audio) and never HPD1 (video), as quicktime_video_hack's `audio`
//! command does, so the phone streams EAT! packets (48 kHz s16 stereo LPCM, per SYNC AFMT) and
//! no video: no decoder, no presenter, no GPU. Should a phone wait for HPD1 anyway, the session
//! sends it once after 1.5 s but never asks for a frame (no NEED), and any FEED is dropped
//! before it is parsed. The driver switch and csmuxd are the mirror's (same feature row).
//!
//! The ingest thread is this run's thread; bulk reads wait on completion (no spin), so the CPU
//! idles between the phone's audio packets (about every 10 to 20 ms).

use std::sync::atomic::{AtomicBool, Ordering};

use tetherly_windows::Ctx;

use crate::audio_player::Player;
use crate::frame::FrameRecord;
use crate::ingest::FrameSink;
use crate::options::{Options, UsbWait};
use crate::valeria::packets::AudioFormat;

struct AudioSink {
    player: Player,
    channels: u32,
    /// The AFMT was not s16 LPCM: nothing plays (logged once).
    unsupported: bool,
    started: bool,
}

fn status(text: &str) {
    crate::log::event("status", &format!("{{\"text\":{}}}", serde_json::Value::String(text.into())));
}

impl FrameSink for AudioSink {
    fn on_params(&mut self, _: &[u8]) {}
    fn on_picture(&mut self, _: &[u8], _: &mut FrameRecord) {}
    fn on_expected_size(&mut self, _: u32, _: u32) {}

    fn on_audio_format(&mut self, f: &AudioFormat) {
        if !f.is_s16() {
            crate::warn!("screen audio: unsupported format {f:?}");
            status("The phone sent an audio format this PC does not play.");
            self.unsupported = true;
            return;
        }
        self.unsupported = false;
        self.channels = f.channels;
        self.player.set_rate(f.rate.round() as u32);
        crate::info!("screen audio: {} Hz, {} channel(s), 16-bit", self.player.rate(), f.channels);
    }

    fn on_audio(&mut self, pcm: &[u8]) {
        if self.unsupported {
            return;
        }
        if !self.started {
            self.started = true;
            status("Playing the phone's audio.");
        }
        self.player.play_s16le(pcm, self.channels);
    }
}

pub fn run(ctx: &Ctx) -> i32 {
    let o = Options {
        audio_only: true,
        video_only: false,
        show_window: false,
        // completion waits, not a spin: an audio stream is a few hundred kB/s
        usb_wait: UsbWait::Iocp,
        ..Default::default()
    };
    let log = Box::new(|l: &str| crate::info!("{l}"));
    let mut sink = AudioSink { player: Player::new(48000, log), channels: 2, unsupported: false, started: false };
    let mut src = match crate::ingest::create_source(&o) {
        Ok(s) => s,
        Err(e) => {
            crate::error!("{e}");
            return 2;
        }
    };
    if let Err(e) = src.open(&o, &mut sink) {
        crate::error!("ingest: {e}");
        src.close();
        return 3;
    }
    status("Waiting for the phone. Unlock it if it is locked.");
    crate::log::ready("");
    let stop: &AtomicBool = ctx.stop.flag();
    let r = src.run(stop, &mut sink);
    let st = src.status_fn()();
    src.close();
    if let Some(s) = sink.player.stats() {
        crate::info!(
            "audio out: cushion {:.1} ms, device {:.1} ms, underruns {}, dropped {:.0} ms",
            s.cushion_ms,
            s.device_ms,
            s.underruns,
            s.dropped_ms
        );
    }
    crate::info!("session: {st}");
    match r {
        Ok(()) => 0,
        Err(e) if stop.load(Ordering::SeqCst) => {
            crate::verbose!("ingest after stop: {e}");
            0
        }
        Err(e) => {
            crate::error!("ingest: {e}");
            4
        }
    }
}
