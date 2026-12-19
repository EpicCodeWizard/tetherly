//! Bluetooth speaker: the PC as an A2DP sink for the iPhone (native, no app). Started only by the
//! Screen window with Bluetooth the only link, never during a call (`crate::speakerpolicy`, which
//! also gates every other Start). The PC opens the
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
    let mut options = vec![(String::new(), i18n::t("settings.feature.bluetoothSpeaker.automatic").to_string())];
    let mut note = i18n::t("settings.feature.bluetoothSpeaker.appliesNextStart").to_string();
    match api::devices(false) {
        Ok(devs) => {
            options.extend(devs.into_iter().filter(|d| d.paired).map(|d| (d.id, d.name)));
            if options.len() == 1 {
                note = i18n::t("settings.feature.bluetoothSpeaker.noPairedPhone").into();
            }
        }
        Err(e) => note = i18n::tf("settings.feature.bluetoothSpeaker.listFailed", &[("error", &e)]),
    }
    // a saved phone that is no longer paired still shows, so the select is not blank
    if !s.phone.is_empty() && !options.iter().any(|(id, _)| id.eq_ignore_ascii_case(&s.phone)) {
        options.push((s.phone.clone(), i18n::t("settings.feature.bluetoothSpeaker.savedNotPaired").into()));
    }
    vec![SettingField {
        id: "phone".into(),
        label: i18n::t("settings.feature.bluetoothSpeaker.phoneLabel").into(),
        kind: "select".into(),
        value: s.phone.clone(),
        options,
        note,
    }]
}

impl Feature for BluetoothSpeaker {
    fn spec(&self) -> Spec {
        Spec::new("bluetooth-speaker", i18n::t("settings.featureGroup.screenAudio"), Kind::Toggle)
            .variant(
                "bluetooth-speaker",
                i18n::t("settings.feature.bluetoothSpeaker.label"),
                i18n::t("settings.feature.bluetoothSpeaker.note"),
            )
            .exit_note(8, i18n::t("settings.feature.bluetoothSpeaker.exitNoAdapter"))
            .exit_note(3, i18n::t("settings.feature.bluetoothSpeaker.exitNoPhone"))
            .exit_note(7, i18n::t("settings.feature.bluetoothSpeaker.exitNoSinkApi"))
            .command("connect", i18n::t("settings.action.connect"), None)
            .with_settings()
            // the sink goes off when the row ends, behind an administrator prompt: a quit waits
            // for that prompt instead of leaving Windows' iPhone audio on
            .stop_timeout(std::time::Duration::from_secs(60))
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        // Windows' in-box A2DP sink stays disabled (Phone's Set up) so the PC never takes the
        // phone's audio on its own; on only while this row runs, off again when it ends
        let _sink = match phone_windows::sink::SinkHold::acquire() {
            Ok(h) => Some(h),
            Err(e) => {
                ctx.out(&format!("A2DP sink: {e}"));
                None
            }
        };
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
