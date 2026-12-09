//! Ingest sources deliver complete Annex-B pictures in place, plus parameter sets on change.

pub mod replay;
pub mod usb;

use crate::frame::FrameRecord;
use crate::options::Options;
use std::sync::atomic::AtomicBool;

pub trait FrameSink {
    /// Annex-B SPS+PPS (with start codes). Called before the first picture and on change.
    fn on_params(&mut self, annexb: &[u8]);
    fn on_picture(&mut self, annexb: &[u8], rec: &mut FrameRecord);
    /// As `on_picture`, plus each NAL's `00 00 01` offset when the source knows them (else empty).
    fn on_picture_nals(&mut self, annexb: &[u8], _starts: &[u32], rec: &mut FrameRecord) {
        self.on_picture(annexb, rec)
    }
    fn on_expected_size(&mut self, w: u32, h: u32);
    fn on_audio(&mut self, _pcm: &[u8]) {}
    /// The format of the PCM `on_audio` gets (SYNC AFMT), before the first EAT!.
    fn on_audio_format(&mut self, _f: &crate::valeria::packets::AudioFormat) {}
}

pub type StatusFn = Box<dyn Fn() -> String + Send + Sync>;

pub trait IngestSource: Send {
    fn open(&mut self, o: &Options, sink: &mut dyn FrameSink) -> Result<(), String>;
    /// Runs on T0 until `stop` is set or the source ends.
    fn run(&mut self, stop: &AtomicBool, sink: &mut dyn FrameSink) -> Result<(), String>;
    fn status_fn(&self) -> StatusFn {
        Box::new(String::new)
    }
    fn close(&mut self) {}
    fn bytes_in_fn(&self) -> Option<Box<dyn Fn() -> u64 + Send>> {
        None
    }
}

pub fn create_source(o: &Options) -> Result<Box<dyn IngestSource>, String> {
    use crate::options::Ingest;
    match o.ingest {
        Ingest::Replay => Ok(replay::create_for(&o.replay_path)),
        Ingest::Valeria => Ok(Box::new(usb::ValeriaUsbSource::default())),
    }
}
