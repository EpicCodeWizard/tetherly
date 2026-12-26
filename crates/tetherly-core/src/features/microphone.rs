//! Continuity microphone. Its scheduled tasks run `tetherly.exe --tool microphone ...` from the copy
//! install puts in Program Files\continuitymicrophone.

use std::sync::mpsc::Receiver;
use std::time::Duration;

use microphone_windows::api::{self, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct Microphone;

impl Feature for Microphone {
    fn spec(&self) -> Spec {
        Spec::new("microphone", i18n::t("settings.featureGroup.cameraMic"), Kind::Toggle)
            .realtime()
            .variant("microphone", i18n::t("settings.feature.microphone.label"), "")
            .stop_timeout(Duration::from_secs(8))
            .exit_note(
                5,
                i18n::t("settings.feature.microphone.exitAlreadyRunning"),
            )
            .setup_actions()
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        let mut o = Options::default();
        // the microphone window's settings; on demand by default
        crate::avsettings::microphone().apply(&mut o);
        api::run(o, ctx)
    }

    /// `--tool microphone install|uninstall [..]` (elevated, from the setup scripts),
    /// `relay-boost on|off` and `setup-usb-endpoints` (the scheduled tasks).
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        // `setup` / `uninstall`: elevated by the window's Set up / Uninstall
        if let Some((verb, rest)) = args.split_first()
            && (verb == "setup" || verb == "uninstall")
        {
            let f = if verb == "setup" { microphone_windows::setup::install } else { microphone_windows::setup::uninstall };
            let sink = Box::new(move |l: &str| ctx.out(l));
            return Some(tetherly_windows::setup::run_tool("microphone", verb, rest, Some(sink), f));
        }
        api::tool(args, ctx)
    }
}
