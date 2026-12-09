//! Windows toasts for mirrored notifications: build, show, update, remove.
//! Clicks and dismissals arrive on the in-process `Activated` / `Dismissed`
//! events (no COM activator) and go back to the engine as `ToastInteraction`.

use crate::config::{OverlaySettings, Presenter};
use crate::error::AppResult;
use crate::model::{ActionKind, NotificationRecord};
use crate::win::overlay::{
    Card, ClickAction, HistoryRef, Overlay, OverlayConfig, OverlayEvent, OverlayHandle,
};
use crate::win::toast_identity::{header_name, known_name, Choice, Identities};
use crate::win::util::hs;
use windows::core::Interface;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastActivatedEventArgs, ToastDismissalReason, ToastDismissedEventArgs, ToastNotification,
    ToastNotificationManager, ToastNotifier,
};

pub const TOAST_GROUP: &str = "ancs";

#[derive(Debug, Clone)]
pub enum ToastInteraction {
    Activated { uid: u32, action: ActionKind },
    Dismissed { uid: u32, reason: DismissReason },
}

/// Only `UserCanceled` may send the negative action to the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissReason {
    /// X or swipe.
    UserCanceled,
    /// Moved to Notification Center; not a user-intent signal.
    TimedOut,
    ApplicationHidden,
}

impl DismissReason {
    fn from_win(reason: ToastDismissalReason) -> Self {
        match reason {
            ToastDismissalReason::UserCanceled => DismissReason::UserCanceled,
            ToastDismissalReason::TimedOut => DismissReason::TimedOut,
            _ => DismissReason::ApplicationHidden,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ToastBehavior {
    /// Land silently in Notification Center.
    pub suppress_popup: bool,
    pub scenario: Scenario,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Default,
    IncomingCall,
    Urgent,
}

impl Scenario {
    fn as_attr(&self) -> Option<&'static str> {
        match self {
            Scenario::Default => None,
            Scenario::IncomingCall => Some("incomingCall"),
            Scenario::Urgent => Some("urgent"),
        }
    }
}

pub struct Toaster {
    tx: tokio::sync::mpsc::UnboundedSender<ToastInteraction>,
    /// Kept alive so their Activated/Dismissed handlers keep firing.
    live: std::collections::HashMap<u32, ToastNotification>,
    /// `remove` must use the group and AUMID the toast was shown under.
    groups: std::collections::HashMap<u32, String>,
    aumids: std::collections::HashMap<u32, String>,
    notifiers: std::collections::HashMap<String, ToastNotifier>,
    identities: Identities,
    /// `scenario="urgent"` needs Windows 11 22H2+; below that it is downgraded.
    urgent_supported: bool,
    icons: crate::icons::IconCache,
    group_by_app: bool,
    presenter: Presenter,
    overlay_settings: OverlaySettings,
    /// Started on first use; joined on drop.
    overlay: Option<Overlay>,
    overlay_failed: bool,
}

const OVERLAY_MAX_VISIBLE: usize = 3;

impl Toaster {
    pub fn new(
        tx: tokio::sync::mpsc::UnboundedSender<ToastInteraction>,
        icons: crate::icons::IconCache,
        identities: Identities,
        group_by_app: bool,
        presenter: Presenter,
        overlay_settings: OverlaySettings,
    ) -> AppResult<Self> {
        // unknown build: treat urgent as unsupported
        let urgent_supported = super::util::os_build()
            .map(|b| b >= super::util::BUILD_22H2)
            .unwrap_or(false);
        Ok(Toaster {
            tx,
            live: std::collections::HashMap::new(),
            groups: std::collections::HashMap::new(),
            aumids: std::collections::HashMap::new(),
            notifiers: std::collections::HashMap::new(),
            identities,
            urgent_supported,
            icons,
            group_by_app,
            presenter,
            overlay_settings,
            overlay: None,
            overlay_failed: false,
        })
    }

    /// Starts the overlay now so the first notification skips its thread and font setup.
    pub fn warm_up(&mut self) {
        if self.presenter == Presenter::Overlay {
            let _ = self.overlay_handle();
        }
    }

    /// `None` (logged once) if it cannot start; toasts are used then.
    fn overlay_handle(&mut self) -> Option<OverlayHandle> {
        if let Some(o) = &self.overlay {
            return Some(o.handle());
        }
        if self.overlay_failed {
            return None;
        }
        let tx = self.tx.clone();
        let cfg = OverlayConfig {
            timeout_ms: self.overlay_settings.timeout_ms,
            click_through: self.overlay_settings.click_through,
            max_visible: OVERLAY_MAX_VISIBLE,
        };
        let on_event = Box::new(move |e: OverlayEvent| {
            let _ = tx.send(overlay_interaction(e));
        });
        match Overlay::start(cfg, on_event) {
            Ok(o) => {
                let h = o.handle();
                self.overlay = Some(o);
                Some(h)
            }
            Err(e) => {
                tracing::warn!("overlay unavailable, using Windows toasts: {e}");
                self.overlay_failed = true;
                None
            }
        }
    }

    fn wants_overlay(&self, behavior: &ToastBehavior) -> bool {
        self.presenter == Presenter::Overlay
            && !behavior.suppress_popup
            && behavior.scenario != Scenario::IncomingCall
            && !crate::win::overlay::blocked_now(self.overlay_settings.over_fullscreen)
    }

    fn notifier_for(&mut self, aumid: &str) -> AppResult<&ToastNotifier> {
        if !self.notifiers.contains_key(aumid) {
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&hs(aumid))?;
            self.notifiers.insert(aumid.to_string(), notifier);
        }
        Ok(self.notifiers.get(aumid).expect("just inserted"))
    }

    /// A letter-tile identity gets its real icon from the fetch thread, for the app's next toast.
    fn resolve_aumid(&mut self, rec: &NotificationRecord, icon: Option<&str>) -> String {
        match self.identities.choose(&rec.app_id, known_name(rec), icon) {
            Choice::Generic => super::AUMID.to_string(),
            Choice::App { aumid, placeholder } => {
                if placeholder {
                    let (ids, app) = (self.identities.clone(), rec.app_id.clone());
                    self.icons.when_ready(
                        &rec.app_id,
                        Box::new(move |p| {
                            ids.icon_ready(&app, p.as_deref());
                        }),
                    );
                }
                aumid
            }
        }
    }

    fn group_for(&self, rec: &NotificationRecord) -> String {
        if self.group_by_app && !rec.app_id.is_empty() {
            format!("{TOAST_GROUP}.{}", rec.app_id)
        } else {
            TOAST_GROUP.to_string()
        }
    }

    fn tag_for(uid: u32) -> String {
        format!("{uid:x}")
    }

    /// Shows, or with `update` replaces, the toast for `rec`.
    pub fn show(
        &mut self,
        rec: &NotificationRecord,
        mut behavior: ToastBehavior,
        update: bool,
    ) -> AppResult<()> {
        if matches!(behavior.scenario, Scenario::Urgent) && !self.urgent_supported {
            behavior.scenario = Scenario::Default;
        }
        // the first toast from a new app waits for its icon; on timeout it gets
        // a letter tile and is not re-posted later (that would pop and sound again)
        let icon = self.icons.resolve(&rec.app_id);
        if self.wants_overlay(&behavior) {
            if let Some(h) = self.overlay_handle() {
                if h.show(overlay_card(rec, icon.clone())) {
                    if icon.is_none() && !rec.app_id.is_empty() {
                        let (h2, uid) = (h.clone(), rec.uid);
                        self.icons
                            .when_ready(&rec.app_id, Box::new(move |p| h2.set_icon(uid, p)));
                    }
                    // a silent copy keeps the notification center history and actions
                    behavior.suppress_popup = true;
                    self.post(rec, behavior, icon)?;
                    if let (Some(group), Some(aumid)) =
                        (self.groups.get(&rec.uid), self.aumids.get(&rec.uid))
                    {
                        h.set_history(
                            rec.uid,
                            HistoryRef {
                                tag: Self::tag_for(rec.uid),
                                group: group.clone(),
                                aumid: aumid.clone(),
                            },
                        );
                    }
                    let _ = update;
                    return Ok(());
                }
            }
        }
        self.post(rec, behavior, icon)?;
        let _ = update;
        Ok(())
    }

    fn post(
        &mut self,
        rec: &NotificationRecord,
        behavior: ToastBehavior,
        icon: Option<String>,
    ) -> AppResult<()> {
        // the header's name and icon come from the AUMID, not the toast
        let aumid = self.resolve_aumid(rec, icon.as_deref());
        let xml = build_toast_xml(rec, behavior)?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        let tag = Self::tag_for(rec.uid);
        let group = self.group_for(rec);
        toast.SetTag(&hs(&tag))?;
        toast.SetGroup(&hs(&group))?;

        if behavior.suppress_popup {
            toast.SetSuppressPopup(true)?;
        }

        self.wire_handlers(&toast, rec)?;

        self.notifier_for(&aumid)?.Show(&toast)?;
        self.live.insert(rec.uid, toast);
        self.groups.insert(rec.uid, group);
        self.aumids.insert(rec.uid, aumid);
        Ok(())
    }

    /// For an action the phone rejected (0xA3). Own tag, so it does not replace
    /// the notification's toast.
    pub fn show_failure(&mut self, uid: u32, app_name: &str, detail: &str) -> AppResult<()> {
        let xml = format!(
            "<toast>\
               <visual>\
                 <binding template=\"ToastGeneric\">\
                   <text>Action failed</text>\
                   <text>{}</text>\
                   <text placement=\"attribution\">{}</text>\
                 </binding>\
               </visual>\
             </toast>",
            xml_escape(detail),
            xml_escape(app_name),
        );
        let doc = XmlDocument::new()?;
        doc.LoadXml(&hs(&xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.SetTag(&hs(&format!("fail-{uid:x}")))?;
        toast.SetGroup(&hs(TOAST_GROUP))?;
        self.notifier_for(super::AUMID)?.Show(&toast)?;
        Ok(())
    }

    /// A missing toast is not an error.
    pub fn remove(&mut self, uid: u32) -> AppResult<()> {
        if let Some(o) = &self.overlay {
            o.handle().remove(uid);
        }
        let tag = Self::tag_for(uid);
        let group = self
            .groups
            .remove(&uid)
            .unwrap_or_else(|| TOAST_GROUP.to_string());
        let aumid = self
            .aumids
            .remove(&uid)
            .unwrap_or_else(|| super::AUMID.to_string());
        let history = ToastNotificationManager::History()?;
        let _ = history.RemoveGroupedTagWithId(&hs(&tag), &hs(&group), &hs(&aumid));
        self.live.remove(&uid);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn hide(&mut self, uid: u32) -> AppResult<()> {
        if let Some(toast) = self.live.get(&uid).cloned() {
            let aumid = self
                .aumids
                .get(&uid)
                .cloned()
                .unwrap_or_else(|| super::AUMID.to_string());
            if let Ok(notifier) = self.notifier_for(&aumid) {
                let _ = notifier.Hide(&toast);
            }
        }
        self.remove(uid)
    }

    /// Best effort.
    #[allow(dead_code)]
    pub fn clear_all(&mut self) {
        if let Ok(history) = ToastNotificationManager::History() {
            for (uid, group) in self.groups.iter() {
                let aumid = self
                    .aumids
                    .get(uid)
                    .map(String::as_str)
                    .unwrap_or(super::AUMID);
                let tag = Self::tag_for(*uid);
                let _ = history.RemoveGroupedTagWithId(&hs(&tag), &hs(group), &hs(aumid));
            }
        }
        self.live.clear();
        self.groups.clear();
        self.aumids.clear();
    }

    fn wire_handlers(&self, toast: &ToastNotification, rec: &NotificationRecord) -> AppResult<()> {
        let uid = rec.uid;

        let tx_act = self.tx.clone();
        let activated = TypedEventHandler::<ToastNotification, windows::core::IInspectable>::new(
            move |_sender, args| {
                if let Some(args) = args.as_ref() {
                    if let Ok(act_args) = args.cast::<ToastActivatedEventArgs>() {
                        if let Ok(arg) = act_args.Arguments() {
                            let arg = arg.to_string_lossy();
                            if let Some(action) = parse_action_arg(&arg) {
                                let _ = tx_act.send(ToastInteraction::Activated { uid, action });
                            }
                        }
                    }
                }
                Ok(())
            },
        );
        toast.Activated(&activated)?;

        let tx_dis = self.tx.clone();
        let dismissed = TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(
            move |_sender, args: windows::core::Ref<ToastDismissedEventArgs>| {
                if let Ok(args) = args.ok() {
                    let reason = args
                        .Reason()
                        .map(DismissReason::from_win)
                        .unwrap_or(DismissReason::ApplicationHidden);
                    let _ = tx_dis.send(ToastInteraction::Dismissed { uid, reason });
                }
                Ok(())
            },
        );
        toast.Dismissed(&dismissed)?;

        Ok(())
    }
}

/// A left click does what the toast body does.
fn overlay_card(rec: &NotificationRecord, icon: Option<String>) -> Card {
    let click = if rec.flags.negative_action() && rec.negative_action.non_empty().is_some() {
        ClickAction::Negative
    } else {
        ClickAction::Dismiss
    };
    Card {
        uid: rec.uid,
        app: header_name(rec),
        title: rec.title.non_empty().unwrap_or("").to_string(),
        subtitle: rec.subtitle.non_empty().unwrap_or("").to_string(),
        message: rec.message.non_empty().unwrap_or("").to_string(),
        icon,
        click,
    }
}

fn overlay_interaction(e: OverlayEvent) -> ToastInteraction {
    match e {
        OverlayEvent::Clicked {
            uid,
            action: ClickAction::Negative,
        } => ToastInteraction::Activated {
            uid,
            action: ActionKind::Negative,
        },
        OverlayEvent::Clicked {
            uid,
            action: ClickAction::Dismiss,
        }
        | OverlayEvent::Dismissed { uid } => ToastInteraction::Dismissed {
            uid,
            reason: DismissReason::UserCanceled,
        },
        OverlayEvent::TimedOut { uid } => ToastInteraction::Dismissed {
            uid,
            reason: DismissReason::TimedOut,
        },
    }
}

/// `action=positive&uid=42`.
fn action_arg(uid: u32, action: ActionKind) -> String {
    let a = match action {
        ActionKind::Positive => "positive",
        ActionKind::Negative => "negative",
    };
    format!("action={a}&uid={uid}")
}

fn parse_action_arg(arg: &str) -> Option<ActionKind> {
    for pair in arg.split('&') {
        if let Some(v) = pair.strip_prefix("action=") {
            return match v {
                "positive" => Some(ActionKind::Positive),
                "negative" => Some(ActionKind::Negative),
                _ => None,
            };
        }
    }
    None
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// No app name or icon in the body (they come from the AUMID). The negative
/// action is a body click, except for calls, which keep a Decline button.
pub fn build_toast_xml(
    rec: &NotificationRecord,
    behavior: ToastBehavior,
) -> AppResult<XmlDocument> {
    let mut text_lines = String::new();

    // always emitted, even empty, so the layout is stable
    let title = rec.title.non_empty().unwrap_or("");
    text_lines.push_str(&format!("<text>{}</text>", xml_escape(title)));

    if let Some(sub) = rec.subtitle.non_empty() {
        text_lines.push_str(&format!("<text>{}</text>", xml_escape(sub)));
    }

    if let Some(msg) = rec.message.non_empty() {
        text_lines.push_str(&format!("<text>{}</text>", xml_escape(msg)));
    }

    let is_call = matches!(behavior.scenario, Scenario::IncomingCall);
    let has_negative = rec.flags.negative_action() && rec.negative_action.non_empty().is_some();

    let mut actions = String::new();
    if rec.flags.positive_action() {
        if let Some(label) = rec.positive_action.non_empty() {
            actions.push_str(&format!(
                "<action content=\"{}\" arguments=\"{}\" activationType=\"foreground\"/>",
                xml_escape(label),
                xml_escape(&action_arg(rec.uid, ActionKind::Positive)),
            ));
        }
    }
    // a stray body tap must not decline a call
    if is_call && has_negative {
        if let Some(label) = rec.negative_action.non_empty() {
            actions.push_str(&format!(
                "<action content=\"{}\" arguments=\"{}\" activationType=\"foreground\"/>",
                xml_escape(label),
                xml_escape(&action_arg(rec.uid, ActionKind::Negative)),
            ));
        }
    }
    let actions_block = if actions.is_empty() {
        String::new()
    } else {
        format!("<actions>{actions}</actions>")
    };

    let launch_attr = if has_negative && !is_call {
        format!(
            " launch=\"{}\" activationType=\"foreground\"",
            xml_escape(&action_arg(rec.uid, ActionKind::Negative))
        )
    } else {
        String::new()
    };

    let scenario_attr = behavior
        .scenario
        .as_attr()
        .map(|s| format!(" scenario=\"{s}\""))
        .unwrap_or_default();

    let display_ts = crate::util_time::ancs_date_to_rfc3339(&rec.date.value)
        .map(|t| format!(" displayTimestamp=\"{t}\""))
        .unwrap_or_default();

    let xml = format!(
        "<toast{scenario_attr}{display_ts}{launch_attr}>\
           <visual>\
             <binding template=\"ToastGeneric\">\
               {text_lines}\
             </binding>\
           </visual>\
           {actions_block}\
         </toast>"
    );

    let doc = XmlDocument::new()?;
    doc.LoadXml(&hs(&xml))?;
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_arg_roundtrip() {
        let a = action_arg(42, ActionKind::Positive);
        assert_eq!(parse_action_arg(&a), Some(ActionKind::Positive));
        let n = action_arg(7, ActionKind::Negative);
        assert_eq!(parse_action_arg(&n), Some(ActionKind::Negative));
        assert_eq!(parse_action_arg("garbage"), None);
    }

    #[test]
    fn escapes_xml_special_chars() {
        assert_eq!(xml_escape("a<b>&\"'"), "a&lt;b&gt;&amp;&quot;&apos;");
    }

    #[test]
    fn overlay_card_and_events_follow_the_toast_body() {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x10, 0x04, 0x01, 0x2A, 0x00, 0x00, 0x00,
        ])
        .unwrap();
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 1,
                value: b"Anna".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 3,
                value: b"hi".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 7,
                value: b"Clear".to_vec(),
            },
        ]);
        let c = overlay_card(&rec, None);
        assert_eq!((c.uid, c.click), (42, ClickAction::Negative));
        assert_eq!((c.title.as_str(), c.message.as_str()), ("Anna", "hi"));
        assert!(matches!(
            overlay_interaction(OverlayEvent::Clicked {
                uid: 42,
                action: ClickAction::Negative
            }),
            ToastInteraction::Activated {
                uid: 42,
                action: ActionKind::Negative
            }
        ));
        assert!(matches!(
            overlay_interaction(OverlayEvent::Dismissed { uid: 1 }),
            ToastInteraction::Dismissed {
                reason: DismissReason::UserCanceled,
                ..
            }
        ));
        assert!(matches!(
            overlay_interaction(OverlayEvent::TimedOut { uid: 1 }),
            ToastInteraction::Dismissed {
                reason: DismissReason::TimedOut,
                ..
            }
        ));
        // No negative action: a click only closes the card.
        let ev = crate::ancs::NotificationSourceEvent::parse(&[0, 0, 4, 1, 1, 0, 0, 0]).unwrap();
        let rec = NotificationRecord::from_source(&ev);
        assert_eq!(overlay_card(&rec, None).click, ClickAction::Dismiss);
    }

    #[test]
    fn tag_is_hex() {
        assert_eq!(Toaster::tag_for(255), "ff");
    }

    #[test]
    fn body_has_no_app_logo_or_attribution() {
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x00, 0x04, 0x03, 0x2A, 0x00, 0x00, 0x00,
        ])
        .expect("valid source event");
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 0,
                value: b"com.apple.MobileSMS".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 1,
                value: b"Anna Ho".to_vec(),
            },
        ]);
        let behavior = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::Default,
        };
        let doc = build_toast_xml(&rec, behavior).unwrap();
        let xml = doc.GetXml().unwrap().to_string_lossy();
        assert!(!xml.contains("<image"), "no app-logo image in body: {xml}");
        assert!(
            !xml.contains("attribution"),
            "no attribution line in body: {xml}"
        );
        assert!(xml.contains("Anna Ho"), "title should still show: {xml}");
    }

    #[test]
    fn body_click_launches_negative_and_drops_button() {
        // flags=0x10: negative action; uid=42
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x10, 0x04, 0x01, 0x2A, 0x00, 0x00, 0x00,
        ])
        .expect("valid source event");
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[crate::ancs::RawAttribute {
            id: 7,
            value: b"Clear".to_vec(),
        }]);
        let behavior = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::Default,
        };
        let doc = build_toast_xml(&rec, behavior).unwrap();
        let xml = doc.GetXml().unwrap().to_string_lossy();
        assert!(
            xml.contains("launch=\"action=negative&amp;uid=42\""),
            "body click should carry the negative action: {xml}"
        );
        assert!(
            !xml.contains("<action "),
            "negative button should be dropped: {xml}"
        );
        assert!(
            !xml.contains("<actions>"),
            "no actions block expected: {xml}"
        );
    }

    #[test]
    fn incoming_call_keeps_decline_button_and_no_body_launch() {
        // flags=0x18: positive+negative; category incoming call (1); uid=7
        let ev = crate::ancs::NotificationSourceEvent::parse(&[
            0x00, 0x18, 0x01, 0x01, 0x07, 0x00, 0x00, 0x00,
        ])
        .expect("valid source event");
        let mut rec = NotificationRecord::from_source(&ev);
        rec.apply_attributes(&[
            crate::ancs::RawAttribute {
                id: 6,
                value: b"Answer".to_vec(),
            },
            crate::ancs::RawAttribute {
                id: 7,
                value: b"Decline".to_vec(),
            },
        ]);
        let behavior = ToastBehavior {
            suppress_popup: false,
            scenario: Scenario::IncomingCall,
        };
        let doc = build_toast_xml(&rec, behavior).unwrap();
        let xml = doc.GetXml().unwrap().to_string_lossy();
        assert!(
            !xml.contains("launch="),
            "a call must not clear on body click: {xml}"
        );
        assert!(
            xml.contains("Answer"),
            "call keeps its Answer button: {xml}"
        );
        assert!(
            xml.contains("Decline"),
            "call keeps its Decline button: {xml}"
        );
        assert!(
            xml.contains("action=negative"),
            "Decline button carries the negative arg: {xml}"
        );
    }
}
