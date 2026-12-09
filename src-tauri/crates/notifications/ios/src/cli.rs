//! Command-line flags. No subcommands; `--unpair` is the only action-and-exit flag.
//! Field doc comments are the `--help` text.

use clap::Parser;
use std::path::PathBuf;

/// Mirror iPhone notifications to Windows over Bluetooth LE (ANCS).
///
/// Running the binary is the entire interface: launch checks that Bluetooth is
/// on (it never switches it on itself), brings up the BLE peripheral, connects to a bonded iPhone (or
/// prints steps to pair one), then streams every notification to the console and
/// as native Windows toasts. Ctrl+C tears the peripheral down and exits.
#[derive(Parser, Debug, Clone)]
#[command(name = "ancs-bridge", version, about, long_about = None)]
pub struct Cli {
    /// Emit NDJSON on stdout instead of human-readable log lines.
    #[arg(long)]
    pub json: bool,

    /// Show pre-existing notifications (popup-suppressed) instead of only
    /// logging them.
    #[arg(long)]
    pub replay: bool,

    /// Update Modified notifications silently instead of re-popping them.
    /// By default a Modified event (e.g. a new message in the same thread) pops
    /// on top like a fresh notification.
    #[arg(long = "quiet-modify")]
    pub quiet_modify: bool,

    /// Toast dismissal (X or swipe) sends the negative action to the phone.
    /// IncomingCall is always exempt from this.
    #[arg(long = "dismiss-negative")]
    pub dismiss_negative: bool,

    /// Let Silent-flagged notifications pop instead of posting quietly.
    #[arg(long = "show-silent")]
    pub show_silent: bool,

    /// Only show notifications from these bundle ids (repeatable). If any
    /// allow-app is given, it wins over deny-app.
    #[arg(long = "allow-app", value_name = "BUNDLE_ID")]
    pub allow_app: Vec<String>,

    /// Suppress notifications from these bundle ids (repeatable).
    #[arg(long = "deny-app", value_name = "BUNDLE_ID")]
    pub deny_app: Vec<String>,

    /// Only show these categories (repeatable). Allow-list wins if both given.
    #[arg(long = "allow-category", value_name = "NAME")]
    pub allow_category: Vec<String>,

    /// Suppress these categories (repeatable).
    #[arg(long = "deny-category", value_name = "NAME")]
    pub deny_category: Vec<String>,

    /// Requested ANCS max length for Title (over-the-air; printing is unbounded).
    #[arg(long = "max-title-len", value_name = "BYTES")]
    pub max_title_len: Option<u16>,

    /// Requested ANCS max length for Subtitle.
    #[arg(long = "max-subtitle-len", value_name = "BYTES")]
    pub max_subtitle_len: Option<u16>,

    /// Requested ANCS max length for Message.
    #[arg(long = "max-message-len", value_name = "BYTES")]
    pub max_message_len: Option<u16>,

    /// Replace title/subtitle/message in the log with byte lengths (toasts
    /// unaffected).
    #[arg(long)]
    pub redact: bool,

    /// Config file location (defaults to %APPDATA%\ancs-bridge\config.toml).
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Path to a JSON map of app bundle-id → PNG icon file, shown as the toast
    /// app-logo (default: app-icons.json in the working directory).
    #[arg(long = "icon-map", value_name = "PATH")]
    pub icon_map: Option<PathBuf>,

    /// Do not fetch missing app icons from the iTunes lookup API (by default a
    /// bundle id not in the icon map is looked up and cached).
    #[arg(long = "no-icon-fetch")]
    pub no_icon_fetch: bool,

    /// Round the toast header icon's corners by this percent of its shorter side
    /// (0 = square, default 18, 50 = full circle).
    #[arg(long = "icon-corner-percent", value_name = "PCT")]
    pub icon_corner_percent: Option<u8>,

    /// Group toasts in Action Center by source app (bundle id) instead of one
    /// shared group.
    #[arg(long = "group-by-app")]
    pub group_by_app: bool,

    /// Disable the Apple Media Service bridge (now-playing in the Windows media
    /// flyout). ANCS notifications are unaffected.
    #[arg(long = "no-media")]
    pub no_media: bool,

    /// Do not show notification toasts. ANCS stays subscribed (it carries the
    /// link AMS rides on) and notifications are still logged.
    #[arg(long = "no-notifications")]
    pub no_notifications: bool,

    /// Run under a supervisor: print `ready` on stdout once the peripheral is
    /// up, stop on Ctrl+C, Ctrl+Break or stdin close, and read the pairing
    /// confirmation from stdin lines.
    #[arg(long)]
    pub headless: bool,

    /// Do not seek when the flyout timeline is dragged (by default the phone
    /// is driven there with measured Skip commands; AMS has no direct seek).
    #[arg(long = "no-seek")]
    pub no_seek: bool,

    /// When to request fast (ThroughputOptimized) BLE connection parameters:
    /// always (default, held for the whole connection) | playing (only while
    /// media plays, released 30 s after it stops; saves phone battery) | off.
    #[arg(long = "conn-params", value_name = "MODE")]
    pub conn_params: Option<String>,

    /// How long the first toast from a new app waits for its icon download,
    /// in ms (default 5000; 0 shows it at once with a letter tile).
    #[arg(long = "icon-wait-ms", value_name = "MS")]
    pub icon_wait_ms: Option<u32>,

    /// Who shows notifications: toast (Windows toasts, default) | overlay (our
    /// own instant popup in the same corner; history still goes to the
    /// notification center).
    #[arg(long, value_name = "KIND")]
    pub presenter: Option<String>,

    /// How long an overlay popup stays, in ms (default 5000).
    #[arg(long = "overlay-timeout-ms", value_name = "MS")]
    pub overlay_timeout_ms: Option<u32>,

    /// Let the overlay show over fullscreen apps and presentations (by default
    /// a Windows toast is used then, which follows the system's rules).
    #[arg(long = "overlay-over-fullscreen")]
    pub overlay_over_fullscreen: bool,

    /// Overlay popups ignore the mouse (they only time out).
    #[arg(long = "overlay-click-through")]
    pub overlay_click_through: bool,

    /// Do not remember app names between runs (each session then asks the
    /// phone for an app's name before its first toast).
    #[arg(long = "no-app-name-cache")]
    pub no_app_name_cache: bool,

    /// Leave the bridge's threads at normal priority with power throttling
    /// allowed.
    #[arg(long = "no-thread-tuning")]
    pub no_thread_tuning: bool,

    /// Print AMS latency histograms (p50/p90/p99/max) on exit.
    #[arg(long = "latency-report")]
    pub latency_report: bool,

    /// Record raw AMS notifications (hex + monotonic timestamp) to this file.
    #[arg(long = "ams-record", value_name = "PATH")]
    pub ams_record: Option<PathBuf>,

    /// Benchmark: once media is ready, run N TogglePlayPause echo round trips,
    /// print the histogram, then exit.
    #[arg(long = "ams-bench", value_name = "N")]
    pub ams_bench: Option<u32>,

    /// Remove the Windows-side bond for the paired iPhone, then exit.
    #[arg(long)]
    pub unpair: bool,

    /// Increase verbosity: -v = debug, -vv = trace (trace includes raw GATT hex).
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    pub verbose: u8,
}

impl Cli {
    pub fn log_level(&self) -> &'static str {
        match self.verbose {
            // libraries (HTTP, TLS) stay at info so -v is readable; the old ancs_bridge target is
            // now these crates (`bluetooth` for the link, its shared COM, device and link code)
            0 => "info",
            1 => "info,bluetooth=debug,notifications_ios=debug,notifications_windows=debug,media_ios=debug,media_windows=debug",
            _ => "info,bluetooth=trace,notifications_ios=trace,notifications_windows=trace,media_ios=trace,media_windows=trace",
        }
    }
}
