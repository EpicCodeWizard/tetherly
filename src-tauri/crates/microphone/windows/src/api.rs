//! The microphone as a library for the Tetherly host: typed options, `run`, and the one-shot
//! actions that were `microphone.exe` runs.

use tetherly_windows::Ctx;

use crate::app::{self, Mode};
use crate::options;

pub use crate::options::HwBackend;

/// Which microphones to create.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mics {
    #[default]
    Both,
    /// Only the DirectShow microphone "(Tether fast)".
    Sw,
    /// Only the USB microphone "(Tether)" (or a cable).
    Hw,
    /// Neither: the stream only, for tests and latency checks.
    None,
}

/// Sample format of the synthetic phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SynFormat {
    S16,
    #[default]
    F32,
    S24,
    S32,
}

/// The phone generated in-process, for tests.
#[derive(Clone, Debug)]
pub struct Synthetic {
    pub rate: u32,
    pub frames: u32,
    pub channels: u32,
    pub format: SynFormat,
    pub jitter_ms: f64,
    pub drift_ppm: f64,
    pub silent: bool,
}

impl Default for Synthetic {
    fn default() -> Self {
        Self {
            rate: 48000,
            frames: 128,
            channels: 1,
            format: SynFormat::F32,
            jitter_ms: 0.0,
            drift_ppm: 0.0,
            silent: false,
        }
    }
}

/// Everything the CLI could set for the long-running receiver.
#[derive(Clone, Debug)]
pub struct Options {
    /// --name (default the phone's name; "iPhone-Sim" with `synthetic`)
    pub name: Option<String>,
    /// --udid: pick one phone
    pub udid: Option<String>,
    /// --mics / --no-sw / --no-hw
    pub mics: Mics,
    /// --stats
    pub stats: bool,
    /// --csv
    pub csv: Option<String>,
    /// --duration (0 = until stopped)
    pub duration_s: f64,
    /// --verbose
    pub verbose: bool,
    /// --hw-backend
    pub hw_backend: HwBackend,
    /// --usbip-port (0 = any free port; nothing attaches to it then)
    pub usbip_port: u16,
    /// --hw-device
    pub hw_device: Option<String>,
    /// --hw-exclusive
    pub hw_exclusive: bool,
    /// --hw-shared
    pub hw_shared: bool,
    /// --jitter-ms
    pub jitter_ms: f64,
    /// --jitter-fixed
    pub jitter_fixed: bool,
    /// --jitter-shrink-s (0 = never)
    pub jitter_shrink_s: f64,
    /// --hw-catchup-ms
    pub hw_catchup_ms: f64,
    /// --usb-class: 1 or 2
    pub usb_class: u8,
    /// --ds-catchup-ms
    pub ds_catchup_ms: f64,
    /// --ds-min-ms
    pub ds_min_ms: f64,
    /// --ds-machine (admin)
    pub ds_machine: bool,
    /// --opus-bitrate (low class links only)
    pub opus_bitrate: u32,
    /// --opus-frame-ms as samples at 48 kHz: 120 or 240
    pub opus_frame_48k: u16,
    /// --opus-late-ms
    pub opus_late_ms: f64,
    /// --synthetic and --synthetic-*
    pub synthetic: Option<Synthetic>,
    /// --no-mmcss (false)
    pub mmcss: bool,
    /// --no-pin (false)
    pub pin_cpus: bool,
    /// --no-amds-boost (false)
    pub amds_boost: bool,
    /// hidden --usbmux-port (tests; always 127.0.0.1; 0: the usbmux service in use)
    pub usbmux_port: u16,
    /// Start the attach task (tests turn it off).
    pub usbip_attach: bool,
    /// Stream from the phone only while an app records (the microphones stay up).
    pub on_demand: bool,
    /// With `on_demand`: seconds the phone keeps streaming after the last app stops.
    pub linger_s: f64,
}

impl Default for Options {
    fn default() -> Self {
        Self::from_internal(&options::Options::default())
    }
}

impl Options {
    /// The CLI flags of the receiver (as `microphone.exe` took them, without the program name).
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        use clap::Parser;
        let cli = options::Cli::try_parse_from(
            std::iter::once("microphone".to_string()).chain(args.iter().cloned()),
        )
        .map_err(|e| e.to_string())?;
        Ok(Self::from_internal(&options::Options::from_cli(&cli)?))
    }

    fn from_internal(o: &options::Options) -> Options {
        let opt = |s: &String| if s.is_empty() { None } else { Some(s.clone()) };
        Options {
            name: if o.synthetic && o.name_override == "iPhone-Sim" {
                None
            } else {
                opt(&o.name_override)
            },
            udid: opt(&o.udid),
            mics: match (o.no_sw, o.no_hw) {
                (true, false) => Mics::Hw,
                (false, true) => Mics::Sw,
                (true, true) => Mics::None,
                (false, false) => Mics::Both,
            },
            stats: o.stats,
            csv: opt(&o.csv_path),
            duration_s: o.duration_s,
            verbose: o.verbose,
            hw_backend: o.hw_backend,
            usbip_port: o.usbip_port,
            hw_device: opt(&o.hw_device),
            hw_exclusive: o.hw_exclusive,
            hw_shared: o.hw_shared,
            jitter_ms: o.jitter_ms,
            jitter_fixed: o.jitter_fixed,
            jitter_shrink_s: o.jitter_shrink_s,
            hw_catchup_ms: o.hw_catchup_ms,
            usb_class: o.usb_class,
            ds_catchup_ms: o.ds_catchup_ms,
            ds_min_ms: o.ds_min_ms,
            ds_machine: !o.ds_per_user,
            opus_bitrate: o.opus_bitrate,
            opus_frame_48k: o.opus_frame_48k,
            opus_late_ms: o.opus_late_ms,
            synthetic: o.synthetic.then_some(Synthetic {
                rate: o.syn_rate,
                frames: o.syn_frames,
                channels: o.syn_channels,
                format: match o.syn_format {
                    1 => SynFormat::S16,
                    3 => SynFormat::S24,
                    4 => SynFormat::S32,
                    _ => SynFormat::F32,
                },
                jitter_ms: o.syn_jitter_ms,
                drift_ppm: o.syn_drift_ppm,
                silent: o.syn_silent,
            }),
            mmcss: o.mmcss,
            pin_cpus: o.pin_cpus,
            amds_boost: o.amds_boost,
            usbmux_port: o.usbmux_port,
            usbip_attach: o.usbip_attach,
            on_demand: o.on_demand,
            linger_s: o.linger_s,
        }
    }

    /// The flat options the receiver code takes.
    pub fn to_internal(&self) -> Result<options::Options, String> {
        let syn = self.synthetic.clone();
        let o = options::Options {
            no_sw: matches!(self.mics, Mics::Hw | Mics::None),
            no_hw: matches!(self.mics, Mics::Sw | Mics::None),
            stats: self.stats,
            verbose: self.verbose,
            udid: self.udid.clone().unwrap_or_default(),
            csv_path: self.csv.clone().unwrap_or_default(),
            name_override: self.name.clone().unwrap_or_else(|| {
                if syn.is_some() {
                    "iPhone-Sim".into()
                } else {
                    String::new()
                }
            }),
            duration_s: self.duration_s,
            hw_device: self.hw_device.clone().unwrap_or_default(),
            hw_exclusive: self.hw_exclusive,
            hw_shared: self.hw_shared,
            hw_backend: self.hw_backend,
            usbip_port: self.usbip_port,
            usbip_attach: self.usbip_attach,
            jitter_ms: self.jitter_ms,
            jitter_fixed: self.jitter_fixed,
            jitter_shrink_s: self.jitter_shrink_s,
            hw_catchup_ms: self.hw_catchup_ms,
            usb_class: self.usb_class,
            ds_catchup_ms: self.ds_catchup_ms,
            ds_min_ms: self.ds_min_ms,
            ds_per_user: !self.ds_machine,
            opus_bitrate: self.opus_bitrate.clamp(6000, 128_000),
            opus_frame_48k: if self.opus_frame_48k <= 120 { 120 } else { 240 },
            opus_late_ms: self.opus_late_ms,
            synthetic: syn.is_some(),
            mmcss: self.mmcss,
            pin_cpus: self.pin_cpus,
            amds_boost: self.amds_boost,
            usbmux_port: self.usbmux_port,
            on_demand: self.on_demand,
            linger_s: self.linger_s,
            ..Default::default()
        };
        let mut o = o;
        if let Some(s) = syn {
            o.syn_rate = s.rate;
            o.syn_frames = s.frames;
            o.syn_channels = s.channels;
            o.syn_format = match s.format {
                SynFormat::S16 => 1,
                SynFormat::F32 => 2,
                SynFormat::S24 => 3,
                SynFormat::S32 => 4,
            };
            o.syn_jitter_ms = s.jitter_ms;
            o.syn_drift_ppm = s.drift_ppm;
            o.syn_silent = s.silent;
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
        if !(1..=2).contains(&o.usb_class) {
            return Err("usb_class must be 1 or 2".into());
        }
        Ok(o)
    }
}

/// Exit codes of `run`, as the exe's.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_BAD_OPTIONS: i32 = 2;
pub const EXIT_NOT_USB_ONLY: i32 = 3;
pub const EXIT_NETWORK_VIOLATION: i32 = 4;
pub const EXIT_ALREADY_RUNNING: i32 = 5;

fn internal(opts: &Options, ctx: &Ctx) -> Result<options::Options, i32> {
    opts.to_internal().map_err(|e| {
        ctx.err(&e);
        EXIT_BAD_OPTIONS
    })
}

/// Runs the receiver until stopped and returns the exe's exit code; safe to call again.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    let rc = match internal(&opts, &ctx) {
        Ok(o) => app::run_mode(&o, Mode::Receiver, Some(ctx)),
        Err(rc) => rc,
    };
    // a refused second run (exit 5) leaves the running one's state alone
    if rc != EXIT_ALREADY_RUNNING {
        crate::hwout::set_hw_state(crate::hwout::HwState::Off);
    }
    rc
}

pub use crate::hwout::{ATTACH_TIMEOUT, HwState, hw_state};

/// Runs one mode of the receiver code (the self test and bench pass theirs from tetherly-tests).
pub fn one_shot(opts: Options, ctx: Ctx, mode: Mode) -> Result<(), String> {
    let o = opts.to_internal()?;
    match app::run_mode(&o, mode, Some(ctx)) {
        0 => Ok(()),
        EXIT_ALREADY_RUNNING => Err("another receiver is running".into()),
        rc => Err(format!("failed (exit code {rc}); see the log")),
    }
}

/// --measure-usb: publish to app latency of the USB microphone.
pub fn measure_usb(opts: Options, ctx: Ctx) -> Result<(), String> {
    one_shot(opts, ctx, Mode::MeasureUsb)
}

/// --setup-usb-endpoints: Windows' capture effects off on the USB microphone (elevated).
pub fn setup_usb_endpoints(ctx: Ctx) -> Result<(), String> {
    one_shot(Options::default(), ctx, Mode::SetupUsbEndpoints)
}

#[derive(Clone, Debug, Default)]
pub struct NetworkReport {
    /// Every socket held during the 10 s.
    pub sockets: Vec<String>,
    /// The ones that break the USB-only rule.
    pub violations: Vec<String>,
}

/// Runs the receiver for 10 s and lists every socket this process held (other features' too).
pub fn verify_no_network(opts: Options, ctx: Ctx) -> Result<NetworkReport, String> {
    let mut o = opts.to_internal()?;
    o.verify_no_network = true;
    *app::VERIFY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let rc = app::run_mode(&o, Mode::Receiver, Some(ctx));
    let seen = app::VERIFY.lock().unwrap_or_else(|e| e.into_inner()).take();
    match (rc, seen) {
        (0 | 4, Some((sockets, violations))) => Ok(NetworkReport {
            sockets,
            violations,
        }),
        (rc, _) => Err(format!(
            "the receiver did not run (exit code {rc}); see the log"
        )),
    }
}

#[derive(Clone, Debug, Default)]
pub struct PhoneDevice {
    pub udid: String,
    pub device_id: u32,
    pub connection_type: String,
    /// Refused by the receiver (not USB).
    pub refused: bool,
}

/// --list-devices, typed (usbmuxd on 127.0.0.1:`usbmux_port`; 0: the usbmux service in use).
pub fn list_devices(usbmux_port: u16) -> Result<Vec<PhoneDevice>, String> {
    crate::usbmux::set_port(usbmux_port);
    let devs = crate::usbmux::CLIENT.list_devices()?;
    Ok(devs
        .into_iter()
        .map(|d| PhoneDevice {
            refused: !d.is_usb(),
            udid: d.udid,
            device_id: d.device_id,
            connection_type: d.connection_type,
        })
        .collect())
}

#[derive(Clone, Debug, Default)]
pub struct OutputInfo {
    pub name: String,
    pub id: String,
    pub cable: bool,
    pub own_driver_feed: bool,
}

/// Render endpoints for a cable backend, and whether the USB microphone is installed.
pub fn list_outputs() -> Result<(bool, Vec<OutputInfo>), String> {
    let r = std::thread::spawn(|| {
        let com = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
            .is_ok()
        };
        let r = crate::hwout::list_outputs();
        if com {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
        r
    })
    .join()
    .map_err(|_| "listing outputs failed".to_string())?;
    let usb = crate::usbip::client_installed() && crate::usbip::attach_task_installed();
    Ok((
        usb,
        r?.into_iter()
            .map(|e| OutputInfo {
                name: e.name,
                id: e.id,
                cable: e.cable,
                own_driver_feed: e.own,
            })
            .collect(),
    ))
}

#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    pub source: Option<String>,
    pub source86: Option<String>,
    pub skip_apple_devices: bool,
    pub keep_windows_effects: bool,
    /// Only the DirectShow filter.
    pub ds_only: bool,
    /// Never download usbip-win2; fail with where to get it.
    pub require_usbip: bool,
}

/// `microphone install`; needs an elevated process.
pub fn install(opts: InstallOptions, ctx: Ctx) -> Result<(), String> {
    let _sink = crate::console::set_sink(Some(ctx));
    let a = options::InstallArgs {
        source: opts.source,
        source86: opts.source86,
        skip_apple_devices: opts.skip_apple_devices,
        keep_windows_effects: opts.keep_windows_effects,
        ds_only: opts.ds_only,
        require_usbip: opts.require_usbip,
    };
    crate::install::run_elevated(&options::Command::Install(a))
}

/// `microphone uninstall`; needs an elevated process.
pub fn uninstall(remove_usbip: bool, ds_only: bool, ctx: Ctx) -> Result<(), String> {
    let _sink = crate::console::set_sink(Some(ctx));
    crate::install::run_elevated(&options::Command::Uninstall(options::UninstallArgs {
        remove_usbip,
        ds_only,
    }))
}

/// The setup checks as one JSON document; `install_only` false also asks usbmuxd and the phone.
pub fn preflight(install_only: bool) -> Result<String, String> {
    let r = std::thread::spawn(move || {
        let com = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
            .is_ok()
        };
        let mut checks = crate::preflight::install_checks(true, true);
        if !install_only {
            let (pc, _) = crate::preflight::phone_checks("");
            checks = pc.into_iter().chain(checks).collect();
        }
        if com {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
        checks
    })
    .join()
    .map_err(|_| "the preflight check failed".to_string())?;
    let ok = r.iter().all(|c| c.ok || !c.required);
    let v = serde_json::json!({
        "ok": ok,
        "checks": r.iter().map(|c| serde_json::json!({"group": c.group, "name": c.name, "ok": c.ok, "required": c.required, "detail": c.detail, "hint": c.hint})).collect::<Vec<_>>(),
    });
    Ok(v.to_string())
}

#[derive(clap::Parser)]
#[command(name = "microphone")]
struct ToolCli {
    #[command(subcommand)]
    cmd: ToolCmd,
}

#[derive(clap::Subcommand)]
enum ToolCmd {
    Install(options::InstallArgs),
    Uninstall(options::UninstallArgs),
    RelayBoost(options::RelayBoostArgs),
    SetupUsbEndpoints,
}

/// `tetherly.exe --tool microphone <verb> ...`, for the steps that run elevated or as a scheduled
/// task: `install [..]` and `uninstall [..]` (elevated; `setup::install`/`setup::uninstall` call the same code),
/// `relay-boost on|off` (the relay priority task) and `setup-usb-endpoints` (the setup task).
/// Logs go to `ctx`; the return value is the exit code. None when `args` is not one of these.
pub fn tool(args: &[String], ctx: Ctx) -> Option<i32> {
    use clap::Parser;
    let verb = args.first()?;
    if !matches!(
        verb.as_str(),
        "install" | "uninstall" | "relay-boost" | "setup-usb-endpoints"
    ) {
        return None;
    }
    let cli = match ToolCli::try_parse_from(
        std::iter::once("microphone".to_string()).chain(args.iter().cloned()),
    ) {
        Ok(c) => c,
        Err(e) => {
            ctx.err(e.to_string().trim_end());
            return Some(EXIT_BAD_OPTIONS);
        }
    };
    let err = |ctx: &Ctx, r: Result<(), String>| match r {
        Ok(()) => EXIT_OK,
        Err(e) => {
            ctx.err(&format!("\x1b[31merror:\x1b[0m {e}"));
            EXIT_FAILED
        }
    };
    Some(match cli.cmd {
        ToolCmd::Install(a) => {
            let _sink = crate::console::set_sink(Some(ctx.clone()));
            err(&ctx, crate::install::run_elevated(&options::Command::Install(a)))
        }
        ToolCmd::Uninstall(a) => {
            let _sink = crate::console::set_sink(Some(ctx.clone()));
            err(&ctx, crate::install::run_elevated(&options::Command::Uninstall(a)))
        }
        ToolCmd::RelayBoost(a) => {
            let _sink = crate::console::set_sink(Some(ctx));
            crate::relay::task_main(&a.action)
        }
        ToolCmd::SetupUsbEndpoints => {
            let c = ctx.clone();
            err(&c, setup_usb_endpoints(ctx))
        }
    })
}
