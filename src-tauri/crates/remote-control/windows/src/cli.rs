//! Command line (clap derive); the `///` docs below are the `--help` text. Dispatch is in `main.rs`.

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "blehid",
    version,
    about = "Windows -> Bluetooth input forwarder (advertises as a BLE HID keyboard/mouse)",
    long_about = "blehid turns this Windows PC into a Bluetooth HID peripheral (HOGP). Your \
target device (phone/tablet/TV) connects TO this PC and sees a \"Bluetooth keyboard/mouse\"; \
it will NOT appear in Windows' own paired-devices list.\n\n\
Capture limits: user-mode input hooks cannot capture the local Secure Attention Sequence \
(Ctrl+Alt+Del), the UAC secure desktop, or the lock screen, and may not suppress input to \
elevated windows unless blehid is run elevated."
)]
pub struct Cli {
    /// Increase verbosity (-v = debug, -vv = trace).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Emit machine-readable JSON where supported (list/doctor).
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print bonded/connected targets and exit.
    List,

    /// Non-interactive forwarding; auto-selects a target.
    Run(RunArgs),

    /// Remove a bond (forget a target).
    Unpair {
        /// Target address or name.
        target: String,
    },

    /// Diagnostics: adapter caps, peripheral support, advertising test,
    /// permissions, and the active report map.
    Doctor(DoctorArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    Exclusive,
    Shared,
}

impl From<ModeArg> for crate::config::Mode {
    fn from(m: ModeArg) -> Self {
        match m {
            ModeArg::Exclusive => crate::config::Mode::Exclusive,
            ModeArg::Shared => crate::config::Mode::Shared,
        }
    }
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Auto-select this target by address or name.
    #[arg(long)]
    pub target: Option<String>,

    /// Capture mode. Exclusive suppresses local input (KVM); shared does not.
    /// Without it, forwarding started by the hotkey in an interactive run is
    /// exclusive; a headless run and any automatic start are shared.
    #[arg(long, value_enum)]
    pub mode: Option<ModeArg>,

    /// Capture toggle hotkey, e.g. "Ctrl+Alt+F12".
    #[arg(long)]
    pub hotkey: Option<String>,

    /// Advertised device name.
    #[arg(long)]
    pub name: Option<String>,

    /// Do not forward mouse input.
    #[arg(long)]
    pub no_mouse: bool,

    /// Do not forward keyboard input.
    #[arg(long)]
    pub no_keyboard: bool,

    /// Begin forwarding as soon as the target connects (skip the hotkey). The
    /// hotkey still toggles capture off/on.
    #[arg(long)]
    pub auto_start: bool,

    /// Diagnostic: force the LE link up from our side (we become central). Proves
    /// the link but does NOT deliver HID (iOS must be the central for HID).
    #[arg(long)]
    pub maintain_link: bool,

    /// Temporarily send LEFT Shift as Caps Lock so it can act as the iPad
    /// Globe/Fn key (map Caps Lock -> Globe in iPad Modifier Keys). Right Shift
    /// still types capitals.
    #[arg(long)]
    pub shift_as_fn: bool,

    /// Vertical scroll sensitivity (raw units per tick; higher = less sensitive).
    #[arg(long)]
    pub scroll_step: Option<i32>,

    /// Horizontal / side-swipe sensitivity (higher = less sensitive).
    #[arg(long)]
    pub pan_step: Option<i32>,

    /// F1/F12 page-swipe magnitude in units (~168 = one iOS swipe). F1 left, F12 right.
    #[arg(long)]
    pub sidescroll: Option<i32>,

    /// F1/F12 swipe glide speed: units per report (lower = smoother/slower glide;
    /// below 1.0 = slower than one notch per report; up to 127 = near-instant).
    #[arg(long)]
    pub sidescroll_speed: Option<f32>,

    /// Easing curve for the F1/F12 swipe glide (e.g. sine-in-out, cubic-out).
    #[arg(long, value_enum)]
    pub sidescroll_easing: Option<crate::config::Easing>,

    /// Shift+F1/Shift+F12 vertical scroll magnitude in units (Shift+F1 up, Shift+F12 down).
    #[arg(long)]
    pub scroll: Option<i32>,

    /// Vertical scroll glide speed: units per report (lower = smoother/slower).
    #[arg(long)]
    pub scroll_speed: Option<f32>,

    /// Easing curve for the Shift+F1/Shift+F12 vertical scroll glide.
    #[arg(long, value_enum)]
    pub scroll_easing: Option<crate::config::Easing>,

    /// Enable the Consumer Control (media/volume) report.
    #[arg(long)]
    pub consumer: bool,

    /// Enable the EXPERIMENTAL digitizer/touch path; falls back to
    /// pointer + scroll on targets that don't accept it.
    #[arg(long)]
    pub touch: bool,

    /// Override the presented PnP Vendor ID (hex, e.g. 1D6B).
    #[arg(long, value_parser = parse_hex_u16)]
    pub vid: Option<u16>,

    /// Override the presented PnP Product ID (hex).
    #[arg(long, value_parser = parse_hex_u16)]
    pub pid: Option<u16>,

    /// High-resolution scrolling: off (old report map), auto (the host turns
    /// it on) or force (on from the start).
    #[arg(long, value_enum)]
    pub hires_scroll: Option<crate::config::HiresScroll>,

    /// Do not ask the phone for the fast connection interval.
    #[arg(long)]
    pub no_fast_link: bool,

    /// Reports in flight to the Bluetooth stack (1 to 4, default 1).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=4))]
    pub notify_credits: Option<u8>,

    /// No process or thread priority tuning.
    #[arg(long)]
    pub no_tuning: bool,

    /// Input path: auto (wired native while the cable is up, else Bluetooth), bluetooth or wired.
    #[arg(long, value_enum)]
    pub transport: Option<crate::config::Transport>,

    /// Run under a supervisor: print `ready` once advertising, stop on Ctrl+C,
    /// Ctrl+Break or stdin close, and skip the live status line.
    #[arg(long)]
    pub headless: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Print the active HID Report Map (report descriptor) as a hex dump.
    #[arg(long)]
    pub dump_report_map: bool,
}

fn parse_hex_u16(s: &str) -> Result<u16, String> {
    let s = s.trim_start_matches("0x").trim_start_matches("0X");
    u16::from_str_radix(s, 16).map_err(|e| format!("invalid hex u16 '{s}': {e}"))
}

/// The saved config with the `run` flags layered over it.
pub fn apply_run_args(cfg: crate::config::Config, args: &RunArgs) -> crate::config::Config {
    crate::api::Options::from(args).apply(cfg)
}
