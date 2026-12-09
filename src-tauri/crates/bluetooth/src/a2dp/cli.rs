//! Option parsing for the speaker's `api` (the `listen` and `connect` argument forms).

use crate::a2dp::api;
use clap::{ArgAction, Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

/// A minimal A2DP audio sink for Windows (Bluetooth Classic).
#[derive(Parser, Debug)]
#[command(name = "bluesink", version, about, long_about = None, arg_required_else_help = true)]
struct Cli {
    #[command(flatten)]
    global: GlobalOpts,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug, Clone)]
#[allow(dead_code)] // every flag is still accepted; only json and timeout are read
struct GlobalOpts {
    /// Machine-readable output (NDJSON for streaming commands).
    #[arg(long, global = true)]
    json: bool,
    /// Log level: error|warn|info|debug|trace.
    #[arg(long, global = true, default_value = "info")]
    log_level: String,
    /// Also write logs to this file.
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
    /// Per-operation timeout, seconds (OS-enforced for stream open).
    #[arg(long, global = true, default_value_t = 20)]
    timeout: u64,
    /// Decrease verbosity (errors only).
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Increase verbosity (-v debug, -vv trace).
    #[arg(short, long, global = true, action = ArgAction::Count)]
    verbose: u8,
}

#[derive(Subcommand, Debug)]
#[allow(dead_code)] // only listen and connect are parsed
enum Command {
    /// List A2DP-source-capable Bluetooth devices known to Windows.
    Devices {
        /// Also list all Classic Bluetooth devices (pairing candidates).
        #[arg(long)]
        all: bool,
        /// Stream add/remove/update events until Ctrl-C.
        #[arg(long)]
        watch: bool,
    },
    /// Pair with a device (by address, name:<substr>, or id:<deviceid>).
    Pair {
        selector: String,
        /// Seconds to scan for the device if not already known.
        #[arg(long, default_value_t = 15)]
        scan_secs: u64,
        /// Auto-accept confirmation ceremonies (required for non-interactive use).
        #[arg(long)]
        yes: bool,
        /// PIN to provide for ProvidePin ceremonies.
        #[arg(long)]
        pin: Option<String>,
        /// Always prompt for ConfirmOnly instead of auto-accepting.
        #[arg(long)]
        no_auto_confirm: bool,
    },
    /// Remove pairing.
    Unpair { selector: String },
    /// Enable sink for one or more devices and wait for them to connect.
    Listen {
        /// Devices to listen for (default: all paired A2DP devices).
        selectors: Vec<String>,
        /// Disable auto-reconnect of a dropped stream.
        #[arg(long)]
        no_reconnect: bool,
        /// Print `ready` on stdout once up; also stop when stdin closes.
        #[arg(long)]
        headless: bool,
    },
    /// Enable sink AND actively open the stream from a device.
    Connect {
        selector: String,
        /// Retry a failed open this many times.
        #[arg(long, default_value_t = 0)]
        retry: u32,
        /// Delay between retries, seconds.
        #[arg(long, default_value_t = 2)]
        retry_delay: u64,
        /// Exit right after a successful open (closes the sink; testing only).
        #[arg(long)]
        no_stay: bool,
        /// Disable auto-reconnect of a dropped stream.
        #[arg(long)]
        no_reconnect: bool,
        /// Print `ready` on stdout once up; also stop when stdin closes.
        #[arg(long)]
        headless: bool,
    },
    /// Close an open connection owned by this process.
    Disconnect { selector: String },
    /// Show radio + connection state.
    Status,
    /// Show the Bluetooth radio state (switching it is the user's call, in Windows settings).
    Radio {
        /// Refused: Bluetooth is never switched on or off from here.
        state: Option<String>,
    },
    /// Environment self-check (OS build, radio, API availability).
    Doctor,
}

enum LongLived {
    Listen(api::Options),
    Connect(api::ConnectOptions),
}

fn listen_or_connect(cli: &Cli) -> LongLived {
    let g = &cli.global;
    let timeout = Some(Duration::from_secs(g.timeout));
    match &cli.command {
        Command::Connect {
            selector,
            retry,
            retry_delay,
            no_stay,
            no_reconnect,
            ..
        } => LongLived::Connect(api::ConnectOptions {
            selector: selector.clone(),
            retry: *retry,
            retry_delay: Duration::from_secs(*retry_delay),
            no_stay: *no_stay,
            auto_reconnect: !no_reconnect,
            json: g.json,
            open_timeout: timeout,
            require_radio: true,
        }),
        Command::Listen {
            selectors,
            no_reconnect,
            ..
        } => LongLived::Listen(api::Options {
            selectors: selectors.clone(),
            auto_reconnect: !no_reconnect,
            json: g.json,
            open_timeout: timeout,
            require_radio: true,
            // the exe's listen only waits, on every paired device
            pc_opens: false,
            one_phone: false,
            phone: None,
        }),
        _ => unreachable!("only listen and connect are long-lived"),
    }
}

fn parse_sub(sub: &str, args: &[String]) -> std::result::Result<LongLived, String> {
    let argv = ["bluesink", sub]
        .into_iter()
        .map(String::from)
        .chain(args.iter().cloned());
    let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
    Ok(listen_or_connect(&cli))
}

pub(crate) fn listen_options(args: &[String]) -> std::result::Result<api::Options, String> {
    match parse_sub("listen", args)? {
        LongLived::Listen(o) => Ok(o),
        LongLived::Connect(_) => Err("not a listen command".into()),
    }
}

pub(crate) fn connect_options(args: &[String]) -> std::result::Result<api::ConnectOptions, String> {
    match parse_sub("connect", args)? {
        LongLived::Connect(o) => Ok(o),
        LongLived::Listen(_) => Err("not a connect command".into()),
    }
}
