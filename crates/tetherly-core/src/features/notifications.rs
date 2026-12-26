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
        Spec::new("notifications", i18n::t("settings.featureGroup.phone"), Kind::Toggle)
            .realtime()
            .variant("notifications-media", i18n::t("settings.feature.notifications.notificationsMedia"), "")
            .variant("notifications", i18n::t("settings.feature.notifications.notificationsOnly"), "")
            .variant("media-controls", i18n::t("settings.feature.notifications.mediaOnly"), "")
            .exit_note(api::EXIT_ALREADY_RUNNING, i18n::t("settings.feature.alreadyRunningElsewhere"))
            .exit_note(
                api::EXIT_PREFLIGHT,
                i18n::t("settings.feature.notifications.exitPreflight"),
            )
            .command("accept", i18n::t("settings.feature.notifications.acceptPin"), None)
            .command("reject", i18n::t("settings.feature.notifications.rejectPin"), None)
            .call("unpair", i18n::t("settings.action.unpair"), None)
    }

    fn run(&self, variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        // setup's own check of the notifications grant (`pairflow`): ANCS subscribes, which is
        // all the check reads, but nothing is forwarded until setup is complete
        let probe = !bluetooth::gate::complete() && crate::featuregate::probing("notifications");
        let o = Options {
            notifications: variant != "media-controls" && !probe,
            media: variant != "notifications" && !probe,
            // the code goes to the row as a `pin` event; Accept pin or Reject pin answers it
            console_pin_prompt: false,
            json: false,
            icon_map: icon_map(),
            ..Options::default()
        };
        // ANCS names a ringing caller before the Hands-Free ring: the call screen takes it
        api::set_incoming_call_hook(phone_windows::api::hint_incoming_caller);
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
