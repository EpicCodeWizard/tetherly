//! Tetherly's app logic, shared by every UI shell. A shell implements
//! [`ui::Shell`], calls [`app::boot`] then [`app::start`], and maps its commands onto the plain
//! functions in the modules here, under the same names.

#[cfg(not(windows))]
compile_error!("Tetherly targets Windows only");

pub mod api;
pub mod app;
pub mod assistive;
pub mod avsettings;
pub mod boottrace;
pub mod btpair;
pub mod btsession;
pub mod compat;
pub mod winstate;
pub mod feature;
pub mod features;
pub mod host;
pub mod host_settings;
pub mod instance;
pub mod latency;
pub mod connectivity;
pub mod datalinkcmds;
pub mod elevhelper;
pub mod featuregate;
pub mod linkprobe_tool;
pub mod linkprofiles;
pub mod sideloadcmds;
pub mod setup_batch;
pub mod pipe;
pub mod rt;
pub mod tuning;
pub mod telurl;
#[cfg(windows)]
pub mod traymenu_win;
pub mod phonelink;
pub mod ui;
pub mod uiwin;
pub mod mirrorwin;
pub mod phonewin;
pub mod pairflow;
pub mod speakerpolicy;
pub mod win;
pub mod wired;

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use app::{AppFlags, BatchItem, parse_app_flags};
pub use ui::App;

/// `--tool <feature> <args>`: an elevated setup step, or the files tester's child mount.
pub const TOOL_ARG: &str = "--tool";
/// `--tool-log <file>` before `--tool`: where the step writes its lines (the elevated steps).
pub const TOOL_LOG_ARG: &str = "--tool-log";

/// A tool step's lines, for the window that started it elevated.
struct FileHost(Mutex<Option<File>>);

impl FileHost {
    fn line(&self, text: &str) {
        let mut f = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = f.as_mut() {
            let _ = writeln!(f, "{text}");
        }
    }
}

impl tetherly_windows::Host for FileHost {
    fn log(&self, _stream: tetherly_windows::Stream, line: &str) {
        self.line(line);
    }

    fn ready(&self, _detail: &str) {}
}

/// Runs `--tool <feature> <args>` and returns its exit code; None when the app should start.
/// No console: the lines go to `--tool-log`, or to inherited std handles (the child mount's pipe).
pub fn tool_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let at = args.iter().position(|a| a == TOOL_ARG)?;
    // the session's elevated helper: nothing else set up in this process (see `elevhelper`)
    if at == 0 && args.get(1).map(String::as_str) == Some(elevhelper::VERB) {
        return Some(elevhelper::server::run(&args[2..]));
    }
    win::install_crash_handler();
    linkprobe::ensure_crypto();
    win::pin_com_mta();
    // phone calls setup changes only the paired iPhone's devices, never AirPods or another phone
    #[cfg(windows)]
    phone_windows::sink::set_phone_addresses(|| uiwin::known_phone().classic);
    let log = args[..at]
        .windows(2)
        .find(|w| w[0] == TOOL_LOG_ARG)
        .map(|w| PathBuf::from(&w[1]));
    let host: Arc<dyn tetherly_windows::Host> = match log {
        Some(p) => Arc::new(FileHost(Mutex::new(File::create(p).ok()))),
        None => Arc::new(tetherly_windows::StdioHost),
    };
    let Some((id, rest)) = args[at + 1..].split_first() else {
        return Some(2);
    };
    // developer and CI verbs of the sideload crate (make-ipa, stamp, hash, check)
    if id == "sideload" {
        return Some(sideload::tool::run(rest));
    }
    // developer tool of the link probe (create-profile, list-profiles, firewall-setup, firewall-remove)
    if id == "linkprobe" {
        return Some(linkprobe_tool::run(rest));
    }
    // the installers' uninstall: every feature's drivers, devices and rules go
    if id == setup_batch::UNINSTALL_VERB {
        return Some(setup_batch::run_uninstall(host));
    }
    // every one-time admin step under one prompt (startup and the Set up buttons)
    if id == setup_batch::VERB {
        return Some(setup_batch::run_tool(rest, host));
    }
    let Some(feature) = features::registry().into_iter().find(|f| f.spec().id == id) else {
        return Some(2);
    };
    // the data link here is the running app's (over its pipe), else this process's own
    datalink::share::child();
    let (ctx, _ctl) = tetherly_windows::Ctx::new(host.clone());
    let code = feature.tool(rest, ctx);
    if code.is_none() {
        host.log(
            tetherly_windows::Stream::Err,
            &format!("{id} has no such step: {}", rest.join(" ")),
        );
    }
    Some(code.unwrap_or(2))
}
