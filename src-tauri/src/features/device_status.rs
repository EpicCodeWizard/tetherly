use std::sync::mpsc::Receiver;

use tetherly_ios::api::{self, Options};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct DeviceStatus;

impl Feature for DeviceStatus {
    fn spec(&self) -> Spec {
        Spec::new("device-status", i18n::t("settings.featureGroup.device"), Kind::Toggle)
            .variant(
                "device-status",
                i18n::t("settings.feature.deviceStatus.label"),
                i18n::t("settings.feature.deviceStatus.note"),
            )
            .setup_actions()
    }

    /// `device-status watch`; every snapshot arrives as a `status` event (fields plus `sources`,
    /// shown by the row's general info panel).
    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        api::run(Options::default(), ctx)
    }

    /// `--tool device-status setup|uninstall [opts]` (elevated by the window's Set up / Uninstall);
    /// the step lines go to the host's `--tool-log` (or `--log <file>`).
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            "setup" => Some(tetherly_windows::setup::run_tool("device-status", verb, rest, Some(sink), tetherly_ios::setup::install)),
            "uninstall" => Some(tetherly_windows::setup::run_tool("device-status", verb, rest, Some(sink), tetherly_ios::setup::uninstall)),
            _ => None,
        }
    }
}
