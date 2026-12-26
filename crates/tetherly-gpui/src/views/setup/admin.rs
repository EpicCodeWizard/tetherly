//! The startup admin step: what it left undone, the dialog with
//! Retry and Continue anyway, and the helpers main's cards and status bar read.

use gpui_kit::prelude::*;
use gpui_kit::*;
use serde::Deserialize;

use crate::core::bus::{self, Sub};
use crate::core::types::mirror;
use crate::i18n::{t, tf, tk};
use crate::theme;
use crate::ui::{Button, Look, Modal};
use crate::core;

/// `setup_batch::AdminOutcome`
#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdminOutcome {
    #[default]
    Ran,
    Declined,
    Unavailable,
    #[serde(other)]
    Failed,
}

/// `setup_batch::AdminState`
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct AdminState {
    /// setup ids still missing, in the batch's order
    pub missing: Vec<String>,
    /// the missing ids that are features: their cards show unavailable
    pub blocked: Vec<String>,
    pub outcome: AdminOutcome,
    pub detail: String,
    /// the dialog shows
    pub ask: bool,
    pub busy: bool,
}

/// One line of the dialog's list.
#[derive(Clone, Debug, PartialEq)]
pub struct AdminItem {
    pub id: String,
    pub label: SharedString,
    pub needs: SharedString,
}

// per setup id (setup_batch::ORDER): its en.json group under admin.items
fn item_key(id: &str) -> Option<&'static str> {
    Some(match id {
        "microphone" => "microphone",
        "airplay" => "airplay",
        "linkprobe-firewall" => "linkprobeFirewall",
        "screen-mirror" => "screenMirror",
        "apple-driver" => "appleDriver",
        "device-status" => "deviceStatus",
        "files-windows" => "filesWindows",
        "clipboard" => "clipboard",
        "camera" => "camera",
        "phone-calls" => "phoneCalls",
        _ => return None,
    })
}

/// The dialog's list: one line per missing step, an unknown id under its own name.
pub fn admin_items(missing: &[String]) -> Vec<AdminItem> {
    let mut seen: Vec<&str> = Vec::new();
    missing
        .iter()
        .filter(|id| {
            if seen.contains(&id.as_str()) {
                false
            } else {
                seen.push(id);
                true
            }
        })
        .map(|id| match item_key(id) {
            Some(k) => AdminItem { id: id.clone(), label: tk(&format!("admin.items.{k}.label")), needs: tk(&format!("admin.items.{k}.needs")) },
            None => AdminItem { id: id.clone(), label: id.clone().into(), needs: SharedString::default() },
        })
        .collect()
}

/// The note under the list: why it did not run, with the failed steps' messages.
pub fn admin_note(s: &AdminState) -> SharedString {
    let why = match s.outcome {
        AdminOutcome::Ran => t("admin.outcome.ran"),
        AdminOutcome::Declined => t("admin.outcome.declined"),
        AdminOutcome::Unavailable => t("admin.outcome.unavailable"),
        AdminOutcome::Failed => t("admin.outcome.failed"),
    };
    if s.detail.is_empty() { why } else { tf("admin.note", &[("why", &why), ("detail", &s.detail)]) }
}

/// A card's held reason when its main feature waits for admin.
pub fn admin_held(blocked: &[String], feature: &str) -> Option<SharedString> {
    blocked.iter().any(|b| b == feature).then(|| t("admin.cardHeld"))
}

pub fn needs_admin(s: Option<&AdminState>) -> bool {
    s.is_some_and(|s| !s.missing.is_empty())
}

/// `useAdmin`: the state from `admin_status`, then `admin://status`; Retry and Continue anyway.
pub struct AdminStore {
    pub state: Option<AdminState>,
    _bus: Vec<Sub>,
}

impl AdminStore {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let e = cx.entity();
        let bus = vec![bus::on_entity(&e, "admin://status", |this: &mut Self, s: AdminState, cx| this.set(s, cx))];
        // subscribed first, then the state now
        cx.spawn(async move |this, cx| {
            let s = core::call(|_| mirror::<AdminState, _>(&tetherly_core::app::admin_status())).await;
            if let Ok(Ok(s)) = s {
                let _ = this.update(cx, |this, cx| this.set(s, cx));
            }
        })
        .detach();
        AdminStore { state: None, _bus: bus }
    }

    fn set(&mut self, s: AdminState, cx: &mut Context<Self>) {
        if self.state.as_ref() != Some(&s) {
            self.state = Some(s);
            cx.notify();
        }
    }

    /// The dialog shows: core asks and something is missing.
    pub fn should_ask(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.ask && !s.missing.is_empty())
    }

    /// Retry and Retry admin (one UAC prompt); core emits the new state too, the reply covers a
    /// missed event.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.state.as_mut()
            && !s.busy
        {
            s.busy = true;
            cx.notify();
        }
        cx.spawn(async move |this, cx| {
            let r = core::call_async(|app, host| async move {
                let s = tetherly_core::app::admin_retry(app, host).await?;
                mirror::<AdminState, _>(&s)
            })
            .await;
            let _ = this.update(cx, |this, cx| match r {
                Ok(s) => this.set(s, cx),
                Err(e) => {
                    eprintln!("admin retry: {e}");
                    if let Some(s) = this.state.as_mut() {
                        s.busy = false;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Continue anyway: closes the dialog.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.state.as_mut() {
            s.ask = false;
            cx.notify();
        }
        cx.spawn(async move |this, cx| {
            let s = core::call(|_| mirror::<AdminState, _>(&tetherly_core::app::admin_dismiss(core::app()))).await;
            if let Ok(Ok(s)) = s {
                let _ = this.update(cx, |this, cx| this.set(s, cx));
            }
        })
        .detach();
    }
}

/// The dialog: what won't work, Retry and Continue anyway. Render it while
/// `store.should_ask()`; it goes once Retry sets everything up. Focus `focus` when it opens.
pub fn admin_modal(store: &Entity<AdminStore>, focus: &FocusHandle, window: &Window, cx: &App) -> Option<Modal> {
    let state = store.read(cx).state.clone()?;
    let c = theme::colors(window, cx).clone();
    let items = admin_items(&state.missing);
    let list = div().mt(px(10.)).pl(px(18.)).flex().flex_col().gap(px(4.)).children(items.into_iter().map(|i| {
        // the label and its needs run on as one line of text, as the html spans do
        let needs = if i.needs.is_empty() { SharedString::default() } else { tf("admin.needs", &[("needs", &i.needs)]) };
        let label_len = i.label.len();
        let text: SharedString = format!("{}{}", i.label, needs).into();
        let bold = HighlightStyle { color: Some(c.fg), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
        div()
            .relative()
            .text_color(c.muted)
            // the list's disc, hanging in the padding
            .child(div().absolute().left(px(-12.)).text_color(c.fg).child("•"))
            .child(StyledText::new(text).with_highlights([(0..label_len, bold)]))
    }));
    let (s1, s2, s3) = (store.clone(), store.clone(), store.clone());
    Some(
        Modal::new("admin", focus)
            .title(t("admin.title"))
            .body(t("admin.intro"))
            .child(list)
            .when(!state.busy, |m| m.child(div().mt(px(12.)).text_size(px(12.)).text_color(c.fg).child(admin_note(&state))))
            .action(Button::new("admin-continue", t("admin.continueAnyway")).look(Look::Modal).on_click(move |_, _, cx| s1.update(cx, |s, cx| s.dismiss(cx))))
            .action(
                Button::new("admin-retry", if state.busy { t("admin.retrying") } else { t("admin.retry") })
                    .look(Look::ModalPrimary)
                    .disabled(state.busy)
                    .on_click(move |_, _, cx| s2.update(cx, |s, cx| s.retry(cx))),
            )
            .on_close(move |_, _, cx| s3.update(cx, |s, cx| s.dismiss(cx))),
    )
}

#[cfg(test)]
mod tests {
    // not a glob: gpui's own `test` macro would shadow the std one
    use super::{AdminOutcome, AdminState, admin_held, admin_items, admin_note, needs_admin};

    #[test]
    fn items_dedupe_and_keep_unknown_ids() {
        let items = admin_items(&["camera".into(), "camera".into(), "future-step".into()]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].label.as_ref(), "Camera");
        assert_eq!(items[0].needs.as_ref(), "virtual camera");
        assert_eq!(items[1].label.as_ref(), "future-step");
        assert!(items[1].needs.is_empty());
    }

    #[test]
    fn note_and_held() {
        let s = AdminState { outcome: AdminOutcome::Declined, ..Default::default() };
        assert_eq!(admin_note(&s).as_ref(), "The administrator prompt was declined.");
        let s = AdminState { outcome: AdminOutcome::Ran, detail: "WinFsp failed".into(), ..Default::default() };
        assert_eq!(admin_note(&s).as_ref(), "Some setup steps failed. WinFsp failed");
        assert!(admin_held(&["camera".into()], "camera").is_some());
        assert!(admin_held(&["camera".into()], "files").is_none());
        assert!(!needs_admin(None));
        let parsed: AdminState = serde_json::from_str(r#"{"missing":["camera"],"blocked":[],"outcome":"declined","detail":"","ask":true,"busy":false}"#).unwrap();
        assert!(needs_admin(Some(&parsed)) && parsed.ask);
    }
}
