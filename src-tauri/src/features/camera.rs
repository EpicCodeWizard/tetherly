//! Continuity camera. Other features here own sockets: no foreign-socket abort, no network check.

use std::sync::mpsc::Receiver;
use std::time::Duration;

use camera_windows::api::{self, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct Camera;

fn options(args: &[String]) -> Result<Options, String> {
    let mut o = Options::from_args(args)?;
    o.abort_on_foreign_sockets = false;
    // no MF virtual camera before Windows 11: run the DirectShow camera alone, quietly
    o.no_mf |= !crate::compat::mf_virtual_camera_present();
    Ok(o)
}

impl Feature for Camera {
    fn spec(&self) -> Spec {
        Spec::new("camera", "Camera and microphone", Kind::Toggle)
            .realtime()
            .variant(
                "camera",
                "Continuity camera",
                "Takes a few seconds to stop.",
            )
            .stop_timeout(Duration::from_secs(8))
            .exit_note(
                api::EXIT_ALREADY_RUNNING,
                "Already running elsewhere (camerafy.exe or another camera).",
            )
            .setup_actions()
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        match options(&[]) {
            Ok(o) => api::run(o, ctx),
            Err(e) => {
                ctx.err(&e);
                1
            }
        }
    }


    /// `--tool camera setup|uninstall [opts]` (elevated by the window's Set up / Uninstall);
    /// the step lines go to the host's `--tool-log` (or `--log <file>`).
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            "setup" => Some(tetherly_windows::setup::run_tool("camera", verb, rest, Some(sink), camera_windows::setup::install)),
            "uninstall" => Some(tetherly_windows::setup::run_tool("camera", verb, rest, Some(sink), camera_windows::setup::uninstall)),
            _ => None,
        }
    }
}
