use std::sync::mpsc::Receiver;

use remote_control_windows::api::{self, Command, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec, typed_commands};

pub struct RemoteControl;

/// Saves `ios_shortcuts` from the mirror window's toggle. A running forwarding loop takes it
/// from the next key (`Config::save`), and the window's toggle follows.
pub fn set_ios_shortcuts(on: bool) -> Result<remote_control_windows::config::Config, String> {
    let mut c = remote_control_windows::config::Config::load();
    c.ios_shortcuts = on;
    c.save().map_err(|e| e.to_string())?;
    crate::mirrorwin::shortcuts_changed(on);
    Ok(c)
}

fn parse(c: &CommandCall) -> Result<Command, String> {
    match c.id.as_str() {
        "start" => Ok(Command::StartForwarding),
        "stop" => Ok(Command::StopForwarding),
        "toggle" => Ok(Command::Toggle),
        "lock" => Ok(Command::Lock),
        other => Err(format!("unknown command {other}")),
    }
}

impl Feature for RemoteControl {
    fn spec(&self) -> Spec {
        Spec::new("remote-control", i18n::t("settings.featureGroup.phone"), Kind::Toggle)
            .realtime()
            .variant("remote-control", i18n::t("settings.feature.remoteControl.label"), "")
            .command("start", i18n::t("settings.feature.remoteControl.start"), None)
            .command("stop", i18n::t("settings.feature.remoteControl.stop"), None)
            .command("toggle", i18n::t("settings.feature.remoteControl.toggle"), None)
            // the mirror window's pointer lock: exclusive input; hold Escape for a second to let go
            .command("lock", i18n::t("settings.feature.remoteControl.lock"), None)
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        match Options::from_args(&super::args(&["--headless", "--auto-start", "--consumer"])) {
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

    /// `--tool remote-control hid-diag on|off|status`: the HID diagnostics log's flag file; a
    /// running app follows within a few seconds.
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        if verb != "hid-diag" {
            return None;
        }
        let on = match rest.first().map(String::as_str) {
            Some("on") => true,
            Some("off") => false,
            Some("status") | None => {
                let p = bluetooth::hid::diag::flag_path();
                let on = p.as_ref().is_some_and(|p| p.exists());
                ctx.out(&format!("hid diagnostics {} ({})", if on { "on" } else { "off" }, p.map(|p| p.display().to_string()).unwrap_or_default()));
                return Some(0);
            }
            Some(_) => return None,
        };
        match bluetooth::hid::diag::set_flag(on) {
            Ok(p) => {
                ctx.out(&format!("hid diagnostics {} ({})", if on { "on" } else { "off" }, p.display()));
                Some(0)
            }
            Err(e) => {
                ctx.err(&format!("hid-diag: {e}"));
                Some(1)
            }
        }
    }
}

