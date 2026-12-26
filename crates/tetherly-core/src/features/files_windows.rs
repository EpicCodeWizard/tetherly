//! File drive. I/O from this process on its own WinFsp volume can deadlock it, hence `mounted_roots`.

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use files_windows::api::{self, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct FilesWindows;

/// A copy broke off because the phone stopped answering: say what usually fixes it. At most one
/// a minute, since every request under way fails at once.
fn transfer_lost() {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
        return;
    }
    *last = Some(std::time::Instant::now());
    #[cfg(windows)]
    // best effort: the copy has already failed in Explorer either way
    let _ = notifications_windows::show_notice(
        "files-transfer-lost",
        i18n::t("files.transferLost.title"),
        i18n::t("files.transferLost.body"),
    );
}

fn mount(opts: Options, ctx: Ctx) -> i32 {
    api::on_transfer_lost(transfer_lost);
    let root = PathBuf::from(format!("{}:\\", opts.letter.to_ascii_uppercase()));
    let roots = super::mounted_roots();
    roots
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .push(root.clone());
    let code = api::run(opts, ctx);
    let mut r = roots.write().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = r.iter().position(|p| *p == root) {
        r.remove(i);
    }
    code
}

impl Feature for FilesWindows {
    fn spec(&self) -> Spec {
        Spec::new("files-windows", i18n::t("settings.featureGroup.clipboardFiles"), Kind::Toggle)
            .variant("files", i18n::t("settings.feature.files.label"), i18n::t("settings.feature.files.note"))
            .stop_timeout(Duration::from_secs(8))
            .setup_actions()
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        match Options::from_args(&super::args(&[
            "--usb",
            "--letter",
            "P",
            "--name",
            "iPhone-Sim",
        ])) {
            Ok(o) => mount(o, ctx),
            Err(e) => {
                ctx.err(&e);
                2
            }
        }
    }

    /// `--tool files-windows mount <flags>`: internal, started only by the phone tester
    /// (`tetherly_tests::files::phonetest`) for its child mount, because this process must
    /// not serve a volume it then reads. Not user-facing; output is the pipe to the tester.
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        match verb.as_str() {
            "mount" => Some(files_windows::child::mount_main(rest, ctx)),
            // elevated by the window's Set up / Uninstall
            "setup" | "uninstall" => {
                let f = if verb == "setup" { files_windows::setup::install } else { files_windows::setup::uninstall };
                let sink = Box::new(move |l: &str| ctx.out(l));
                Some(tetherly_windows::setup::run_tool("files-windows", verb, rest, Some(sink), f))
            }
            _ => None,
        }
    }
}
