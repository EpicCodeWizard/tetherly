use std::sync::mpsc::Receiver;

use remote_control_windows::api::{self, Command, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec, typed_commands};

pub struct RemoteControl;

fn parse(c: &CommandCall) -> Result<Command, String> {
    match c.id.as_str() {
        "start" => Ok(Command::StartForwarding),
        "stop" => Ok(Command::StopForwarding),
        "toggle" => Ok(Command::Toggle),
        other => Err(format!("unknown command {other}")),
    }
}

impl Feature for RemoteControl {
    fn spec(&self) -> Spec {
        Spec::new("remote-control", "Phone", Kind::Toggle)
            .realtime()
            .variant("remote-control", "Remote control", "")
            .command("start", "Start forwarding", None)
            .command("stop", "Stop forwarding", None)
            .command("toggle", "Toggle forwarding", None)
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        match Options::from_args(&super::args(&["--headless", "--auto-start"])) {
            Ok(o) => {
                let rx = typed_commands("remote-control", commands, ctx.clone(), parse);
                api::run_with(o, ctx, rx)
            }
            Err(e) => {
                ctx.err(&e);
                2
            }
        }
    }
}

/// Runs `f` on its own current-thread runtime: the tunnel's tasks are not `Send`-checked for
/// Tauri's pool, and a probe is one short burst.
async fn on_own_runtime<T: Send + 'static>(f: impl FnOnce(&tokio::runtime::Runtime) -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        Ok(f(&rt))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Setup check for wired control over the cable: cable, iOS version, Developer Mode, Developer
/// Disk Image and Apple's HID service, with `ready` and the first missing piece as `reason`.
#[tauri::command]
pub async fn remote_control_wired_check() -> Result<remote_control_windows::wired::Probe, String> {
    on_own_runtime(|rt| rt.block_on(remote_control_windows::wired::probe(None))).await
}

/// Where the Developer Disk Image's Restore files are looked for when no folder is given.
fn default_ddi_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_default();
    base.join("Tetherly").join("ddi")
}

/// Mounts the Developer Disk Image (`Image.dmg`, `Image.dmg.trustcache`, `BuildManifest.plist`)
/// from `dir`, or `%LOCALAPPDATA%\Tetherly\ddi`. Apple's signing server must be reachable.
#[tauri::command]
pub async fn remote_control_wired_mount_ddi(dir: Option<String>) -> Result<remote_control_windows::wired::Probe, String> {
    let dir = dir.map(std::path::PathBuf::from).unwrap_or_else(default_ddi_dir);
    on_own_runtime(move |rt| {
        rt.block_on(async {
            remote_control_windows::wired::mount_ddi(None, &dir).await?;
            Ok(remote_control_windows::wired::probe(None).await)
        })
    })
    .await?
}
