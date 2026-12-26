//! In-process API: the drive's commands as typed calls a host makes on its own threads. The phone tester, preflight and the wireless speed test
//! are in `tetherly_tests::files`; the tester's child mount is `child::mount_main`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use clap::Parser;
use tetherly_windows::Ctx;

pub use crate::app::{BenchRow, DevInfo};
pub use crate::backend::{DeviceInfo, Entry};
pub use crate::volume::IoShape;
pub use files_ios::on_transfer_lost;
use crate::app::{self, MountArgs, Source};
use crate::cli::{Cli, Cmd};
use crate::{folders, log, logf};

/// Where the drive's files come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    /// The phone through the data link, whichever of cable, Wi-Fi or Bluetooth it runs on (`--usb`).
    #[default]
    Usb,
    /// A local folder mirrored as the drive, no phone (`--local <folder>`).
    Local(String),
    /// A TetherFS server on 127.0.0.1:<port> (the loopback fake phone; tests only).
    Loopback(u16),
}

/// Everything `files-windows mount` takes.
#[derive(Clone, Debug)]
pub struct Options {
    pub transport: Transport,
    /// Drive letter (`--letter`), default P.
    pub letter: char,
    /// Fallback label and cache folder name (`--name`), default "Tether".
    pub name: Option<String>,
    /// Wait up to 4 s for the root and top folders before mounting (`--preload`).
    pub preload: bool,
    /// Request sizes, depths and caching.
    pub io: IoShape,
    /// Connections for the drive's reads and writes (`--lanes`); 0 = deeper pipeline + 1.
    pub lanes: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            transport: Transport::Usb,
            letter: 'P',
            name: None,
            preload: false,
            io: IoShape::default(),
            lanes: 0,
        }
    }
}

impl Options {
    /// Parses the `mount` arguments (without the `mount` word itself).
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        let argv = ["files-windows".to_string(), "mount".to_string()].into_iter().chain(args.iter().cloned());
        let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
        let Cmd::Mount { usb, local, letter, name, preload, no_preload: _, io, loopback_port } = cli.cmd else {
            return Err("not a mount command".into());
        };
        let letter = letter.chars().next().filter(char::is_ascii_alphabetic).ok_or("--letter needs a drive letter")?;
        let transport = match (loopback_port, usb, local) {
            (Some(p), _, _) => Transport::Loopback(p),
            (None, _, Some(dir)) => Transport::Local(dir),
            (None, true, None) => Transport::Usb,
            (None, false, None) => {
                return Err("usage: files-windows mount (--usb | --local <folder>) --letter <X> [--name <fallback>] [--preload]".into());
            }
        };
        let mut shape = IoShape::default();
        if let Some(k) = io.read_kb {
            shape.read_block = k.saturating_mul(1024);
        }
        if let Some(d) = io.read_depth {
            shape.read_depth = d;
        }
        if let Some(k) = io.write_kb {
            shape.write_block = k.saturating_mul(1024);
        }
        if let Some(d) = io.write_depth {
            shape.write_depth = d;
        }
        if let Some(k) = io.first_read_kb {
            shape.first_read = k.saturating_mul(1024);
        }
        shape.kernel_cache = !io.no_kernel_cache;
        shape.flush_purge_on_cleanup = !io.keep_cache;
        if let Some(n) = io.paced_lanes {
            shape.paced_lanes = n;
        }
        shape.cached_writes = io.cached_writes;
        shape.idle_write_flush = !io.no_idle_flush;
        shape.phone_watch = !io.no_phone_watch;
        shape.background_cpus = !io.no_background_cpus;
        Ok(Options {
            transport,
            letter: letter.to_ascii_uppercase(),
            name,
            preload,
            io: shape,
            lanes: io.lanes.unwrap_or(0),
        })
    }
}

/// Mounts and serves until `ctx.stop` or `unmount`. Returns 0 clean, 1 failure, 2 bad options.
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    if !opts.letter.is_ascii_alphabetic() {
        ctx.err("--letter needs a drive letter");
        return 2;
    }
    let c2 = ctx.clone();
    let sink = log::set_sink(Arc::new(move |l: &str| c2.err(l)));
    folders::ensure_directory(&folders::log_dir());
    // tests keep their lines out of the user's tetherfs.log
    match std::env::var("TETHERFS_LOG_FILE") {
        Ok(p) if !p.is_empty() => log::set_log_file(&p),
        _ => log::set_log_file(&format!("{}\\tetherfs.log", folders::log_dir())),
    }
    logf!("start: pid {}, mount", std::process::id());
    let source = match opts.transport {
        Transport::Usb => Source::Phone,
        Transport::Local(d) => Source::Local(d),
        Transport::Loopback(p) => Source::Loopback(p),
    };
    let args = MountArgs {
        source,
        letter: opts.letter.to_ascii_uppercase(),
        name: opts.name,
        no_preload: !opts.preload,
        io: opts.io,
        lanes: opts.lanes,
    };
    let rc = match catch_unwind(AssertUnwindSafe(|| app::run_mount(args, &ctx))) {
        Ok(rc) => rc,
        Err(_) => {
            logf!("CRASH: a panic ended the mount");
            1
        }
    };
    logf!("exit: rc {rc}");
    log::clear_sink(sink);
    rc
}

/// Asks a running mount of `letter` (in any process) to unmount.
pub fn unmount(letter: char) -> Result<String, String> {
    app::unmount(letter.to_ascii_uppercase())
}

/// The app's view of the phone. Always Ok; the field carries its own error.
pub fn devinfo() -> Result<DevInfo, String> {
    Ok(app::devinfo())
}

/// Lists a folder straight from the phone, bypassing any mounted drive.
pub fn ls(path: &str) -> Result<Vec<Entry>, String> {
    app::ls(path)
}

/// Creates and writes a small text file on the phone (this changes the phone).
pub fn write(path: &str, text: &str) -> Result<u64, String> {
    app::write(path, text)
}

/// Raw link speed (`files-windows bench`); `on_line` gets each line the exe printed.
pub fn bench(mb: u64, read_path: &str, on_line: &mut dyn FnMut(&str)) -> Result<Vec<BenchRow>, String> {
    app::bench(mb, read_path, on_line)
}

/// Removes a leftover cfapi sync root of the old design for this name.
pub fn unregister(name: &str) -> Result<String, String> {
    app::unregister(name)
}
