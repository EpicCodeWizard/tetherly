//! The command line (clap; `///` on `Cli` and the args structs is `--help` text) and the flat
//! options the receiver takes.

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum Mics {
    Both,
    Sw,
    Hw,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum HwBackend {
    Auto,
    Usb,
    Cable,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum SynFormat {
    S16,
    F32,
    S24,
    S32,
}

#[derive(Parser, Debug)]
#[command(
    name = "microphone",
    about = "The iPhone's microphone as Windows microphones, over the Tetherly data link"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// List USB-connected iPhones and exit
    #[arg(long)]
    pub list_devices: bool,
    /// List audio output endpoints (virtual cables for the hw mic) and exit
    #[arg(long)]
    pub list_outputs: bool,
    /// Pick one phone when several are connected
    #[arg(long, value_name = "udid")]
    pub udid: Option<String>,
    /// Which microphones to create (default both)
    #[arg(long, value_enum)]
    pub mics: Option<Mics>,
    /// Same as --mics hw
    #[arg(long)]
    pub no_sw: bool,
    /// Same as --mics sw
    #[arg(long)]
    pub no_hw: bool,
    /// Per-stage latency table on exit
    #[arg(long)]
    pub stats: bool,
    /// Per-packet timing export
    #[arg(long, value_name = "path")]
    pub csv: Option<String>,
    /// Stop after s seconds
    #[arg(long, value_name = "s", default_value_t = 0.0)]
    pub duration: f64,
    /// Microphone name (default: the phone's name)
    #[arg(long, value_name = "name")]
    pub name: Option<String>,
    /// Run for 10 s and list every socket the process held
    #[arg(long)]
    pub verify_no_network: bool,
    /// Run the test suite (no phone needed)
    #[arg(long)]
    pub self_test: bool,
    /// Measure the jitter buffer and the hw output path (no phone needed)
    #[arg(long)]
    pub bench: bool,
    /// Measure the USB microphone from the ring to an app (no phone needed)
    #[arg(long)]
    pub measure_usb: bool,
    /// Turn Windows' capture effects off on the USB microphone (elevated)
    #[arg(long)]
    pub setup_usb_endpoints: bool,
    /// Log every event on the audio path
    #[arg(long)]
    pub verbose: bool,

    /// auto (default: the USB microphone when installed), usb, or cable
    #[arg(long, value_enum, default_value_t = HwBackend::Auto, help_heading = "hw microphone")]
    pub hw_backend: HwBackend,
    /// The USB microphone's USB/IP port on 127.0.0.1 (default 3241)
    #[arg(
        long,
        value_name = "port",
        default_value_t = 3241,
        help_heading = "hw microphone"
    )]
    pub usbip_port: u16,
    /// Render endpoint whose name contains <name> (default: the driver, else a cable)
    #[arg(long, value_name = "name", help_heading = "hw microphone")]
    pub hw_device: Option<String>,
    /// Exclusive mode on any output (the driver's feed uses it by default)
    #[arg(long, help_heading = "hw microphone")]
    pub hw_exclusive: bool,
    /// Smallest shared period even on the driver's feed
    #[arg(long, help_heading = "hw microphone")]
    pub hw_shared: bool,
    /// Jitter buffer cushion (default 2)
    #[arg(
        long,
        value_name = "ms",
        default_value_t = 2.0,
        help_heading = "hw microphone"
    )]
    pub jitter_ms: f64,
    /// Keep the target fixed (default: grow 0.5 ms after each underrun)
    #[arg(long, help_heading = "hw microphone")]
    pub jitter_fixed: bool,
    /// Step a grown cushion back down 0.5 ms after this many seconds without an underrun (default 10, 0 = never)
    #[arg(
        long,
        value_name = "s",
        default_value_t = 10.0,
        help_heading = "hw microphone"
    )]
    pub jitter_shrink_s: f64,
    /// Drop old audio above this much buffered (default 60)
    #[arg(
        long,
        value_name = "ms",
        default_value_t = 60.0,
        help_heading = "hw microphone"
    )]
    pub hw_catchup_ms: f64,
    /// USB microphone: 1 = USB Audio Class 1, full speed, 1 ms packets (default); 2 = USB Audio
    /// Class 2, high speed, 125 us packets
    #[arg(long, value_name = "1|2", default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2), help_heading = "hw microphone")]
    pub usb_class: u8,

    /// Apps that fall behind skip to the newest audio above this (default 100, 0 = never)
    #[arg(
        long,
        value_name = "ms",
        default_value_t = 100.0,
        help_heading = "sw microphone (DirectShow)"
    )]
    pub ds_catchup_ms: f64,
    /// Deliver at least this much audio per sample (default 0: each packet at once)
    #[arg(
        long,
        value_name = "ms",
        default_value_t = 0.0,
        help_heading = "sw microphone (DirectShow)"
    )]
    pub ds_min_ms: f64,
    /// Register the DirectShow device machine-wide (admin)
    #[arg(long, help_heading = "sw microphone (DirectShow)")]
    pub ds_machine: bool,

    /// Opus bitrate (CBR) the phone uses while the link is low class (Bluetooth); 6000..=128000
    #[arg(long, value_name = "bit/s", default_value_t = 48000, help_heading = "Bluetooth (Opus)")]
    pub opus_bitrate: u32,
    /// Opus frame length: 2.5 or 5 (default 5: half the packets, so header overhead fits Bluetooth)
    #[arg(long, value_name = "ms", default_value_t = 5.0, help_heading = "Bluetooth (Opus)")]
    pub opus_frame_ms: f64,
    /// Conceal an Opus frame that has not arrived this long after the last one (default 30)
    #[arg(long, value_name = "ms", default_value_t = 30.0, help_heading = "Bluetooth (Opus)")]
    pub opus_late_ms: f64,

    /// Generate the phone's packets in-process (no USB, no sockets)
    #[arg(long, help_heading = "Testing without a phone")]
    pub synthetic: bool,
    #[arg(
        long,
        value_name = "hz",
        default_value_t = 48000,
        help_heading = "Testing without a phone"
    )]
    pub synthetic_rate: u32,
    #[arg(
        long,
        value_name = "n",
        default_value_t = 128,
        help_heading = "Testing without a phone"
    )]
    pub synthetic_frames: u32,
    #[arg(
        long,
        value_name = "n",
        default_value_t = 1,
        help_heading = "Testing without a phone"
    )]
    pub synthetic_channels: u32,
    #[arg(long, value_enum, default_value_t = SynFormat::F32, help_heading = "Testing without a phone")]
    pub synthetic_format: SynFormat,
    /// Random extra delay per packet
    #[arg(
        long,
        value_name = "ms",
        default_value_t = 0.0,
        help_heading = "Testing without a phone"
    )]
    pub synthetic_jitter_ms: f64,
    /// Phone clock error
    #[arg(
        long,
        value_name = "ppm",
        default_value_t = 0.0,
        allow_hyphen_values = true,
        help_heading = "Testing without a phone"
    )]
    pub synthetic_drift_ppm: f64,
    /// Zeros instead of a 440 Hz tone
    #[arg(long, help_heading = "Testing without a phone")]
    pub synthetic_silent: bool,

    #[arg(long, help_heading = "Tuning")]
    pub no_mmcss: bool,
    /// Leave the audio threads on any core instead of the host's CPU plan
    #[arg(long, help_heading = "Tuning")]
    pub no_pin: bool,
    #[arg(long, help_heading = "Tuning")]
    pub no_amds_boost: bool,
    /// All of the above off
    #[arg(long, help_heading = "Tuning")]
    pub no_boost: bool,

    /// usbmuxd's port on 127.0.0.1 (tests only; 0, the default: the usbmux service in use)
    #[arg(long, default_value_t = 0)]
    pub usbmux_port: u16,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Install for this PC (register.cmd): usbip-win2, the files, the DirectShow
    /// filter (x64 and x86), the scheduled tasks. Elevated.
    Install(InstallArgs),
    /// Undo install (unregister.cmd). Elevated.
    Uninstall(UninstallArgs),
    /// Guided test with the real iPhone: preflight checks, then each microphone end to end
    PhoneTest(PhoneTestArgs),
    /// Run by the relay priority task as SYSTEM: Apple's USB relay to HIGH (on) or back (off)
    RelayBoost(RelayBoostArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct RelayBoostArgs {
    /// on or off
    pub action: String,
}

#[derive(Args, Debug, Clone, Default)]
pub struct PhoneTestArgs {
    /// Run only step <n>
    #[arg(long, value_name = "n")]
    pub step: Option<u32>,
    /// Start at step <n>
    #[arg(long, value_name = "n")]
    pub from: Option<u32>,
    /// Only the steps that verify themselves; never ask
    #[arg(long)]
    pub non_interactive: bool,
    /// Machine-readable progress lines on stdout (text goes to stderr)
    #[arg(long)]
    pub json: bool,
    /// Only the preflight checks
    #[arg(long)]
    pub preflight_only: bool,
    /// Only the install checks (what Check setup reports)
    #[arg(long)]
    pub install_only: bool,
    /// Seconds of audio per capture step
    #[arg(long, default_value_t = 5.0)]
    pub seconds: f64,
    /// Microphone name (default: the phone's name)
    #[arg(long)]
    pub name: Option<String>,
    /// Pick one phone when several are connected
    #[arg(long)]
    pub udid: Option<String>,
    /// Skip the DirectShow microphone
    #[arg(long)]
    pub no_sw: bool,
    /// Skip the USB microphone
    #[arg(long)]
    pub no_hw: bool,
    /// Tuning off in the receiver it starts
    #[arg(long)]
    pub no_boost: bool,
    /// usbmuxd's port on 127.0.0.1 (tests only; 0: the usbmux service in use)
    #[arg(long, default_value_t = 0)]
    pub usbmux_port: u16,
}

#[derive(Args, Debug, Clone, Default)]
pub struct InstallArgs {
    /// Folder with microphone.exe and the x64 continuitymicrophone_ds.dll
    #[arg(long)]
    pub source: Option<String>,
    /// Folder with the x86 continuitymicrophone_ds.dll
    #[arg(long)]
    pub source86: Option<String>,
    /// Do not install Apple Devices
    #[arg(long)]
    pub skip_apple_devices: bool,
    /// Keep Windows' capture effects (Voice Clarity) on the USB microphone
    #[arg(long)]
    pub keep_windows_effects: bool,
    /// Only the DirectShow filter (register.cmd): copy and register both DLLs, nothing else
    #[arg(long)]
    pub ds_only: bool,
    /// Never download usbip-win2: stop with where to get it when it is missing (Set up)
    #[arg(long)]
    pub require_usbip: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct UninstallArgs {
    /// Also uninstall usbip-win2 (restart needed)
    #[arg(long)]
    pub remove_usbip: bool,
    /// Only the DirectShow filter (unregister.cmd)
    #[arg(long)]
    pub ds_only: bool,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub list_devices: bool,
    pub list_outputs: bool,
    pub verify_no_network: bool,
    pub self_test: bool,
    pub bench: bool,
    pub measure_usb: bool,
    pub setup_usb_endpoints: bool,
    pub stats: bool,
    pub verbose: bool,
    pub no_sw: bool,
    pub no_hw: bool,

    pub udid: String,
    pub csv_path: String,
    pub name_override: String,
    pub duration_s: f64,

    pub hw_device: String,
    pub hw_exclusive: bool,
    pub hw_shared: bool,
    pub hw_backend: HwBackend,
    /// 0 = any (tests)
    pub usbip_port: u16,
    /// Start the attach task (off in the self-test).
    pub usbip_attach: bool,
    pub jitter_ms: f64,
    pub jitter_fixed: bool,
    pub jitter_shrink_s: f64,
    pub hw_catchup_ms: f64,
    pub usb_class: u8,

    pub ds_catchup_ms: f64,
    pub ds_min_ms: f64,
    pub ds_per_user: bool,

    pub opus_bitrate: u32,
    /// samples per Opus frame at 48 kHz: 120 (2.5 ms) or 240 (5 ms)
    pub opus_frame_48k: u16,
    pub opus_late_ms: f64,

    pub synthetic: bool,
    pub syn_rate: u32,
    pub syn_frames: u32,
    pub syn_channels: u32,
    pub syn_format: u8,
    pub syn_jitter_ms: f64,
    pub syn_drift_ppm: f64,
    pub syn_silent: bool,

    pub mmcss: bool,
    pub pin_cpus: bool,
    pub amds_boost: bool,
    pub usbmux_port: u16,
    /// Open the phone's channels only while an app records from a microphone.
    pub on_demand: bool,
    /// With `on_demand`: seconds the phone keeps streaming after the last app stops.
    pub linger_s: f64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            list_devices: false,
            list_outputs: false,
            verify_no_network: false,
            self_test: false,
            bench: false,
            measure_usb: false,
            setup_usb_endpoints: false,
            stats: false,
            verbose: false,
            no_sw: false,
            no_hw: false,
            udid: String::new(),
            csv_path: String::new(),
            name_override: String::new(),
            duration_s: 0.0,
            hw_device: String::new(),
            hw_exclusive: false,
            hw_shared: false,
            hw_backend: HwBackend::Auto,
            usbip_port: 3241,
            usbip_attach: true,
            jitter_ms: 2.0,
            jitter_fixed: false,
            jitter_shrink_s: 10.0,
            hw_catchup_ms: 60.0,
            usb_class: 1,
            ds_catchup_ms: 100.0,
            ds_min_ms: 0.0,
            ds_per_user: true,
            opus_bitrate: 48000,
            opus_frame_48k: 240,
            opus_late_ms: 30.0,
            synthetic: false,
            syn_rate: 48000,
            syn_frames: 128,
            syn_channels: 1,
            syn_format: 2,
            syn_jitter_ms: 0.0,
            syn_drift_ppm: 0.0,
            syn_silent: false,
            mmcss: true,
            pin_cpus: true,
            amds_boost: true,
            usbmux_port: 0,
            on_demand: false,
            linger_s: 8.0,
        }
    }
}

impl Options {
    pub fn from_cli(c: &Cli) -> Result<Self, String> {
        let (mut no_sw, mut no_hw) = match c.mics {
            None | Some(Mics::Both) => (false, false),
            Some(Mics::Sw) => (false, true),
            Some(Mics::Hw) => (true, false),
        };
        no_sw |= c.no_sw;
        no_hw |= c.no_hw;
        let mut o = Options {
            list_devices: c.list_devices,
            list_outputs: c.list_outputs,
            verify_no_network: c.verify_no_network,
            self_test: c.self_test,
            bench: c.bench,
            measure_usb: c.measure_usb,
            setup_usb_endpoints: c.setup_usb_endpoints,
            stats: c.stats,
            verbose: c.verbose,
            no_sw,
            no_hw,
            udid: c.udid.clone().unwrap_or_default(),
            csv_path: c.csv.clone().unwrap_or_default(),
            name_override: c.name.clone().unwrap_or_default(),
            duration_s: c.duration,
            hw_device: c.hw_device.clone().unwrap_or_default(),
            hw_exclusive: c.hw_exclusive,
            hw_shared: c.hw_shared,
            hw_backend: c.hw_backend,
            usbip_port: c.usbip_port,
            usbip_attach: true,
            jitter_ms: c.jitter_ms,
            jitter_fixed: c.jitter_fixed,
            jitter_shrink_s: c.jitter_shrink_s,
            hw_catchup_ms: c.hw_catchup_ms,
            usb_class: c.usb_class,
            ds_catchup_ms: c.ds_catchup_ms,
            ds_min_ms: c.ds_min_ms,
            ds_per_user: !c.ds_machine,
            opus_bitrate: c.opus_bitrate.clamp(6000, 128_000),
            opus_frame_48k: if c.opus_frame_ms < 3.75 { 120 } else { 240 },
            opus_late_ms: c.opus_late_ms,
            synthetic: c.synthetic,
            syn_rate: c.synthetic_rate,
            syn_frames: c.synthetic_frames,
            syn_channels: c.synthetic_channels,
            syn_format: match c.synthetic_format {
                SynFormat::S16 => 1,
                SynFormat::F32 => 2,
                SynFormat::S24 => 3,
                SynFormat::S32 => 4,
            },
            syn_jitter_ms: c.synthetic_jitter_ms,
            syn_drift_ppm: c.synthetic_drift_ppm,
            syn_silent: c.synthetic_silent,
            mmcss: !c.no_mmcss && !c.no_boost,
            pin_cpus: !c.no_pin && !c.no_boost,
            amds_boost: !c.no_amds_boost && !c.no_boost,
            usbmux_port: c.usbmux_port,
            on_demand: false,
            linger_s: 8.0,
        };
        if o.synthetic && o.name_override.is_empty() {
            o.name_override = "iPhone-Sim".into();
        }
        if o.syn_frames < 1
            || o.syn_frames > 4096
            || o.syn_channels < 1
            || o.syn_channels > 8
            || o.syn_rate < 8000
        {
            return Err(
                "synthetic format out of range (frames 1..4096, channels 1..8, rate >= 8000)"
                    .into(),
            );
        }
        Ok(o)
    }
}
