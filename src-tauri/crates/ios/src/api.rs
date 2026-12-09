//! In-process entry points for the Tetherly host.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use tetherly_windows::Ctx;

use crate::status::SERVICE;
use crate::{Config, Logger, resolve_config};

/// Exit code of `run` for bad options (the exe's argument error code).
pub const EXIT_BAD_OPTIONS: i32 = 2;
/// Exit code of `run` when a worker task panicked or the runtime could not start.
pub const EXIT_FAILURE: i32 = 1;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// `--usbmux HOST:PORT` for lockdown; `None` keeps AMDS. The app line rides the data link.
    pub usbmux: Option<String>,
    /// Do not append to `%LOCALAPPDATA%\StatusMirror\log.txt` (the exe always does). No CLI flag.
    pub no_log_file: bool,
}

/// The watch-mode command line: `[--usbmux HOST:PORT] [watch]`.
#[derive(Parser)]
#[command(name = "device-status")]
struct WatchCli {
    #[arg(long, value_name = "HOST:PORT", value_parser = crate::usbmux::check_addr)]
    usbmux: Option<String>,
    #[arg(value_parser = ["watch"])]
    cmd: Option<String>,
}

impl Options {
    /// Parses the exe's watch-mode arguments (without the program name).
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        let cli = WatchCli::try_parse_from(std::iter::once("device-status".to_owned()).chain(args.iter().cloned()))
            .map_err(|e| e.to_string().trim_end().to_owned())?;
        Ok(Options {
            usbmux: cli.usbmux,
            ..Default::default()
        })
    }

    pub fn config(&self) -> Result<Config, String> {
        resolve_config(self.usbmux.as_deref())
    }

    fn logger(&self) -> Logger {
        if self.no_log_file {
            Logger::default()
        } else {
            crate::log::app_data()
        }
    }
}

/// `ready` detail, as printed after `ready` by the exe.
pub fn ready_detail(cfg: &Config) -> String {
    format!(
        "lockdown={} service={SERVICE}",
        cfg.lockdown_mux
    )
}

pub fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the async runtime ({e})"))
}

/// `device-status watch` in process. Blocks until `ctx.stop`; returns 0, 2 (bad options) or 1.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    let cfg = match opts.config() {
        Ok(c) => c,
        Err(e) => {
            ctx.err(&format!("error: {e}"));
            return EXIT_BAD_OPTIONS;
        }
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => {
            ctx.err(&format!("error: {e}"));
            return EXIT_FAILURE;
        }
    };
    let sink_ctx = ctx.clone();
    let log = opts.logger().with_sink(Arc::new(move |l: &str| sink_ctx.err(l)));
    ctx.ready(&ready_detail(&cfg));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let tx = Mutex::new(Some(tx));
    ctx.stop.on_stop(move || {
        if let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
    });
    let stop = async {
        let _ = rx.await;
    };
    let r = rt.block_on(crate::watch(
        cfg,
        log,
        |s| {
            ctx.event("status", &s.to_line());
            true
        },
        stop,
    ));
    // Dropping the runtime drops anything left.
    drop(rt);
    match r {
        Ok(()) => 0,
        Err(e) => {
            ctx.err(&format!("error: {e}"));
            EXIT_FAILURE
        }
    }
}

/// `device-status once`: the snapshot line, or `Err` with a hint and the last log line.
pub fn once(opts: Options, timeout: Duration) -> Result<String, String> {
    let cfg = opts.config()?;
    let last: Arc<Mutex<Option<String>>> = Arc::default();
    let l2 = last.clone();
    let log = opts.logger().with_sink(Arc::new(move |l: &str| {
        *l2.lock().unwrap_or_else(|e| e.into_inner()) = Some(l.to_owned());
    }));
    let rt = runtime()?;
    let (snap, _) = rt.block_on(crate::once(cfg, log, timeout, std::future::pending()));
    drop(rt);
    if snap.connected || snap.percent.is_some() {
        return Ok(snap.to_line());
    }
    let mut msg = NO_STATUS_HINT.to_owned();
    if let Some(l) = last.lock().unwrap_or_else(|e| e.into_inner()).as_deref() {
        msg.push_str(&format!(" Last log: {l}"));
    }
    Err(msg)
}

pub const NO_STATUS_HINT: &str =
    "No status from the phone. Check that it is connected to Tetherly and that the Status feature is on.";
