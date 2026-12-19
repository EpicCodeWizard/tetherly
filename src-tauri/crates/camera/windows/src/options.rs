//! Command line and `Options`; flags that touch the same setting apply in the order given.

use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};

pub use camera_ios::assembler::BoundaryMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GpuWait {
    #[default]
    Hybrid,
    Spin,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Keepalive {
    #[default]
    Kernel,
    Memset,
    Off,
}

/// Camera profile to ask the phone for (`--profile`); `None` never sends a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PhoneProfile {
    #[default]
    None,
    Phone,
    Standard,
    LowLatency,
    LowLatencyHevc,
}

impl PhoneProfile {
    /// The SetProfile value on the wire, or None for "do not send".
    pub fn wire(self) -> Option<u32> {
        match self {
            PhoneProfile::None => None,
            PhoneProfile::Phone => Some(0),
            PhoneProfile::LowLatency => Some(1),
            PhoneProfile::LowLatencyHevc => Some(2),
            PhoneProfile::Standard => Some(3),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CopyMode {
    #[default]
    Linear,
    TwoPlane2D,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub list_devices: bool,
    pub verify_no_network: bool,
    pub self_test: bool,
    pub bench: bool,
    pub bench_micro_only: bool,
    pub preview: bool,
    pub stats: bool,
    pub verbose: bool,
    pub no_mf: bool,
    pub no_ds: bool,
    pub udid: String,
    pub csv_path: String,
    pub replay_path: String,
    pub name_override: String,
    pub replay_fps: f64,
    pub replay_loop: bool,
    pub replay_stall_every_s: f64,
    pub replay_stall_ms: f64,
    pub replay_naive: bool,
    pub dump_dir: String,
    pub dump_frames: u32,
    pub duration_s: f64,
    pub boundary: BoundaryMode,
    pub copy_mode: CopyMode,
    pub inline_assembler: bool,
    pub inline_decode: bool,
    pub spin_stages: bool,
    pub gpu_wait: GpuWait,
    pub keepalive: Keepalive,
    pub mmcss: bool,
    /// The mapper joins MMCSS (`--mapper-mmcss`); off, it runs at TIME_CRITICAL (see tuning).
    pub mapper_mmcss: bool,
    pub pin_threads: bool,
    /// `--realtime-unsafe`: capped at HIGH, REALTIME is never used.
    pub realtime_class: bool,
    pub host_register: bool,
    pub amds_boost: bool,
    pub frame_server_boost: bool,
    pub catch_up: bool,
    pub reader_spin_us: u32,
    pub gpu_ordinal: u32,
    pub ds_per_user: bool,
    pub ds_buffers: u32,
    pub shared_slot: bool,
    pub ds_zero_copy: bool,
    pub own_h264_parser: bool,
    pub hash_frames: bool,
    pub test_map_delay_us: u32,
    pub test_map_hold_us: u32,
    pub test_decode_delay_us: u32,
    pub test_decode_stall: (u64, u32),
    pub test_no_surface_guard: bool,
    pub test_scribble_bitstream: bool,
    pub mf_gpu: bool,
    pub phone_profile: PhoneProfile,
    pub latency_events: bool,
    /// Exit 3 on any socket but the AMDS loopback; a host running other features sets false.
    pub abort_on_foreign_sockets: bool,
    /// Open the phone's channels only while an app reads a camera (`--on-demand`).
    pub on_demand: bool,
    /// With `on_demand`: seconds the phone keeps streaming after the last app leaves (`--linger`).
    pub linger_s: f64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            list_devices: false,
            verify_no_network: false,
            self_test: false,
            bench: false,
            bench_micro_only: false,
            preview: false,
            stats: false,
            verbose: false,
            no_mf: false,
            no_ds: false,
            udid: String::new(),
            csv_path: String::new(),
            replay_path: String::new(),
            name_override: String::new(),
            replay_fps: 0.0,
            replay_loop: true,
            replay_stall_every_s: 0.0,
            replay_stall_ms: 0.0,
            replay_naive: false,
            dump_dir: String::new(),
            dump_frames: 0,
            duration_s: 0.0,
            boundary: BoundaryMode::Auto,
            copy_mode: CopyMode::Linear,
            inline_assembler: true,
            inline_decode: true,
            spin_stages: false,
            gpu_wait: GpuWait::Hybrid,
            keepalive: Keepalive::Kernel,
            mmcss: true,
            mapper_mmcss: false,
            pin_threads: true,
            realtime_class: false,
            host_register: true,
            amds_boost: true,
            frame_server_boost: true,
            catch_up: true,
            reader_spin_us: 3000,
            gpu_ordinal: 0,
            ds_per_user: true,
            ds_buffers: 1,
            shared_slot: true,
            ds_zero_copy: false,
            own_h264_parser: true,
            hash_frames: false,
            test_map_delay_us: 0,
            test_map_hold_us: 0,
            test_decode_delay_us: 0,
            test_decode_stall: (0, 0),
            test_no_surface_guard: false,
            test_scribble_bitstream: false,
            mf_gpu: false,
            phone_profile: PhoneProfile::None,
            latency_events: true,
            abort_on_foreign_sockets: true,
            on_demand: false,
            linger_s: 8.0,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "camera",
    about = "iPhone camera over USB -> NVDEC -> two virtual cameras",
    args_override_self = true,
    args_conflicts_with_subcommands = true,
    disable_version_flag = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Option<Cmd>,

    /// Enumerate USB-attached iPhones and exit
    #[arg(long)]
    list_devices: bool,
    /// Select a specific device
    #[arg(long, value_name = "UDID")]
    udid: Option<String>,
    /// Which virtual cameras to create (default both)
    #[arg(long, value_parser = ["both", "ds", "mf"])]
    cams: Option<String>,
    /// Same as --cams ds
    #[arg(long)]
    no_mf: bool,
    /// Same as --cams mf
    #[arg(long)]
    no_ds: bool,
    /// Full percentile table on exit
    #[arg(long)]
    stats: bool,
    /// Per-frame timing export
    #[arg(long, value_name = "PATH")]
    csv: Option<String>,
    /// Prove the USB-only constraint and exit
    #[arg(long)]
    verify_no_network: bool,
    /// Run the full verification suite
    #[arg(long)]
    self_test: bool,
    /// Startup micro-benchmarks and pipeline variants
    #[arg(long)]
    bench: bool,
    /// Micro-benchmarks only
    #[arg(long)]
    bench_micro: bool,
    /// Accepted; the preview window is not available
    #[arg(long)]
    preview: bool,
    /// Full HRESULT/CUresult decoding
    #[arg(long)]
    verbose: bool,
    /// Feed a canned Annex-B stream instead of the phone
    #[arg(long, value_name = "FILE")]
    replay: Option<String>,
    /// Device name to use with --replay (default iPhone-Sim)
    #[arg(long)]
    name: Option<String>,
    /// Pacing for --replay (default: SPS timing, else 60)
    #[arg(long, value_name = "FPS")]
    replay_fps: Option<f64>,
    /// Stop at end of file instead of looping
    #[arg(long)]
    replay_once: bool,
    /// Stop after s seconds
    #[arg(long, value_name = "S")]
    duration: Option<f64>,
    /// Do not append the next AUD to each AU (shows fallback cost)
    #[arg(long)]
    replay_naive: bool,
    /// Hold frames every <s> seconds (with --replay-stall-ms)
    #[arg(long, value_name = "S")]
    replay_stall_every: Option<f64>,
    #[arg(long, value_name = "MS")]
    replay_stall_ms: Option<f64>,
    /// Write the first n decoded frames as .nv12
    #[arg(long, num_args = 2, value_names = ["DIR", "N"])]
    dump: Option<Vec<String>>,
    #[arg(long, value_parser = ["auto", "aud", "length", "next-frame"])]
    boundary: Option<String>,
    /// NVDEC surface readback strategy
    #[arg(long, value_parser = ["linear", "2d"])]
    copy: Option<String>,
    #[arg(long)]
    inline_assembler: bool,
    /// Assemble AUs on their own thread
    #[arg(long)]
    separate_assembler: bool,
    /// Parse/submit on their own thread
    #[arg(long)]
    decode_thread: bool,
    #[arg(long)]
    block: bool,
    /// Spinning hand-offs (costs a core per stage)
    #[arg(long)]
    spin: bool,
    /// How the mapper waits for decode and DMA (default hybrid)
    #[arg(long, value_parser = ["hybrid", "spin", "block"])]
    gpu_wait: Option<String>,
    /// How the GPU is kept out of idle clocks (default kernel)
    #[arg(long, value_parser = ["kernel", "memset", "off"])]
    keepalive: Option<String>,
    #[arg(long)]
    no_mmcss: bool,
    /// The mapper thread joins MMCSS too (default: TIME_CRITICAL, no MMCSS)
    #[arg(long)]
    mapper_mmcss: bool,
    #[arg(long)]
    no_pin: bool,
    #[arg(long)]
    no_host_register: bool,
    /// Leave Apple Mobile Device Service at normal priority
    #[arg(long)]
    no_amds_boost: bool,
    /// Leave the Camera Frame Server process at its normal priority
    #[arg(long)]
    no_fs_boost: bool,
    /// Publish every decoded frame after a stall
    #[arg(long)]
    no_catchup: bool,
    /// Accepted for compatibility; priorities are capped at HIGH
    #[arg(long)]
    realtime_unsafe: bool,
    #[arg(long)]
    realtime: bool,
    #[arg(long)]
    no_realtime: bool,
    /// No priority or power changes outside default HIGH
    #[arg(long)]
    no_boost: bool,
    #[arg(long)]
    no_poll_status: bool,
    #[arg(long)]
    no_gpu_keepalive: bool,
    /// Consumer spin window after the wake-ahead signal (default 3000)
    #[arg(long, value_name = "US")]
    reader_spin_us: Option<u32>,
    #[arg(long, value_name = "ORDINAL")]
    gpu: Option<u32>,
    /// Register the DirectShow device machine-wide (admin)
    #[arg(long)]
    ds_machine: bool,
    /// DirectShow allocator buffers (default 1)
    #[arg(long, value_name = "N")]
    ds_buffers: Option<u32>,
    /// DirectShow readers read the Media Foundation section, so one DMA feeds both (default on)
    #[arg(long, value_parser = ["on", "off"])]
    shared_slot: Option<String>,
    /// DirectShow samples point into the shared slot (no consumer copy; implies --copy 2d)
    #[arg(long)]
    ds_zero_copy: bool,
    /// Media Foundation samples as GPU textures when the client's device is on this GPU
    #[arg(long)]
    mf_gpu: bool,
    /// H.264 parser: own (h264-params, default) or cuvid (NVIDIA's parser)
    #[arg(long, value_parser = ["own", "cuvid"])]
    h264_parser: Option<String>,
    /// Ask the phone for a camera profile (default: never ask)
    #[arg(long, value_parser = ["phone", "standard", "low-latency", "low-latency-hevc"])]
    profile: Option<String>,
    /// Do not send the once-a-second latency event
    #[arg(long)]
    no_latency_events: bool,
    /// Stream from the phone only while an app reads a camera
    #[arg(long)]
    on_demand: bool,
    /// Seconds the phone keeps streaming after the last app leaves (with --on-demand, default 8)
    #[arg(long, value_name = "S")]
    linger: Option<f64>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Cmd {
    /// Copy the camera DLLs to Program Files and register them (elevated)
    Install(InstallArgs),
    /// Unregister and remove the camera DLLs (elevated)
    Uninstall(InstallArgs),
    /// Guided test with the real iPhone attached
    PhoneTest(PhoneTestArgs),
}

#[derive(clap::Args, Debug, Clone, Default)]
pub struct InstallArgs {
    /// Folder with the x64 camerafy_mf.dll and camerafy_ds.dll (default: next to camera.exe)
    #[arg(long)]
    pub x64_dir: Option<String>,
    /// Folder with the x86 camerafy_ds.dll (default: native\ds_filter\build\x86\Release)
    #[arg(long)]
    pub x86_dir: Option<String>,
    /// Print every step without changing anything
    #[arg(long)]
    pub dry_run: bool,
}

/// `phone-test` flags; the guided tester itself is `tetherly_tests::camera::phone_test`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct PhoneTestArgs {
    /// Run only step <n>
    #[arg(long)]
    pub step: Option<u32>,
    /// Start at step <n>
    #[arg(long)]
    pub from: Option<u32>,
    /// Run only the steps that verify themselves (no y/n questions)
    #[arg(long)]
    pub non_interactive: bool,
    /// Machine-readable progress lines on stdout
    #[arg(long)]
    pub json: bool,
    /// Run the preflight checks only (Check setup uses this)
    #[arg(long)]
    pub preflight_only: bool,
    /// Select a specific device
    #[arg(long)]
    pub udid: Option<String>,
    /// Seconds of streaming for the latency step (default 30)
    #[arg(long, default_value_t = 30)]
    pub seconds: u64,
}

pub enum Parsed {
    Run(Options),
    PhoneTest(PhoneTestArgs),
    Install(InstallArgs),
    Uninstall(InstallArgs),
}

fn indices(m: &ArgMatches, id: &str) -> Vec<usize> {
    if m.value_source(id) != Some(clap::parser::ValueSource::CommandLine) {
        return Vec::new();
    }
    m.indices_of(id).map(|i| i.collect()).unwrap_or_default()
}

pub fn parse() -> Result<Parsed, clap::Error> {
    parse_from(std::env::args())
}

pub fn parse_from(args: impl IntoIterator<Item = String>) -> Result<Parsed, clap::Error> {
    // "/?" means help too
    let args: Vec<String> = args
        .into_iter()
        .map(|a| if a == "/?" { "--help".into() } else { a })
        .collect();
    let m = Cli::command().try_get_matches_from(args)?;
    let cli = Cli::from_arg_matches(&m)?;
    match cli.cmd.clone() {
        Some(Cmd::Install(a)) => return Ok(Parsed::Install(a)),
        Some(Cmd::Uninstall(a)) => return Ok(Parsed::Uninstall(a)),
        Some(Cmd::PhoneTest(a)) => return Ok(Parsed::PhoneTest(a)),
        None => {}
    }
    let mut o = Options {
        list_devices: cli.list_devices,
        verify_no_network: cli.verify_no_network,
        self_test: cli.self_test,
        stats: cli.stats,
        preview: cli.preview,
        verbose: cli.verbose,
        udid: cli.udid.clone().unwrap_or_default(),
        csv_path: cli.csv.clone().unwrap_or_default(),
        replay_path: cli.replay.clone().unwrap_or_default(),
        name_override: cli.name.clone().unwrap_or_default(),
        replay_fps: cli.replay_fps.unwrap_or(0.0),
        replay_loop: !cli.replay_once,
        duration_s: cli.duration.unwrap_or(0.0),
        replay_naive: cli.replay_naive,
        replay_stall_every_s: cli.replay_stall_every.unwrap_or(0.0),
        replay_stall_ms: cli.replay_stall_ms.unwrap_or(0.0),
        reader_spin_us: cli.reader_spin_us.unwrap_or(3000),
        gpu_ordinal: cli.gpu.unwrap_or(0),
        ds_buffers: cli.ds_buffers.unwrap_or(1),
        ..Options::default()
    };
    if let Some(d) = &cli.dump {
        o.dump_dir = d[0].clone();
        o.dump_frames = d[1].trim().parse().unwrap_or(0);
    }
    if cli.bench || cli.bench_micro {
        o.bench = true;
    }
    o.bench_micro_only = cli.bench_micro;
    if cli.no_mmcss {
        o.mmcss = false;
    }
    if cli.mapper_mmcss {
        o.mapper_mmcss = true;
    }
    if cli.no_pin {
        o.pin_threads = false;
    }
    if cli.no_host_register {
        o.host_register = false;
    }
    if cli.no_catchup {
        o.catch_up = false;
    }
    if cli.ds_machine {
        o.ds_per_user = false;
    }
    if let Some(b) = &cli.boundary {
        o.boundary = match b.as_str() {
            "aud" => BoundaryMode::Aud,
            "length" => BoundaryMode::Length,
            "next-frame" => BoundaryMode::NextFrame,
            _ => BoundaryMode::Auto,
        };
    }
    if let Some(c) = &cli.copy {
        o.copy_mode = if c == "2d" {
            CopyMode::TwoPlane2D
        } else {
            CopyMode::Linear
        };
    }
    if let Some(s) = &cli.shared_slot {
        o.shared_slot = s == "on";
    }
    if cli.ds_zero_copy {
        o.ds_zero_copy = true;
        o.copy_mode = CopyMode::TwoPlane2D;
    }
    if cli.mf_gpu {
        o.mf_gpu = true;
    }
    if let Some(p) = &cli.h264_parser {
        o.own_h264_parser = p == "own";
    }
    if let Some(p) = &cli.profile {
        o.phone_profile = match p.as_str() {
            "low-latency" => PhoneProfile::LowLatency,
            "low-latency-hevc" => PhoneProfile::LowLatencyHevc,
            "standard" => PhoneProfile::Standard,
            _ => PhoneProfile::Phone,
        };
    }
    if cli.no_latency_events {
        o.latency_events = false;
    }
    o.on_demand = cli.on_demand;
    if let Some(s) = cli.linger {
        o.linger_s = s.max(0.0);
    }

    // Order-sensitive flags, replayed by their position on the command line.
    let mut ev: Vec<(usize, &str, Option<String>)> = Vec::new();
    for id in [
        "cams",
        "no_mf",
        "no_ds",
        "inline_assembler",
        "separate_assembler",
        "decode_thread",
        "block",
        "spin",
        "gpu_wait",
        "no_poll_status",
        "keepalive",
        "no_gpu_keepalive",
        "no_amds_boost",
        "no_fs_boost",
        "no_boost",
        "no_realtime",
        "realtime_unsafe",
    ] {
        let vals: Vec<String> = m
            .get_raw(id)
            .map(|v| v.map(|s| s.to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        for (k, i) in indices(&m, id).into_iter().enumerate() {
            ev.push((i, id, vals.get(k).cloned()));
        }
    }
    ev.sort_by_key(|e| e.0);
    for (_, id, v) in ev {
        match id {
            "cams" => match v.as_deref() {
                Some("ds") => (o.no_ds, o.no_mf) = (false, true),
                Some("mf") => (o.no_ds, o.no_mf) = (true, false),
                _ => (o.no_ds, o.no_mf) = (false, false),
            },
            "no_mf" => o.no_mf = true,
            "no_ds" => o.no_ds = true,
            "inline_assembler" => o.inline_assembler = true,
            "separate_assembler" => (o.inline_assembler, o.inline_decode) = (false, false),
            "decode_thread" => o.inline_decode = false,
            "block" => o.spin_stages = false,
            "spin" => (o.spin_stages, o.inline_decode) = (true, false),
            "gpu_wait" => {
                o.gpu_wait = match v.as_deref() {
                    Some("spin") => GpuWait::Spin,
                    Some("block") => GpuWait::Block,
                    _ => GpuWait::Hybrid,
                }
            }
            "no_poll_status" => o.gpu_wait = GpuWait::Block,
            "keepalive" => {
                o.keepalive = match v.as_deref() {
                    Some("memset") => Keepalive::Memset,
                    Some("off") => Keepalive::Off,
                    _ => Keepalive::Kernel,
                }
            }
            "no_gpu_keepalive" => o.keepalive = Keepalive::Off,
            "no_amds_boost" => o.amds_boost = false,
            "no_fs_boost" => o.frame_server_boost = false,
            "no_boost" => {
                o.amds_boost = false;
                o.frame_server_boost = false;
                o.realtime_class = false;
            }
            "no_realtime" => o.realtime_class = false,
            "realtime_unsafe" => o.realtime_class = true,
            _ => {}
        }
    }
    if !o.replay_path.is_empty() && o.name_override.is_empty() {
        o.name_override = "iPhone-Sim".into();
    }
    Ok(Parsed::Run(o))
}
