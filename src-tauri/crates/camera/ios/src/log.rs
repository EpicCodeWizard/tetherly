//! The camera's console (`logging::console::CAMERA`), its stop flag and its hot-path events.

use logging::console::CAMERA;
use logging::hot::HotEvents;

pub use logging::console::{Scope, Sink};
pub use logging::hr::text as hr_text;

/// The stop flag every loop polls; reset when an `api` call starts.
#[inline]
pub fn quit() -> bool {
    CAMERA.quit()
}

#[inline]
pub fn verbose() -> bool {
    CAMERA.verbose()
}

/// For calls that hold the instance mutex: routes logs, clears the stop flag, bridges `Ctx` stop.
pub fn begin(sink: Sink) -> Scope {
    CAMERA.begin(sink)
}

/// For calls without the instance mutex: routes logs only.
pub fn route(sink: Sink) -> Scope {
    CAMERA.route(sink)
}

pub fn write_line(err: bool, prefix: &str, msg: &str) {
    CAMERA.write_line(err, prefix, msg);
}

pub fn event(kind: &str, json: &str) {
    CAMERA.event(kind, json);
}

pub fn ready(detail: &str) {
    CAMERA.ready(detail);
}

pub fn banner(title: &str, body: &str) {
    CAMERA.banner(title, body);
}

/// With CAMERAFY_MEMTRACE set: private working set / commit at a startup checkpoint.
pub fn mem_checkpoint(label: &str) {
    CAMERA.mem_checkpoint(label);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Ev {
    ArenaOverflow = 1,
    AuRingFull,
    PicRingFull,
    TelemetryRingFull,
    ParseError,
    DecodeError,
    MapError,
    CopyError,
    DroppedBeforeIdr,
    StreamResync,
    AuTooLarge,
    RecvError,
    SequenceChange,
    SurfaceReclaimed,
}

#[derive(Clone, Copy)]
#[repr(u16)]
pub enum EvSource {
    Recv = 0,
    Assembler,
    Decode,
    Mapper,
    Sideband,
}

pub static EVENTS: HotEvents<Ev, 5> = HotEvents::new();

/// No formatting, no allocation, no syscalls on the producing side.
#[inline]
pub fn hot_event(src: EvSource, code: Ev, a: u32, b: u64) {
    EVENTS.push(src as usize, code, a, b);
}

pub fn ev_name(e: Ev) -> &'static str {
    match e {
        Ev::ArenaOverflow => "arena overflow (decoder fell >64 MB behind; resynced)",
        Ev::AuRingFull => "AU ring full (frame dropped)",
        Ev::PicRingFull => "picture ring full (frame dropped)",
        Ev::TelemetryRingFull => "telemetry ring full",
        Ev::ParseError => "cuvidParseVideoData failed",
        Ev::DecodeError => "cuvidDecodePicture failed",
        Ev::MapError => "cuvidMapVideoFrame64 failed",
        Ev::CopyError => "readback copy failed",
        Ev::DroppedBeforeIdr => "AU dropped while waiting for IDR",
        Ev::StreamResync => "stream resync",
        Ev::AuTooLarge => "AU larger than the arena",
        Ev::RecvError => "recv error",
        Ev::SequenceChange => "sequence change",
        Ev::SurfaceReclaimed => "decode surface taken back from the mapper (picture dropped)",
    }
}
