use std::sync::mpsc::Receiver;

use notifications_windows::api::{self, Command, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec, typed_commands};

pub struct Notifications;

/// Per-user map seeded from the bundled one; the bridge's default (the working dir) missed it.
fn icon_map() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("ancs-bridge");
    let map = dir.join("app-icons.json");
    if !map.exists() {
        let bundled = std::env::current_exe().ok()?.parent()?.to_path_buf();
        let seed = bundled.join("app-icons.json");
        if seed.exists() {
            let _ = std::fs::create_dir_all(dir.join("icons"));
            let _ = std::fs::copy(&seed, &map);
            if let Ok(icons) = std::fs::read_dir(bundled.join("icons")) {
                for f in icons.flatten() {
                    let _ = std::fs::copy(f.path(), dir.join("icons").join(f.file_name()));
                }
            }
        } else {
            let _ = std::fs::create_dir_all(&dir);
        }
    }
    Some(map)
}

fn parse(c: &CommandCall) -> Result<Command, String> {
    match c.id.as_str() {
        "accept" | "y" | "yes" => Ok(Command::AcceptPin),
        "reject" | "n" | "no" => Ok(Command::RejectPin),
        other => Err(format!("unknown command {other}")),
    }
}

impl Feature for Notifications {
    fn spec(&self) -> Spec {
        Spec::new("notifications", "Phone", Kind::Toggle)
            .realtime()
            .variant("notifications-media", "Notifications and media", "")
            .variant("notifications", "Notifications only", "")
            .variant("media-controls", "Media controls only", "")
            .exit_note(api::EXIT_ALREADY_RUNNING, "Already running elsewhere.")
            .exit_note(
                api::EXIT_PREFLIGHT,
                "No Bluetooth LE adapter, or the radio is off.",
            )
            .command("accept", "Accept pin", None)
            .command("reject", "Reject pin", None)
            .call("unpair", "Unpair", None)
    }

    fn run(&self, variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        let o = Options {
            notifications: variant != "media-controls",
            media: variant != "notifications",
            // the code goes to the row as a `pin` event; Accept pin or Reject pin answers it
            console_pin_prompt: false,
            json: false,
            icon_map: icon_map(),
            ..Options::default()
        };
        let rx = typed_commands("notifications", commands, ctx.clone(), parse);
        api::run_with(o, ctx, rx)
    }

    fn action(&self, id: &str, _input: Option<&str>) -> Result<String, String> {
        match id {
            "unpair" => api::unpair(),
            _ => Err(format!("unknown action: {id}")),
        }
    }
}
