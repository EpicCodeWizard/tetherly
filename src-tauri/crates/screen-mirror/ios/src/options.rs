//! Every flag with its default, and the clap command line.

use clap::Parser;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ingest {
    Valeria,
    Replay,
}
/// CUDA -> D3D11 hand-off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sync {
    Fence,
    KeyedMutex,
    CpuWait,
    Legacy,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuWait {
    Hybrid,
    Spin,
    Block,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keepalive {
    Yield,
    Kernel,
    Memset,
    Copy,
    Off,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbBackend {
    Auto,
    Libusb0,
    WinUsb,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbWait {
    Iocp,
    Spin,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbPoll {
    /// libusb0's async reap (one kernel call per poll).
    Lib,
    /// Own read ioctls; an empty poll only reads the OVERLAPPED status in user mode.
    User,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H264Parser {
    /// h264-params; falls back to the built-in parser for the rest of the run on any refusal.
    Own,
    /// The decoder backend's own parser (`--parser cuvid`).
    BuiltIn,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderBackend {
    /// The GPU vendor's decoder through the `gpu` crate (`--decoder nvdec`).
    Vendor,
    D3d11,
    Auto,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentMode {
    Tear,
    Vsync,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentThread {
    Separate,
    Inline,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub ingest: Ingest,
    pub replay_path: PathBuf,
    pub replay_fps: f64,
    pub replay_stall_every: u32,
    pub replay_stall_ms: u32,
    pub replay_loop: bool,

    pub udid: String,
    pub req_width: u32,
    pub req_height: u32,
    pub size_native: bool,
    pub fit_w: u32,
    pub fit_h: u32,
    pub size_scale: f64,
    pub audio: bool,
    pub audio_buffer_ms: u32,
    pub audio_legacy: bool,
    pub audio_level: bool,
    pub video_only: bool,
    /// Screen audio over the cable: HPA1 only, no HPD1 and no NEED, so the phone streams audio
    /// (EAT!) and no video (qvh's `audio` command). Set by `api::run_audio`, never by a flag.
    pub audio_only: bool,
    /// --no-status-bar: demo mode (demo status bar, no capture pill, ignores the requested size).
    pub valeria_flag: bool,
    pub ping_a: u32,

    pub usb_backend: UsbBackend,
    pub usb_queue_depth: u32,
    pub usb_xfer_kb: u32,
    pub usb_wait: UsbWait,
    pub usb_poll: UsbPoll,
    pub usb_raw_io: bool,
    pub usb_memwatch: bool,

    pub sync: Sync,
    pub parser: H264Parser,
    pub decoder: DecoderBackend,
    pub hw_resize: bool,
    pub gpu_wait: GpuWait,
    pub keepalive: Keepalive,
    pub keepalive_late_yield: bool,
    pub present: PresentMode,
    pub present_thread: PresentThread,
    pub backbuffers: u32,
    pub monitor: i32,
    pub windowed: bool,
    pub show_window: bool,
    pub latency_probe: bool,
    pub point_sample: bool,
    /// Contrast-adaptive sharpening after scaling, 0 (off) to 1
    pub sharpen: f64,
    /// Average the scaled-down footprint in linear light (false: in gamma space)
    pub downscale_linear: bool,
    pub high_priority_stream: bool,
    pub gpu_ordinal: u32,

    pub catch_up: bool,
    pub boost: bool,
    pub mmcss: bool,
    /// Off by default: an MMCSS thread spinning on the shared GPU delayed the camera's readback.
    pub present_mmcss: bool,
    pub pin_threads: bool,
    /// Accepted for compatibility; capped at HIGH (never REALTIME).
    pub realtime_unsafe: bool,
    pub large_pages: bool,

    pub stats: bool,
    pub csv_path: Option<PathBuf>,
    pub duration_s: f64,
    pub record_path: Option<PathBuf>,
    pub selftest: bool,
    pub verbose: bool,
    pub verify_no_network: bool,
    pub usb_probe: bool,
    pub usb_restore: bool,

    /// Test hook: presenter sleeps this long after taking each picture, before claiming its surface.
    pub test_map_delay_us: u32,
    /// Test hook, no flag: the presenter holds each surface it maps this long before the map.
    pub test_map_hold_us: u32,
    /// Test hook: (picture n, ms), one presenter stall on the n-th picture, holding nothing.
    pub test_present_stall: (u64, u32),
    /// Test hook: decode surface ownership check off (the behaviour before the fix).
    pub test_no_surface_guard: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            ingest: Ingest::Valeria,
            replay_path: PathBuf::new(),
            replay_fps: 60.0,
            replay_stall_every: 0,
            replay_stall_ms: 0,
            replay_loop: true,
            udid: String::new(),
            req_width: 0,
            req_height: 0,
            size_native: true,
            fit_w: 0,
            fit_h: 0,
            size_scale: 1.0,
            audio: false,
            audio_buffer_ms: 2,
            audio_legacy: false,
            audio_level: false,
            video_only: true,
            audio_only: false,
            valeria_flag: false,
            ping_a: 0,
            usb_backend: UsbBackend::Auto,
            usb_queue_depth: 12,
            usb_xfer_kb: 64,
            usb_wait: UsbWait::Spin,
            usb_poll: UsbPoll::Lib,
            usb_raw_io: true,
            usb_memwatch: false,
            sync: Sync::CpuWait,
            parser: H264Parser::Own,
            // DXVA samples in place (no map + copy): 18 % lower last-byte-to-flip than the vendor
            // decoder at identical pixels; any refusal moves the run to the vendor decoder
            decoder: DecoderBackend::Auto,
            hw_resize: false,
            gpu_wait: GpuWait::Hybrid,
            keepalive: Keepalive::Yield,
            keepalive_late_yield: true,
            present: PresentMode::Tear,
            present_thread: PresentThread::Separate,
            backbuffers: 2,
            monitor: -1,
            windowed: true,
            show_window: true,
            latency_probe: false,
            point_sample: false,
            sharpen: 1.0,
            downscale_linear: true,
            high_priority_stream: true,
            gpu_ordinal: 0,
            catch_up: true,
            boost: true,
            mmcss: true,
            present_mmcss: false,
            pin_threads: true,
            realtime_unsafe: false,
            large_pages: false,
            stats: false,
            csv_path: None,
            duration_s: 0.0,
            record_path: None,
            selftest: false,
            verbose: false,
            verify_no_network: false,
            usb_probe: false,
            usb_restore: false,
            test_map_delay_us: 0,
            test_map_hold_us: 0,
            test_present_stall: (0, 0),
            test_no_surface_guard: false,
        }
    }
}

impl Options {
    pub fn session_config(&self) -> crate::valeria::session::SessionConfig {
        crate::valeria::session::SessionConfig {
            req_width: self.req_width,
            req_height: self.req_height,
            valeria_flag: self.valeria_flag,
            video_only: self.video_only && !self.audio_only,
            audio_only: self.audio_only,
            ping_a: self.ping_a,
        }
    }
}

fn pick<T: Copy>(v: &str, table: &[(&str, T)]) -> Result<T, String> {
    table
        .iter()
        .find(|(n, _)| *n == v)
        .map(|(_, t)| *t)
        .ok_or_else(|| {
            let names: Vec<&str> = table.iter().map(|(n, _)| *n).collect();
            format!("expected one of {}", names.join(", "))
        })
}

/// Command line.
#[derive(Parser, Debug)]
#[command(
    name = "screen-mirror",
    about = "iPhone screen over the USB cable (QuickTime screen-capture protocol), NVDEC decode, flip-model present",
    disable_version_flag = true
)]
pub struct Cli {
    /// Source: usb (the iPhone on the cable) or replay
    #[arg(long, value_name = "usb|replay")]
    pub ingest: Option<String>,
    /// .h264 (Annex-B) or .vrec/.csrec recording; implies --ingest replay
    #[arg(long, value_name = "FILE")]
    pub replay: Option<PathBuf>,
    /// Pacing for .h264 replays
    #[arg(long, value_name = "N")]
    pub replay_fps: Option<f64>,
    /// Inject a stall every S seconds (with --replay-stall-ms)
    #[arg(long, value_name = "S")]
    pub replay_stall_every: Option<u32>,
    #[arg(long, value_name = "MS")]
    pub replay_stall_ms: Option<u32>,
    /// Stop at the end of the replay file
    #[arg(long)]
    pub no_loop: bool,
    /// Phone to use (default: first Apple device)
    #[arg(long, value_name = "ID")]
    pub udid: Option<String>,
    /// Stream size requested from the phone: native (full panel, default; sharpest), auto (the size it is shown at) or WxH
    #[arg(long, value_name = "native|auto|WxH")]
    pub size: Option<String>,
    /// With --size auto: request this fraction of the on-screen size and scale up on the GPU
    #[arg(long, value_name = "F")]
    pub size_scale: Option<f64>,
    /// Forward the phone's audio and play it on the PC's default output
    #[arg(long)]
    pub audio: bool,
    /// Audio cushion target (ms); with --audio-legacy the fixed jitter margin
    #[arg(long, value_name = "N")]
    pub audio_buffer_ms: Option<i32>,
    /// The old audio renderer: fixed queue, trimmed once a second
    #[arg(long)]
    pub audio_legacy: bool,
    /// Log the audio peak level once a second
    #[arg(long)]
    pub audio_level: bool,
    /// Phone keeps its real status bar (default)
    #[arg(long, overrides_with_all = ["no_status_bar", "demo_mode"])]
    pub real_status_bar: bool,
    /// Phone shows Apple's demo status bar and no capture pill; it then ignores --size
    #[arg(long, overrides_with_all = ["real_status_bar", "demo_mode"])]
    pub no_status_bar: bool,
    /// Same as --no-status-bar
    #[arg(long, overrides_with_all = ["real_status_bar", "no_status_bar"])]
    pub demo_mode: bool,
    /// Alias of --demo-mode (0|1), kept for old scripts
    #[arg(long, value_name = "0|1")]
    pub valeria: Option<i32>,
    /// Protocol test: answer the phone's ping with this flag (0|1)
    #[arg(long, value_name = "0|1")]
    pub ping_a: Option<u32>,
    /// Request video only, no audio stream
    #[arg(long)]
    pub video_only: bool,
    /// USB stack to use for the phone
    #[arg(long, value_name = "auto|libusb0|filter|winusb")]
    pub usb_backend: Option<String>,
    /// Outstanding bulk reads
    #[arg(long, value_name = "N")]
    pub usb_qd: Option<u32>,
    /// Bulk read size
    #[arg(long, value_name = "KB")]
    pub usb_xfer: Option<u32>,
    /// How T0 waits for USB completions
    #[arg(long, value_name = "spin|block")]
    pub usb_wait: Option<String>,
    /// How T0 checks a bulk read: lib (libusb0 reap, default) or user (own ioctls, no kernel call on an empty poll)
    #[arg(long, value_name = "lib|user")]
    pub usb_poll: Option<String>,
    /// Turn off WinUSB RAW_IO on the bulk pipe
    #[arg(long)]
    pub no_raw_io: bool,
    /// Log USB buffer memory once a second
    #[arg(long)]
    pub usb_memwatch: bool,
    /// CUDA -> D3D11 hand-off
    #[arg(long, value_name = "fence|keyedmutex|cpuwait|legacy")]
    pub sync: Option<String>,
    /// Slice-header parser: own (h264-params, default; CUVID on any refusal) or cuvid
    #[arg(long, value_name = "own|cuvid")]
    pub parser: Option<String>,
    /// Decoder: auto (default: Direct3D 11 video decode, the GPU vendor's on any refusal), nvdec
    /// (the vendor decoder) or d3d11
    #[arg(long, value_name = "nvdec|d3d11|auto")]
    pub decoder: Option<String>,
    /// The vendor decoder scales to the on-screen size when that is smaller than the stream
    /// (smaller map and copy)
    #[arg(long = "nvdec-resize", alias = "hw-resize")]
    pub hw_resize: bool,
    /// How the presenter waits on decode
    #[arg(long, value_name = "hybrid|spin|block")]
    pub gpu_wait: Option<String>,
    #[arg(long, value_name = "separate|inline")]
    pub present_thread: Option<String>,
    /// GPU clock keepalive
    #[arg(long, value_name = "yield|kernel|memset|copy|off")]
    pub keepalive: Option<String>,
    #[arg(long, value_name = "tear|vsync")]
    pub present: Option<String>,
    #[arg(long, value_name = "2|3")]
    pub backbuffers: Option<u32>,
    #[arg(long, value_name = "N")]
    pub monitor: Option<i32>,
    /// A normal window (default)
    #[arg(long, overrides_with = "fullscreen")]
    pub windowed: bool,
    /// Borderless fullscreen with tearing (Esc leaves)
    #[arg(long, overrides_with = "windowed")]
    pub fullscreen: bool,
    /// Decode + copy only (benchmarks)
    #[arg(long)]
    pub no_window: bool,
    /// Point sampling (1:1 / integer scale)
    #[arg(long)]
    pub point: bool,
    /// Sharpening after scaling, 0 (off) to 1 (default 1)
    #[arg(long, value_name = "F")]
    pub sharpen: Option<f64>,
    /// How the picture is averaged when shown smaller: linear (default, physically correct) or gamma (the original's)
    #[arg(long, value_name = "linear|gamma")]
    pub downscale: Option<String>,
    /// Draw the PC's QPC millisecond clock (camera method)
    #[arg(long)]
    pub latency_probe: bool,
    #[arg(long)]
    pub early_yield: bool,
    #[arg(long)]
    pub no_stream_priority: bool,
    #[arg(long, value_name = "N")]
    pub gpu: Option<u32>,
    #[arg(long)]
    pub no_catchup: bool,
    #[arg(long)]
    pub no_boost: bool,
    #[arg(long)]
    pub no_mmcss: bool,
    /// The present thread joins MMCSS Pro Audio (default: HIGHEST, no MMCSS)
    #[arg(long)]
    pub present_mmcss: bool,
    #[arg(long)]
    pub no_pin: bool,
    /// Accepted for compatibility; priority is capped at HIGH
    #[arg(long)]
    pub realtime_unsafe: bool,
    #[arg(long)]
    pub large_pages: bool,
    /// Per-second latency line
    #[arg(long)]
    pub stats: bool,
    /// Per-frame CSV
    #[arg(long, value_name = "FILE")]
    pub csv: Option<PathBuf>,
    /// Stop after S seconds
    #[arg(long, value_name = "S")]
    pub duration: Option<f64>,
    /// Record the raw USB session
    #[arg(long, value_name = "FILE.csrec")]
    pub record: Option<PathBuf>,
    /// GPU/D3D/interop/protocol checks (no phone needed for most)
    #[arg(long)]
    pub selftest: bool,
    /// List Apple USB devices, configurations and the driver stack
    #[arg(long)]
    pub usb_probe: bool,
    /// Return a phone stuck in QuickTime mode to normal
    #[arg(long)]
    pub usb_restore: bool,
    /// Fail if the process ever holds a socket
    #[arg(long)]
    pub verify_no_network: bool,
    #[arg(short = 'v', long)]
    pub verbose: bool,
    #[command(subcommand)]
    pub cmd: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Guided test with the real iPhone attached (preflight, then numbered steps)
    PhoneTest(PhoneTestArgs),
}

#[derive(clap::Args, Debug, Default)]
pub struct PhoneTestArgs {
    /// Run only this step
    #[arg(long, value_name = "N")]
    pub step: Option<u32>,
    /// Start at this step
    #[arg(long, value_name = "N")]
    pub from: Option<u32>,
    /// Run only the steps that verify themselves (no y/n questions)
    #[arg(long)]
    pub non_interactive: bool,
    /// Machine-readable progress lines on stdout
    #[arg(long)]
    pub json: bool,
    /// Only the read-only preflight checks (what Check setup uses)
    #[arg(long)]
    pub preflight_only: bool,
    /// Phone to test (default: first Apple device)
    #[arg(long, value_name = "ID")]
    pub udid: Option<String>,
}

impl Options {
    /// The exe's command line without the program name. `phone-test` is not accepted here.
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        let cli = Cli::try_parse_from(
            std::iter::once("screen-mirror".to_string()).chain(args.iter().cloned()),
        )
        .map_err(|e| e.to_string())?;
        if cli.cmd.is_some() {
            return Err("phone-test is not a long-running mode; use api::phone_test_main".into());
        }
        cli.into_options()
    }
}

impl Cli {
    pub fn into_options(self) -> Result<Options, String> {
        let mut o = Options::default();
        let bad = |flag: &str, v: &str, why: String| format!("bad value for --{flag}: {v} ({why})");
        if let Some(v) = &self.ingest {
            o.ingest = pick(
                v,
                &[
                    ("usb", Ingest::Valeria),
                    ("replay", Ingest::Replay),
                    ("valeria", Ingest::Valeria),
                ],
            )
            .map_err(|e| bad("ingest", v, e))?;
        }
        if let Some(p) = self.replay {
            o.replay_path = p;
            o.ingest = Ingest::Replay;
        }
        if let Some(f) = self.replay_fps {
            if f <= 0.0 {
                return Err(format!("bad value for --replay-fps: {f}"));
            }
            o.replay_fps = f;
        }
        if let Some(v) = self.replay_stall_every {
            o.replay_stall_every = v;
        }
        if let Some(v) = self.replay_stall_ms {
            o.replay_stall_ms = v;
        }
        o.replay_loop = !self.no_loop;
        if let Some(u) = self.udid {
            o.udid = u;
        }
        if let Some(s) = &self.size {
            match s.as_str() {
                "native" => {
                    o.req_width = 0;
                    o.req_height = 0;
                    o.size_native = true;
                }
                "auto" => {
                    o.req_width = 0;
                    o.req_height = 0;
                    o.size_native = false;
                }
                _ => {
                    let (w, h) = s
                        .split_once('x')
                        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
                        .ok_or_else(|| format!("bad value for --size: {s}"))?;
                    if !(16..=8192).contains(&w) || !(16..=8192).contains(&h) {
                        return Err(format!("bad value for --size: {s}"));
                    }
                    o.req_width = w;
                    o.req_height = h;
                }
            }
        }
        o.audio_legacy = self.audio_legacy;
        if let Some(f) = self.size_scale {
            if !(0.25..=1.0).contains(&f) {
                return Err(format!("bad value for --size-scale: {f} (0.25 to 1)"));
            }
            o.size_scale = f;
        }
        if let Some(v) = self.audio_buffer_ms {
            o.audio_buffer_ms = v.clamp(1, 200) as u32;
        } else if o.audio_legacy {
            o.audio_buffer_ms = 4; // the old renderer's default margin
        }
        o.audio_level = self.audio_level || std::env::var_os("SM_AUDIO_LEVEL").is_some();
        if self.audio {
            o.audio = true;
            o.video_only = false;
        }
        if self.no_status_bar || self.demo_mode {
            o.valeria_flag = true;
        }
        if self.real_status_bar {
            o.valeria_flag = false;
        }
        if let Some(v) = self.valeria {
            o.valeria_flag = v != 0;
        }
        if let Some(v) = self.ping_a {
            o.ping_a = v;
        }
        if self.video_only {
            o.video_only = true;
        }
        if let Some(v) = &self.usb_backend {
            o.usb_backend = pick(
                v,
                &[
                    ("auto", UsbBackend::Auto),
                    ("libusb0", UsbBackend::Libusb0),
                    ("filter", UsbBackend::Libusb0),
                    ("winusb", UsbBackend::WinUsb),
                ],
            )
            .map_err(|e| bad("usb-backend", v, e))?;
        }
        if let Some(v) = self.usb_qd {
            if !(1..=32).contains(&v) {
                return Err(format!("bad value for --usb-qd: {v}"));
            }
            o.usb_queue_depth = v;
        }
        if let Some(v) = self.usb_xfer {
            if !(1..=1024).contains(&v) {
                return Err(format!("bad value for --usb-xfer: {v}"));
            }
            o.usb_xfer_kb = v;
        }
        if let Some(v) = &self.usb_wait {
            o.usb_wait = pick(
                v,
                &[
                    ("spin", UsbWait::Spin),
                    ("block", UsbWait::Iocp),
                    ("iocp", UsbWait::Iocp),
                    ("hybrid", UsbWait::Iocp),
                ],
            )
            .map_err(|e| bad("usb-wait", v, e))?;
        }
        if let Some(v) = &self.usb_poll {
            o.usb_poll = pick(v, &[("lib", UsbPoll::Lib), ("user", UsbPoll::User)])
                .map_err(|e| bad("usb-poll", v, e))?;
        }
        o.usb_raw_io = !self.no_raw_io;
        o.usb_memwatch = self.usb_memwatch;
        if let Some(v) = &self.sync {
            o.sync = pick(
                v,
                &[
                    ("fence", Sync::Fence),
                    ("keyedmutex", Sync::KeyedMutex),
                    ("cpuwait", Sync::CpuWait),
                    ("legacy", Sync::Legacy),
                ],
            )
            .map_err(|e| bad("sync", v, e))?;
        }
        if let Some(v) = &self.parser {
            o.parser = pick(v, &[("own", H264Parser::Own), ("cuvid", H264Parser::BuiltIn)])
                .map_err(|e| bad("parser", v, e))?;
        }
        if let Some(v) = &self.decoder {
            o.decoder = pick(
                v,
                &[
                    ("nvdec", DecoderBackend::Vendor),
                    ("d3d11", DecoderBackend::D3d11),
                    ("auto", DecoderBackend::Auto),
                ],
            )
            .map_err(|e| bad("decoder", v, e))?;
        }
        o.hw_resize = self.hw_resize;
        if o.decoder == DecoderBackend::D3d11 && o.parser == H264Parser::BuiltIn {
            return Err("--decoder d3d11 needs the own parser (drop --parser cuvid)".into());
        }
        if let Some(v) = &self.gpu_wait {
            o.gpu_wait = pick(
                v,
                &[
                    ("hybrid", GpuWait::Hybrid),
                    ("spin", GpuWait::Spin),
                    ("block", GpuWait::Block),
                ],
            )
            .map_err(|e| bad("gpu-wait", v, e))?;
        }
        if let Some(v) = &self.present_thread {
            o.present_thread = pick(
                v,
                &[
                    ("separate", PresentThread::Separate),
                    ("inline", PresentThread::Inline),
                ],
            )
            .map_err(|e| bad("present-thread", v, e))?;
        }
        if let Some(v) = &self.keepalive {
            o.keepalive = pick(
                v,
                &[
                    ("yield", Keepalive::Yield),
                    ("kernel", Keepalive::Kernel),
                    ("memset", Keepalive::Memset),
                    ("copy", Keepalive::Copy),
                    ("off", Keepalive::Off),
                ],
            )
            .map_err(|e| bad("keepalive", v, e))?;
        }
        if let Some(v) = &self.present {
            o.present = pick(
                v,
                &[
                    ("tear", PresentMode::Tear),
                    ("vsync", PresentMode::Vsync),
                    ("vsync-aligned", PresentMode::Vsync),
                ],
            )
            .map_err(|e| bad("present", v, e))?;
        }
        if let Some(v) = self.backbuffers {
            if !(2..=3).contains(&v) {
                return Err(format!("bad value for --backbuffers: {v}"));
            }
            o.backbuffers = v;
        }
        if let Some(v) = self.monitor {
            o.monitor = v;
        }
        if self.fullscreen {
            o.windowed = false;
        }
        if self.windowed {
            o.windowed = true;
        }
        o.show_window = !self.no_window;
        o.point_sample = self.point;
        if let Some(f) = self.sharpen {
            if !(0.0..=1.0).contains(&f) {
                return Err(format!("--sharpen {f}: use 0 to 1"));
            }
            o.sharpen = f;
        }
        if let Some(d) = &self.downscale {
            o.downscale_linear = match d.as_str() {
                "linear" => true,
                "gamma" => false,
                _ => return Err(format!("--downscale {d}: use linear or gamma")),
            };
        }
        o.latency_probe = self.latency_probe;
        o.keepalive_late_yield = !self.early_yield;
        o.high_priority_stream = !self.no_stream_priority;
        if let Some(g) = self.gpu {
            o.gpu_ordinal = g;
        }
        o.catch_up = !self.no_catchup;
        if self.no_boost {
            o.boost = false;
            o.mmcss = false;
            o.pin_threads = false;
        }
        if self.no_mmcss {
            o.mmcss = false;
        }
        o.present_mmcss = self.present_mmcss;
        if self.no_pin {
            o.pin_threads = false;
        }
        o.realtime_unsafe = self.realtime_unsafe;
        o.large_pages = self.large_pages;
        o.stats = self.stats;
        o.csv_path = self.csv;
        if let Some(d) = self.duration {
            o.duration_s = d;
        }
        o.record_path = self.record;
        o.selftest = self.selftest;
        o.usb_probe = self.usb_probe;
        o.usb_restore = self.usb_restore;
        o.verify_no_network = self.verify_no_network;
        o.verbose = self.verbose;
        if o.usb_queue_depth as u64 * o.usb_xfer_kb as u64 * 1024 + (16u64 << 20) > (32u64 << 20) {
            return Err(
                "--usb-qd x --usb-xfer must leave 16 MB of the 32 MB ring free (e.g. 12 x 64 KB)"
                    .into(),
            );
        }
        if o.ingest == Ingest::Replay && o.replay_path.as_os_str().is_empty() {
            return Err("--ingest replay needs --replay FILE".into());
        }
        Ok(o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        let mut v = vec!["screen-mirror"];
        v.extend_from_slice(args);
        Cli::try_parse_from(v)
            .map_err(|e| e.to_string())?
            .into_options()
    }

    #[test]
    fn defaults_match_cpp() {
        let o = parse(&[]).unwrap();
        assert_eq!(o.usb_queue_depth, 12);
        assert_eq!(o.usb_xfer_kb, 64);
        assert_eq!(o.sync, Sync::CpuWait);
        assert_eq!(o.keepalive, Keepalive::Yield);
        assert!(o.show_window && o.video_only && !o.valeria_flag);
        assert!(o.windowed && o.size_native && o.usb_poll == UsbPoll::Lib && !o.audio_legacy);
        assert_eq!(o.audio_buffer_ms, 2);
        let o = parse(&[
            "--windowed",
            "--size",
            "native",
            "--usb-poll",
            "user",
            "--audio-legacy",
        ])
        .unwrap();
        assert!(o.windowed && o.size_native && o.usb_poll == UsbPoll::User && o.audio_legacy);
        assert_eq!(o.audio_buffer_ms, 4);
        assert!(parse(&["--usb-poll", "kernel"]).is_err());
        assert_eq!(parse(&[]).unwrap().size_scale, 1.0);
        assert_eq!(parse(&["--size-scale", "0.5"]).unwrap().size_scale, 0.5);
        assert!(parse(&["--size-scale", "0.1"]).is_err() && parse(&["--size-scale", "2"]).is_err());
        assert!(!parse(&["--windowed", "--fullscreen"]).unwrap().windowed);
        assert!(parse(&["--fullscreen", "--windowed"]).unwrap().windowed);
        assert_eq!(
            (o_default().parser, o_default().decoder),
            (H264Parser::Own, DecoderBackend::Auto)
        );
        let o = parse(&["--parser", "cuvid", "--decoder", "auto"]).unwrap();
        assert_eq!(
            (o.parser, o.decoder),
            (H264Parser::BuiltIn, DecoderBackend::Auto)
        );
        assert_eq!(
            parse(&["--decoder", "d3d11"]).unwrap().decoder,
            DecoderBackend::D3d11
        );
        assert!(parse(&["--decoder", "d3d11", "--parser", "cuvid"]).is_err());
        assert!(!o_default().hw_resize && parse(&["--nvdec-resize"]).unwrap().hw_resize);
        assert!(parse(&["--decoder", "dxva"]).is_err() && parse(&["--parser", "ffmpeg"]).is_err());
    }

    fn o_default() -> Options {
        parse(&[]).unwrap()
    }

    #[test]
    fn flags() {
        let o = parse(&[
            "--replay",
            "x.vrec",
            "--no-loop",
            "--stats",
            "--fullscreen",
            "--size",
            "auto",
            "--no-boost",
        ])
        .unwrap();
        assert_eq!(o.ingest, Ingest::Replay);
        assert!(
            !o.replay_loop
                && o.stats
                && !o.windowed
                && !o.size_native
                && !o.mmcss
                && !o.pin_threads
        );
        let o = parse(&[
            "--size",
            "642x1389",
            "--audio",
            "--no-status-bar",
            "--usb-wait",
            "block",
        ])
        .unwrap();
        assert_eq!((o.req_width, o.req_height), (642, 1389));
        assert!(o.audio && !o.video_only && o.valeria_flag && o.usb_wait == UsbWait::Iocp);
        assert!(parse(&["--usb-qd", "32", "--usb-xfer", "1024"]).is_err());
        assert!(parse(&["--ingest", "replay"]).is_err());
        assert!(parse(&["--size", "8x8"]).is_err());
        let o = parse(&["--no-status-bar", "--real-status-bar"]).unwrap();
        assert!(!o.valeria_flag);
        assert!(parse(&["--realtime-unsafe"]).unwrap().realtime_unsafe);
    }
}
