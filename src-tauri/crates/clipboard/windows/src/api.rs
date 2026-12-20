//! In-process API for the Tetherly host: the long-running bridge (`run`) and the one-shot commands.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tetherly_windows::Ctx;

use crate::app::{self, controller::PairingState, platform, settings};
use crate::core::BridgeMode;

/// `run` result when another process holds the single-instance mutex.
pub const ALREADY_RUNNING: i32 = 3;

/// Default single-instance mutex name of the clipboard feature.
pub const DEFAULT_INSTANCE: &str = "Tetherly.Clipboard.v2";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Use the mode saved in settings.json.
    #[default]
    Auto,
    /// Switch to wired and save it (--wired).
    Wired,
    /// Switch to wireless and save it (--wireless).
    Wireless,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub mode: Mode,
    /// Stop after this long (--exit-after MS).
    pub exit_after: Option<Duration>,
    /// Folder holding cbpng.dll and the libvips bundle; default imaging\ next to the exe.
    pub imaging_dir: Option<PathBuf>,
    /// Settings and data folder; default TETHERLY_CLIPBOARD_DATA_DIR, else the clipboard app data folders.
    pub data_dir: Option<PathBuf>,
    /// Single-instance mutex name; default "Tetherly.Clipboard.v2" (TETHERLY_CLIPBOARD_INSTANCE_NAME in the tests).
    pub instance_name: Option<String>,
    /// Drive roots whose clipboard files are skipped instead of read; the host may change it while running.
    pub excluded_roots: ExcludedRoots,
    /// Grant the hold to a phone app that asks, so it keeps the channel between transfers (--no-hold). Default on.
    pub hold: Option<bool>,
    /// Capture on every clipboard change up to this many bytes (--eager-limit-mb, 0 off). Default 128 MiB.
    pub eager_limit: Option<u64>,
    /// Eager captures and image conversion on the efficiency cores (--no-pin). Default on.
    pub pin_background: Option<bool>,
}

pub use crate::clip::capture::ExcludedRoots;

#[derive(Parser)]
#[command(no_binary_name = true)]
struct RunArgs {
    #[arg(long, conflicts_with = "wireless")]
    wired: bool,
    #[arg(long)]
    wireless: bool,
    #[arg(long, value_name = "MS")]
    exit_after: Option<u64>,
    #[arg(long)]
    background: bool,
    #[arg(long, value_name = "DIR")]
    imaging_dir: Option<PathBuf>,
    #[arg(long)]
    no_hold: bool,
    #[arg(long, value_name = "MB")]
    eager_limit_mb: Option<u64>,
    #[arg(long)]
    no_pin: bool,
}

impl Options {
    /// Parses the flags of `clipboard run`.
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        let a = RunArgs::try_parse_from(args).map_err(|e| e.to_string())?;
        Ok(Options {
            mode: if a.wired {
                Mode::Wired
            } else if a.wireless {
                Mode::Wireless
            } else {
                Mode::Auto
            },
            exit_after: a.exit_after.map(Duration::from_millis),
            imaging_dir: a.imaging_dir,
            hold: a.no_hold.then_some(false),
            eager_limit: a.eager_limit_mb.map(|m| m.saturating_mul(1024 * 1024)),
            pin_background: a.no_pin.then_some(false),
            ..Default::default()
        })
    }

    pub fn instance(&self) -> String {
        self.instance_name.clone().unwrap_or_else(|| DEFAULT_INSTANCE.into())
    }
}

/// Runs the bridge until `ctx.stop` or `exit_after`: 0 clean, 1 failed, ALREADY_RUNNING if held elsewhere.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    let single = platform::SingleInstance::acquire(&opts.instance());
    if !single.is_first {
        ctx.err("Tetherly clipboard sync is already running.");
        return ALREADY_RUNNING;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("clipboard-rt").build() {
        Ok(rt) => rt,
        Err(e) => {
            ctx.err(&format!("could not start the runtime: {e}"));
            return 1;
        }
    };
    let ro = app::RunOptions {
        mode: match opts.mode {
            Mode::Auto => None,
            Mode::Wired => Some(BridgeMode::Wired),
            Mode::Wireless => Some(BridgeMode::Wireless),
        },
        exit_after: opts.exit_after,
        imaging_dir: opts.imaging_dir.clone(),
        data_dir: opts.data_dir.clone(),
        tuning: app::controller::Tuning {
            hold: opts.hold,
            eager_limit: opts.eager_limit,
            pin_background: opts.pin_background,
            latency: None,
        },
    };
    let log_ctx = ctx.clone();
    crate::clip::capture::set_excluded_roots(Some((opts.excluded_roots.clone(), Arc::new(move |l: &str| log_ctx.err(l)))));
    let c2 = ctx.clone();
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(app::run(ro, c2)))).unwrap_or_else(|_| {
        ctx.err("clipboard bridge panicked");
        1
    });
    rt.shutdown_timeout(Duration::from_secs(2));
    crate::clip::capture::set_excluded_roots(None);
    drop(single);
    code
}

/// Asks the instance holding the mutex to show itself.
pub fn signal_running_instance(instance_name: &str) {
    platform::SingleInstance::acquire(instance_name).signal_first_instance();
}

pub fn own_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    std::thread::spawn(f).join().map_err(|_| "panicked".to_string())
}

pub fn block<T: Send + 'static, F: std::future::Future<Output = T> + 'static>(f: impl FnOnce() -> F + Send + 'static) -> Result<T, String> {
    own_thread(move || tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string()).map(|rt| rt.block_on(f())))?
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub running: bool,
    pub mode: String,
    pub pc_name: String,
    pub pairing: String,
    pub port: i64,
    pub lan_interface: Option<String>,
    pub bind_address_is_loopback: bool,
    pub require_pairing_on_wired: bool,
    pub restore_all_formats: bool,
    pub restore_history_flags: bool,
    pub trace_sessions: bool,
    pub apple_support: String,
    #[serde(skip)]
    pub apple_summary: String,
    pub usb_devices: usize,
}

/// Mode, pairing state, settings and Apple device support (`clipboard status`).
pub fn status(data_dir: Option<PathBuf>, instance_name: Option<String>) -> Result<Status, String> {
    block(move || async move {
        let core = app::open_core(None, None, data_dir.as_deref());
        let s = core.settings();
        let pairing = match core.controller.state().pairing {
            PairingState::Unpaired => "unpaired",
            PairingState::Waiting => "waiting",
            PairingState::Paired => "paired",
        };
        let bind = app::controller::resolve_bind_address(&s, &platform::lan_interfaces());
        let apple = platform::check_apple().await;
        let running = !platform::SingleInstance::acquire(&instance_name.unwrap_or_else(|| DEFAULT_INSTANCE.into())).is_first;
        Status {
            running,
            mode: s.mode.wire_name().into(),
            pc_name: s.effective_pc_name(),
            pairing: pairing.into(),
            port: s.port,
            lan_interface: s.lan_interface.clone(),
            bind_address_is_loopback: bind.is_loopback(),
            require_pairing_on_wired: s.require_pairing_on_wired,
            restore_all_formats: s.restore_all_formats,
            restore_history_flags: s.restore_history_flags,
            trace_sessions: s.trace_sessions,
            apple_support: apple.short().into(),
            apple_summary: apple.summary().into(),
            usb_devices: apple.devices,
        }
    })
}

pub use crate::app::dump::{DumpOptions, DumpOutput};

/// `clipboard dump`: Ok(stdout) or Err(stderr; "clipboard busy" means exit 3).
pub fn dump(o: &DumpOptions) -> Result<String, String> {
    let d = app::dump::collect(o);
    if d.code == 0 { Ok(d.stdout) } else { Err(d.stderr.trim_end().to_string()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairAction {
    /// Show the current code, creating one when none exists.
    Show,
    /// New code; phones paired with the old one stop working (--rotate).
    Rotate,
    /// Delete the code and the paired state (--forget).
    Forget,
}

#[derive(Clone, Debug)]
pub struct PairInfo {
    pub url: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub paired: bool,
    /// The QR drawn with half blocks, as `clipboard pair` prints it.
    pub qr: String,
    /// True when no LAN interface is chosen, so wireless cannot reach this PC.
    pub host_is_loopback: bool,
}

/// `clipboard pair`. None after Forget.
pub fn pair(action: PairAction, data_dir: Option<PathBuf>) -> Result<Option<PairInfo>, String> {
    own_thread(move || {
        let core = app::open_core(None, None, data_dir.as_deref());
        match action {
            PairAction::Forget => {
                core.forget_device();
                return None;
            }
            PairAction::Rotate => {
                core.rotate_token();
            }
            PairAction::Show => {}
        }
        let p = core.build_pairing_url();
        let url = p.to_url();
        Some(PairInfo {
            qr: platform::qr_terminal(&url).unwrap_or_default(),
            paired: core.controller.state().pairing == PairingState::Paired,
            host_is_loopback: p.host.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback()),
            url,
            name: p.name,
            host: p.host,
            port: p.port,
        })
    })
}

/// `clipboard mode wired|wireless`: saves the mode (a running bridge switches at its next start).
pub fn set_mode(wired: bool, data_dir: Option<PathBuf>) -> Result<(), String> {
    block(move || async move {
        let core = app::open_core(None, None, data_dir.as_deref());
        core.set_mode(if wired { BridgeMode::Wired } else { BridgeMode::Wireless }).await;
    })
}

/// Fields of `clipboard config`; None leaves a setting as it is.
#[derive(Clone, Debug, Default)]
pub struct ConfigChange {
    pub port: Option<u16>,
    /// Some(None) binds wireless to 127.0.0.1 only (--no-lan-interface).
    pub lan_interface: Option<Option<String>>,
    pub pc_name: Option<String>,
    pub require_pairing_on_wired: Option<bool>,
    pub restore_all_formats: Option<bool>,
    pub restore_history_flags: Option<bool>,
    pub launch_at_login: Option<bool>,
    /// "error", "info" or "debug".
    pub log_level: Option<String>,
    pub trace_sessions: Option<bool>,
}

/// `clipboard config`. Writes settings.json (and the HKCU Run value for launch_at_login).
pub fn configure(c: ConfigChange, data_dir: Option<PathBuf>) -> Result<(), String> {
    block(move || async move {
        let core = app::open_core(None, None, data_dir.as_deref());
        let mut s = core.settings();
        if let Some(p) = c.port {
            s.port = p as i64;
        }
        if let Some(l) = c.lan_interface {
            s.lan_interface = l;
        }
        if let Some(n) = c.pc_name {
            s.pc_name = Some(n);
        }
        if let Some(v) = c.require_pairing_on_wired {
            s.require_pairing_on_wired = v;
        }
        if let Some(v) = c.restore_all_formats {
            s.restore_all_formats = v;
        }
        if let Some(v) = c.restore_history_flags {
            s.restore_history_flags = v;
        }
        if let Some(v) = c.launch_at_login {
            s.launch_at_login = v;
        }
        if let Some(v) = c.trace_sessions {
            s.trace_sessions = v;
        }
        if let Some(l) = c.log_level {
            s.log_level = match l.as_str() {
                "error" => settings::LogLevel::Error,
                "debug" => settings::LogLevel::Debug,
                _ => settings::LogLevel::Info,
            };
        }
        core.apply_settings(s).await;
    })
}

/// `clipboard interfaces`: (name, IPv4 address) of interfaces wireless can bind to.
pub fn interfaces() -> Vec<(String, String)> {
    platform::lan_interfaces().into_iter().map(|i| (i.name, i.address.to_string())).collect()
}

/// The firewall rule wireless mode needs (inbound TCP on the wireless port, private networks).
/// `setup::add_wireless_firewall_rule` adds it (elevated); nothing here prints a script.
pub fn wireless_firewall_rule() -> tetherly_windows::setup::firewall::Rule {
    crate::setup::wireless_firewall_rule()
}

/// (roaming, local) data folders for a data_dir override.
pub fn data_paths(data_dir: Option<&Path>) -> (PathBuf, PathBuf) {
    let p = app::paths_for(data_dir);
    (p.roaming_dir, p.local_dir)
}
