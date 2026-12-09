//! NDJSON renderer: one object per event, each with an RFC 3339 `ts`.

use super::event::*;
use super::Sink;
use crate::model::{NotificationRecord, TextAttr};
use chrono::Utc;
use serde_json::{json, Value};

pub struct JsonSink {
    redact: bool,
}

impl JsonSink {
    pub fn new(redact: bool) -> Self {
        JsonSink { redact }
    }

    fn now() -> String {
        Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
    }

    fn print(&self, mut value: Value) {
        if let Value::Object(map) = &mut value {
            map.entry("ts").or_insert_with(|| json!(Self::now()));
        }
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("event")
            .to_string();
        match serde_json::to_string(&value) {
            Ok(s) => crate::console::event(&kind, &s),
            Err(e) => crate::console::err(&format!(
                "{{\"ts\":\"{}\",\"type\":\"error\",\"detail\":\"json serialize failed: {e}\"}}",
                Self::now()
            )),
        }
    }

    /// Under `--redact` content becomes `null`; the caller adds the `_size` field.
    fn text_value(&self, attr: &TextAttr, redactable: bool) -> Value {
        if !attr.present {
            return Value::Null;
        }
        if redactable && self.redact {
            return Value::Null;
        }
        json!(attr.value)
    }

    fn notification_value(&self, rec: &NotificationRecord, replay: bool) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("ts".into(), json!(Self::now()));
        obj.insert("type".into(), json!("notification"));
        obj.insert("event".into(), json!(rec.event_id.name()));
        obj.insert("event_raw".into(), json!(rec.event_id.raw()));
        obj.insert("uid".into(), json!(rec.uid));

        obj.insert("flags".into(), json!(rec.flags.names()));
        obj.insert("flags_raw".into(), json!(rec.flags.0));
        obj.insert("category".into(), json!(rec.category.name()));
        obj.insert("category_raw".into(), json!(rec.category.raw()));
        obj.insert("category_count".into(), json!(rec.category_count));

        if replay {
            obj.insert("replay".into(), json!(true));
        }

        if matches!(rec.event_id, crate::ancs::EventId::Removed) {
            return Value::Object(obj);
        }

        obj.insert("app_id".into(), json!(rec.app_id));
        obj.insert("app_name".into(), json!(rec.app_name));
        obj.insert("title".into(), self.text_value(&rec.title, true));
        obj.insert("subtitle".into(), self.text_value(&rec.subtitle, true));
        obj.insert("message".into(), self.text_value(&rec.message, true));

        // sizes are always reported; they are what `--redact` keeps
        obj.insert(
            "message_size".into(),
            match rec.message_size {
                Some(sz) => json!(sz),
                None => {
                    if rec.message.present {
                        json!(rec.message.byte_len)
                    } else {
                        Value::Null
                    }
                }
            },
        );
        if self.redact {
            obj.insert("title_size".into(), json!(rec.title.byte_len));
            obj.insert("subtitle_size".into(), json!(rec.subtitle.byte_len));
        }
        obj.insert(
            "date".into(),
            if rec.date.present && !rec.date.value.is_empty() {
                json!(rec.date.value)
            } else {
                Value::Null
            },
        );
        obj.insert(
            "positive_action".into(),
            self.text_value(&rec.positive_action, false),
        );
        obj.insert(
            "negative_action".into(),
            self.text_value(&rec.negative_action, false),
        );
        Value::Object(obj)
    }
}

impl Sink for JsonSink {
    fn emit(&mut self, event: &OutputEvent) {
        match event {
            OutputEvent::Notification { record, replay } => {
                self.print(self.notification_value(record, *replay));
            }
            OutputEvent::Connection(phase) => {
                let (event, detail) = connection_fields(phase);
                self.print(json!({"type":"connection","event":event,"detail":detail}));
            }
            OutputEvent::Pairing(phase) => {
                let (event, detail) = pairing_fields(phase);
                self.print(json!({"type":"pairing","event":event,"detail":detail}));
            }
            OutputEvent::AppInfo {
                app_id,
                display_name,
            } => {
                self.print(json!({
                    "type":"app_info",
                    "app_id":app_id,
                    "app_name":display_name,
                }));
            }
            OutputEvent::ActionSent {
                uid,
                action,
                app_name,
            } => {
                self.print(json!({
                    "type":"action_sent",
                    "uid":uid,
                    "action":action.label(),
                    "app_name":app_name,
                }));
            }
            OutputEvent::ActionResult { uid, outcome } => {
                let (status, detail) = match outcome {
                    ActionOutcome::Success => ("success", Value::Null),
                    ActionOutcome::Failed { detail } => ("failed", json!(detail)),
                };
                self.print(json!({
                    "type":"action_result",
                    "uid":uid,
                    "status":status,
                    "detail":detail,
                }));
            }
            OutputEvent::Toast {
                uid,
                app_name,
                phase,
            } => {
                let (state, extra) = toast_fields(phase);
                let mut obj = json!({
                    "type":"toast",
                    "uid":uid,
                    "app_name":app_name,
                    "state":state,
                });
                if let (Value::Object(map), Value::Object(ex)) = (&mut obj, &extra) {
                    for (k, v) in ex {
                        map.insert(k.clone(), v.clone());
                    }
                }
                self.print(obj);
            }
            OutputEvent::Error { detail, uid } => {
                self.print(json!({"type":"error","detail":detail,"uid":uid}));
            }
            OutputEvent::Raw { context, hex } => {
                self.print(json!({"type":"raw","context":context,"hex":hex}));
            }
        }
    }
}

fn connection_fields(phase: &ConnectionPhase) -> (&'static str, Value) {
    match phase {
        ConnectionPhase::PreflightPass(m) => ("preflight_pass", json!(m)),
        ConnectionPhase::PreflightFail(m) => ("preflight_fail", json!(m)),
        ConnectionPhase::PeripheralUp { advertised_name } => (
            "peripheral_up",
            json!({ "advertised_name": advertised_name }),
        ),
        ConnectionPhase::WaitingForPhone => ("waiting", Value::Null),
        ConnectionPhase::PhoneConnected { name, address } => {
            ("connected", json!({ "name": name, "address": address }))
        }
        ConnectionPhase::ServicesDiscovered { mtu } => ("discovered", json!({ "mtu": mtu })),
        ConnectionPhase::Subscribed => ("subscribed", Value::Null),
        ConnectionPhase::Disconnected { reason } => ("disconnected", json!(reason)),
        ConnectionPhase::Reconnecting { attempt, delay_ms } => (
            "reconnecting",
            json!({ "attempt": attempt, "delay_ms": delay_ms }),
        ),
        ConnectionPhase::ShuttingDown => ("shutting_down", Value::Null),
    }
}

fn pairing_fields(phase: &PairingPhase) -> (&'static str, Value) {
    match phase {
        PairingPhase::ShowingPairingHelp { advertised_name } => (
            "showing_pairing_help",
            json!({ "advertised_name": advertised_name }),
        ),
        PairingPhase::ConfirmRequested { pin } => ("confirm_requested", json!({ "pin": pin })),
        PairingPhase::Confirmed => ("confirmed", Value::Null),
        PairingPhase::Declined => ("declined", Value::Null),
        PairingPhase::Completed => ("completed", Value::Null),
        PairingPhase::Failed { reason } => ("failed", json!(reason)),
        PairingPhase::Unpaired => ("unpaired", Value::Null),
        PairingPhase::SecurityError { detail } => ("security_error", json!(detail)),
    }
}

fn toast_fields(phase: &ToastPhase) -> (&'static str, Value) {
    match phase {
        ToastPhase::Shown { popup } => ("shown", json!({ "popup": popup })),
        ToastPhase::Updated { popup } => ("updated", json!({ "popup": popup })),
        ToastPhase::Removed => ("removed", json!({})),
        ToastPhase::Clicked { action, label } => (
            "clicked",
            json!({ "action": action.label(), "label": label }),
        ),
        ToastPhase::Dismissed { reason } => ("dismissed", json!({ "reason": reason })),
        ToastPhase::FloodSuppressed => ("flood_suppressed", json!({})),
        ToastPhase::Failed { detail } => ("failed", json!({ "detail": detail })),
    }
}
