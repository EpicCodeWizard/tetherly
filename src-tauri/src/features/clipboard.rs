use std::sync::mpsc::Receiver;

use clipboard_windows::api::{self, Options, PairAction};
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec};

pub struct Clipboard;

impl Feature for Clipboard {
    fn spec(&self) -> Spec {
        Spec::new("clipboard", i18n::t("settings.featureGroup.clipboardFiles"), Kind::Toggle)
            .variant("clipboard", i18n::t("settings.feature.clipboard.label"), "")
            .exit_note(
                api::ALREADY_RUNNING,
                i18n::t("settings.feature.clipboard.exitAlreadyRunning"),
            )
            .call("pair", i18n::t("settings.action.pair"), None)
            .setup_actions()
    }

    fn run(&self, _variant: &str, ctx: Ctx, _commands: Receiver<CommandCall>) -> i32 {
        // skip files on the drive this process serves
        let o = Options {
            excluded_roots: super::mounted_roots(),
            ..Options::default()
        };
        api::run(o, ctx)
    }

    fn action(&self, id: &str, _input: Option<&str>) -> Result<String, String> {
        match id {
            // the URL carries the pairing token: shown in the row, never logged
            "pair" => api::pair(PairAction::Show, None).map(|p| match p {
                Some(p) => format!(
                    "{}\n{}\nScan it with Tetherly on the phone, or open: {}",
                    p.qr, p.name, p.url
                ),
                None => "not paired".into(),
            }),
            _ => Err(format!("unknown action: {id}")),
        }
    }

    /// `--tool clipboard setup|uninstall [opts]` (elevated by the window's Set up / Uninstall);
    /// the step lines go to the host's `--tool-log` (or `--log <file>`).
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            "setup" => Some(tetherly_windows::setup::run_tool("clipboard", verb, rest, Some(sink), clipboard_windows::setup::install)),
            "uninstall" => Some(tetherly_windows::setup::run_tool("clipboard", verb, rest, Some(sink), clipboard_windows::setup::uninstall)),
            _ => None,
        }
    }
}
