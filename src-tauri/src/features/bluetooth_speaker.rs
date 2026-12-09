//! Bluetooth speaker: the PC as an A2DP sink for the iPhone (native, no app). The PC opens the
//! stream itself; an iPhone never opens A2DP to a PC on its own, so waiting for it (the old
//! behaviour) left the PC out of the phone's output list.

use std::sync::mpsc::Receiver;

use bluetooth::a2dp::api::{self, Options, SinkCommand};
use bluetooth::a2dp::settings;
use tetherly_windows::Ctx;

use crate::feature::{typed_commands, CommandCall, Feature, Kind, SettingField, Spec};

pub struct BluetoothSpeaker;

fn parse(c: &CommandCall) -> Result<SinkCommand, String> {
    match c.id.as_str() {
        "connect" => Ok(SinkCommand::Open),
        other => Err(format!("unknown command {other}")),
    }
}

/// The phone choice: automatic, then every paired device that can stream audio here.
fn form(s: &settings::Settings) -> Vec<SettingField> {
    let mut options = vec![(String::new(), "Automatic (the iPhone)".to_string())];
    let mut note = "Applies at the next Start.".to_string();
    match api::devices(false) {
        Ok(devs) => {
            options.extend(devs.into_iter().filter(|d| d.paired).map(|d| (d.id, d.name)));
            if options.len() == 1 {
                note = "No paired phone yet. Pair the iPhone in Windows Bluetooth settings.".into();
            }
        }
        Err(e) => note = format!("Could not list Bluetooth devices: {e}"),
    }
    // a saved phone that is no longer paired still shows, so the select is not blank
    if !s.phone.is_empty() && !options.iter().any(|(id, _)| id.eq_ignore_ascii_case(&s.phone)) {
        options.push((s.phone.clone(), "Saved phone (not paired now)".into()));
    }
    vec![SettingField {
        id: "phone".into(),
        label: "Phone".into(),
        kind: "select".into(),
        value: s.phone.clone(),
        options,
        note,
    }]
}

impl Feature for BluetoothSpeaker {
    fn spec(&self) -> Spec {
        Spec::new("bluetooth-speaker", "Screen and audio", Kind::Toggle)
            .variant(
                "bluetooth-speaker",
                "Bluetooth speaker",
                "Plays the phone's audio on this PC over Bluetooth. The iPhone must be paired with this PC once in Windows Bluetooth settings. After Start, pick this PC in the phone's audio output list.",
            )
            .exit_note(8, "Bluetooth is off or there is no adapter.")
            .exit_note(3, "No paired phone found.")
            .exit_note(7, "This Windows version has no Bluetooth audio sink API.")
            .command("connect", "Connect", None)
            .with_settings()
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        let rx = typed_commands("bluetooth-speaker", commands, ctx.clone(), parse);
        let saved = settings::load().phone;
        let opts = Options {
            phone: (!saved.is_empty()).then_some(saved),
            ..Options::default()
        };
        api::run_commanded(opts, ctx, rx)
    }

    fn settings(&self) -> Vec<SettingField> {
        form(&settings::load())
    }

    fn set_setting(&self, id: &str, value: &str) -> Result<Vec<SettingField>, String> {
        if id != "phone" {
            return Err(format!("unknown setting: {id}"));
        }
        let s = settings::Settings { phone: value.trim().to_string() };
        settings::save(&s)?;
        Ok(form(&s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_commands_parse() {
        for c in BluetoothSpeaker.spec().commands {
            let call = CommandCall { id: c.id.into(), input: None };
            assert!(parse(&call).is_ok(), "{}", c.id);
        }
        assert!(parse(&CommandCall { id: "pair".into(), input: None }).is_err());
    }
}
