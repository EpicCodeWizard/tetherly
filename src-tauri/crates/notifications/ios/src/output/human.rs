//! Human-readable renderer: one line per event, plus the full field block for
//! notifications.

use super::event::*;
use super::Sink;
use crate::model::{NotificationRecord, TextAttr};
use chrono::Local;

pub struct HumanSink {
    redact: bool,
}

impl HumanSink {
    pub fn new(redact: bool) -> Self {
        HumanSink { redact }
    }

    fn stamp() -> String {
        Local::now().format("%H:%M:%S").to_string()
    }

    /// `"value"`, `(empty)` if present but empty, `(none)` if absent; `[NNB]` under `--redact`.
    fn field(&self, attr: &TextAttr, redactable: bool) -> String {
        if !attr.present {
            return "(none)".to_string();
        }
        if attr.value.is_empty() {
            return "(empty)".to_string();
        }
        if redactable && self.redact {
            format!("[{}B]", attr.byte_len)
        } else {
            format!("\"{}\"", attr.value)
        }
    }

    fn print_notification(&self, rec: &NotificationRecord, replay: bool) {
        let ts = Self::stamp();
        let sign = match rec.event_id {
            crate::ancs::EventId::Removed => "-",
            _ => "+",
        };
        let summary_content = if matches!(rec.event_id, crate::ancs::EventId::Removed) {
            "removed".to_string()
        } else if self.redact {
            format!(
                "[title {}B] [msg {}B]",
                rec.title.byte_len, rec.message.byte_len
            )
        } else {
            let title = rec.title.non_empty().unwrap_or("");
            let msg = rec.message.non_empty().unwrap_or("");
            match (title.is_empty(), msg.is_empty()) {
                (false, false) => format!("{title}: \"{msg}\""),
                (false, true) => title.to_string(),
                (true, false) => format!("\"{msg}\""),
                (true, true) => String::new(),
            }
        };
        let replay_tag = if replay { " (replay)" } else { "" };
        // Removed shows only `[#42]`; the category is still in the field block
        let bracket = if matches!(rec.event_id, crate::ancs::EventId::Removed) {
            format!("[#{}]", rec.uid)
        } else {
            format!("[{} #{}]", rec.category.name(), rec.uid)
        };
        crate::console::out(&format!(
            "{ts}  {sign} {:<15} {summary_content}   {bracket}{replay_tag}",
            truncate(&rec.display_name(), 15),
        ));

        let flags = {
            let names = rec.flags.names();
            if names.is_empty() {
                "(none)".to_string()
            } else {
                names.join(",")
            }
        };
        crate::console::out(&format!(
            "           event={}  flags={}  category={}  category_count={}  uid={}",
            rec.event_id.name(),
            flags,
            rec.category.name(),
            rec.category_count,
            rec.uid
        ));

        // Removed events never fetched attributes
        if matches!(rec.event_id, crate::ancs::EventId::Removed) {
            return;
        }

        crate::console::out(&format!(
            "           app_id={}  app_name={}",
            if rec.app_id.is_empty() {
                "(unknown)"
            } else {
                &rec.app_id
            },
            quote(&rec.app_name),
        ));
        crate::console::out(&format!(
            "           title={}  subtitle={}  date={}",
            self.field(&rec.title, true),
            self.field(&rec.subtitle, true),
            raw_date(&rec.date),
        ));
        if rec.message.present {
            if self.redact {
                crate::console::out(&format!(
                    "           message[{}B]=(redacted)",
                    rec.message.byte_len
                ));
            } else {
                crate::console::out(&format!(
                    "           message[{}B]={}",
                    rec.message.byte_len,
                    quote(&rec.message.value)
                ));
            }
        } else {
            crate::console::out("           message=(none)");
        }
        if let Some(sz) = rec.message_size {
            crate::console::out(&format!("           message_size={sz}"));
        }
        crate::console::out(&format!(
            "           positive_action={}  negative_action={}",
            self.field(&rec.positive_action, false),
            self.field(&rec.negative_action, false),
        ));
    }
}

impl Sink for HumanSink {
    fn emit(&mut self, event: &OutputEvent) {
        let ts = Self::stamp();
        match event {
            OutputEvent::Notification { record, replay } => {
                self.print_notification(record, *replay);
            }
            OutputEvent::Connection(phase) => {
                let line = match phase {
                    ConnectionPhase::PreflightPass(m) => format!("  ✓ {m}"),
                    ConnectionPhase::PreflightFail(m) => format!("  ✗ {m}"),
                    ConnectionPhase::PeripheralUp { advertised_name } => {
                        format!("peripheral up, advertising as \"{advertised_name}\"")
                    }
                    ConnectionPhase::WaitingForPhone => "connecting to iPhone…".to_string(),
                    ConnectionPhase::PhoneConnected { name, address } => {
                        format!("iPhone connected: {name} [{address}]")
                    }
                    ConnectionPhase::ServicesDiscovered { mtu } => {
                        format!("ANCS discovered (MTU {mtu})")
                    }
                    ConnectionPhase::Subscribed => {
                        "subscribed to Notification Source + Data Source".to_string()
                    }
                    ConnectionPhase::Disconnected { reason } => format!("disconnected: {reason}"),
                    ConnectionPhase::Reconnecting { attempt, delay_ms } => {
                        format!("reconnect attempt {attempt} in {delay_ms} ms")
                    }
                    ConnectionPhase::ShuttingDown => {
                        "shutting down: disconnecting, stopping advertisement".to_string()
                    }
                };
                crate::console::out(&format!("{ts}  {line}"));
            }
            OutputEvent::Pairing(phase) => {
                let line = match phase {
                    PairingPhase::ShowingPairingHelp { .. } => {
                        "waiting to pair with an iPhone".to_string()
                    }
                    PairingPhase::ConfirmRequested { pin } => {
                        format!("pairing code: {pin}")
                    }
                    PairingPhase::Confirmed => "pairing confirmed by user".to_string(),
                    PairingPhase::Declined => "pairing declined by user".to_string(),
                    PairingPhase::Completed => "pairing complete".to_string(),
                    PairingPhase::Failed { reason } => format!("pairing failed: {reason}"),
                    PairingPhase::Unpaired => "Windows-side bond removed".to_string(),
                    PairingPhase::SecurityError { detail } => {
                        format!("security error: {detail}")
                    }
                };
                crate::console::out(&format!("{ts}  {line}"));
            }
            OutputEvent::AppInfo {
                app_id,
                display_name,
            } => {
                crate::console::out(&format!("{ts}  app {app_id} → {}", quote(display_name)));
            }
            OutputEvent::ActionSent {
                uid,
                action,
                app_name,
            } => {
                crate::console::out(&format!(
                    "{ts}  ! action(sent)    {} → {app_name} #{uid}",
                    action.label()
                ));
            }
            OutputEvent::ActionResult { uid, outcome } => match outcome {
                ActionOutcome::Success => {
                    tracing::debug!(uid, "action succeeded");
                }
                ActionOutcome::Failed { detail } => {
                    crate::console::out(&format!("{ts}  ! action(failed)  #{uid}: {detail}"));
                }
            },
            OutputEvent::Toast {
                uid,
                app_name,
                phase,
            } => {
                let line = match phase {
                    ToastPhase::Shown { popup } => {
                        format!("toast shown{} {app_name} #{uid}", suppressed(*popup))
                    }
                    ToastPhase::Updated { popup } => {
                        format!("toast updated{} {app_name} #{uid}", suppressed(*popup))
                    }
                    ToastPhase::Removed => format!("toast removed {app_name} #{uid}"),
                    ToastPhase::Clicked { action, label } => {
                        format!(
                            "toast button clicked: {} \"{label}\" #{uid}",
                            action.label()
                        )
                    }
                    ToastPhase::Dismissed { reason } => {
                        format!("toast dismissed ({reason}) #{uid}")
                    }
                    ToastPhase::FloodSuppressed => {
                        format!("toast flood-suppressed (posted quietly) #{uid}")
                    }
                    ToastPhase::Failed { detail } => format!("toast failed #{uid}: {detail}"),
                };
                // only clicks and failures are worth the default view
                match phase {
                    ToastPhase::Clicked { .. } | ToastPhase::Failed { .. } => {
                        crate::console::out(&format!("{ts}  {line}"));
                    }
                    _ => tracing::debug!("{line}"),
                }
            }
            OutputEvent::Error { detail, uid } => match uid {
                Some(u) => crate::console::out(&format!("{ts}  ! error #{u}: {detail}")),
                None => crate::console::out(&format!("{ts}  ! error: {detail}")),
            },
            OutputEvent::Raw { context, hex } => {
                tracing::trace!(%context, %hex, "raw payload");
            }
        }
    }
}

fn suppressed(popup: bool) -> &'static str {
    if popup {
        ""
    } else {
        " (quiet)"
    }
}

fn quote(s: &str) -> String {
    format!("\"{s}\"")
}

fn raw_date(attr: &TextAttr) -> String {
    if attr.present && !attr.value.is_empty() {
        attr.value.clone()
    } else {
        "(none)".to_string()
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}
