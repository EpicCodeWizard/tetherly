//! The CLI grammar, shared by the standalone exe and `api::*::from_args`.

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "files-windows", about = "TetherFS: the iPhone's files as a Windows drive letter")]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Cmd,
}

/// How the drive moves file data. Defaults are the best cells measured on the cable.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct IoArgs {
    /// Read-ahead request size in KB (default 1024).
    #[arg(long = "read-kb")]
    pub read_kb: Option<u32>,
    /// Read-ahead requests in flight per open file (default 6).
    #[arg(long = "read-depth")]
    pub read_depth: Option<u32>,
    /// Write request size in KB (default 256).
    #[arg(long = "write-kb")]
    pub write_kb: Option<u32>,
    /// Write requests in flight per open file (default 6).
    #[arg(long = "write-depth")]
    pub write_depth: Option<u32>,
    /// First request of a read that misses, in KB (default 128).
    #[arg(long = "first-read-kb")]
    pub first_read_kb: Option<u32>,
    /// Do not let Windows cache file data (metadata is cached for 10 s, as before).
    #[arg(long = "no-kernel-cache")]
    pub no_kernel_cache: bool,
    /// With the kernel cache: keep cached data after the last handle closes.
    #[arg(long = "keep-cache")]
    pub keep_cache: bool,
    /// Connections for the drive's own reads and writes (default: the deeper
    /// pipeline plus one for browsing).
    #[arg(long)]
    pub lanes: Option<usize>,
    /// While a camera, microphone or mirror audio stream is live on the cable: large
    /// requests that move data at once (default 2, 0 = no limit).
    #[arg(long = "paced-lanes")]
    pub paced_lanes: Option<u32>,
    /// With the kernel cache, let Windows cache writes too (they then reach the
    /// phone when Windows writes them back or at the last close).
    #[arg(long = "cached-writes")]
    pub cached_writes: bool,
    /// Keep a partial write buffer until it fills, a flush or the close (default:
    /// sent after 1 s without writes).
    #[arg(long = "no-idle-flush")]
    pub no_idle_flush: bool,
    /// Do not ask the phone to push changes; folders refresh every 10 s.
    #[arg(long = "no-phone-watch")]
    pub no_phone_watch: bool,
    /// Leave the crawl and refresh threads at Windows' default priority and CPUs.
    #[arg(long = "no-background-cpus")]
    pub no_background_cpus: bool,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Mount the phone (or a local folder) as a drive letter. Runs until Ctrl+C,
    /// stdin closes, or `unmount`.
    Mount {
        #[arg(long)]
        usb: bool,
        #[arg(long)]
        local: Option<String>,
        #[arg(long)]
        letter: String,
        /// Fallback label and cache folder name (default Tether).
        #[arg(long)]
        name: Option<String>,
        /// Wait (up to 4 s) for the root and top folders before mounting. Off by
        /// default: the drive mounts at once and they load right after.
        #[arg(long)]
        preload: bool,
        /// The old name of the default (kept so existing command lines work).
        #[arg(long = "no-preload")]
        no_preload: bool,
        #[command(flatten)]
        io: IoArgs,
        /// Test hook: a fake TetherFS server on 127.0.0.1:<port> instead of the phone.
        #[arg(long = "loopback-port")]
        loopback_port: Option<u16>,
    },
    /// Ask a running mount to unmount.
    Unmount {
        #[arg(long)]
        letter: String,
    },
    /// Raw link speed against the app's bench paths.
    Bench {
        #[arg(long, default_value_t = 128)]
        mb: u64,
        #[arg(long = "read-path", default_value = "/.tether-bench/zero")]
        read_path: String,
    },
    /// Device name and storage from the app.
    Devinfo,
    /// List a folder straight from the phone.
    Ls {
        #[arg(long, default_value = "/")]
        path: String,
    },
    /// Create and write a small text file on the phone (this changes the phone).
    Write {
        #[arg(long)]
        path: String,
        #[arg(long, default_value = "")]
        text: String,
    },
    /// Remove a leftover cfapi sync root.
    Unregister {
        #[arg(long)]
        name: String,
    },
    /// Removed with the cfapi provider; use mount.
    Mirror {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// Guided test with the real iPhone: preflight, then numbered steps with PASS, FAIL or SKIP.
    PhoneTest {
        /// Run only this step.
        #[arg(long)]
        step: Option<u32>,
        /// Start at this step.
        #[arg(long)]
        from: Option<u32>,
        /// Run only the steps that verify themselves; skip anything that asks.
        #[arg(long = "non-interactive")]
        non_interactive: bool,
        /// Machine readable progress lines on stdout.
        #[arg(long)]
        json: bool,
        /// Only the preflight checks (Check setup uses this).
        #[arg(long = "preflight-only")]
        preflight_only: bool,
        /// With --preflight-only: only the install checks, without contacting the phone.
        #[arg(long = "install-only")]
        install_only: bool,
        /// Accept the steps that ask first (mount, Wi-Fi).
        #[arg(long)]
        yes: bool,
        #[arg(long, default_value = "")]
        udid: String,
        #[arg(long, default_value = "P")]
        letter: String,
        /// Cache name used by mount.
        #[arg(long, default_value = "Tether")]
        name: String,
        /// A writable folder on the phone for the write and copy steps.
        #[arg(long)]
        scratch: Option<String>,
        /// Test hook: a fake TetherFS server on 127.0.0.1:<port> instead of usbmux.
        #[arg(long = "loopback-port")]
        loopback_port: Option<u16>,
        /// Folder for the JSON report
        #[arg(long = "report-dir")]
        report_dir: Option<String>,
    },
    /// Wireless speed test server (the app's "Wireless speed test").
    Netbench {
        /// selftest (loopback only) or upnp-check
        mode: Option<String>,
        #[arg(long = "mobile-hotspot")]
        mobile_hotspot: bool,
    },
}

