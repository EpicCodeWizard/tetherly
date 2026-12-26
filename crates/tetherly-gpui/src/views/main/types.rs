//! The main window's own payloads: Deserialize mirrors of core's Serialize-only types. Every field defaults.

use serde::Deserialize;

/// `pairflow::GrantsView` (`pair_grants`, `pair://grants`).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Grants {
    pub notifications: Option<bool>,
    pub contacts: Option<bool>,
    pub pc_name: String,
}

/// `pair://needed`, the `needed` of `pair_status`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Needed {
    pub needed: bool,
}

/// `pairflow::StepView`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Step {
    pub id: String,
    pub title: String,
    pub sub: bool,
    pub action: Option<String>,
    /// waiting, running, done, needs, skipped
    pub state: String,
    pub detail: Option<String>,
}

/// `pairflow::Progress` (`pair://progress`).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Progress {
    pub running: bool,
    pub finished: bool,
    pub ok: bool,
    pub steps: Vec<Step>,
    pub wired: bool,
    pub upgrade: bool,
    pub bt_forgot: bool,
    pub repair_wait: bool,
    pub repair_hint: Option<String>,
    pub repair_note: Option<String>,
}

/// `pairflow::PairStatus`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PairStatus {
    pub needed: bool,
    pub progress: Progress,
}

/// `pair://remove-progress`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RemoveProgress {
    pub step: u32,
    pub of: u32,
    pub key: String,
}

/// `phonelink://status`, `phonelink_status`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct On {
    pub on: bool,
}

/// `wired::DriverView` (`usb_driver_status`, `usb-driver://status`).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct DriverView {
    pub ask: bool,
    pub store_app: bool,
    pub own_driver: bool,
    pub apple_usbmux: bool,
    pub busy: bool,
    pub note: String,
}

/// `setup_batch::AdminState` (`admin_status`, `admin://status`).
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct AdminState {
    pub missing: Vec<String>,
    pub blocked: Vec<String>,
    /// ran, declined, unavailable, failed
    pub outcome: String,
    pub detail: String,
    pub ask: bool,
    pub busy: bool,
    /// the startup prompt or its batch is under way: the loader stays
    pub pending: bool,
    /// only the session's helper prompt was not granted (nothing missing)
    pub session: bool,
}

impl AdminState {
    /// `needsAdmin`.
    pub fn needs(&self) -> bool {
        !self.missing.is_empty()
    }

    /// The admin modal shows: something is still missing, or the session's prompt was refused.
    pub fn modal(&self) -> bool {
        self.ask && (self.needs() || self.session)
    }
}

/// The body shows the startup loader: until core's checks are done, then through the startup
/// prompt and its batch. Once the cards have shown it never comes back (the ready cap fired
/// before checks that hung).
pub fn shows_loader(ready: bool, admin: Option<&AdminState>, cards_shown: bool) -> bool {
    !cards_shown && (!ready || admin.is_some_and(|a| a.pending))
}

/// `hosted_network::View`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct NetView {
    /// stopped, idle, starting, stopping, advertised, verified
    pub state: String,
    pub probed: Option<String>,
    pub backend: Option<String>,
    pub ssid: String,
    pub host_ipv4: Option<String>,
    pub error: Option<String>,
}

impl NetView {
    pub fn up(&self) -> bool {
        self.state == "advertised" || self.state == "verified"
    }

    pub fn working(&self) -> bool {
        self.state == "starting" || self.state == "stopping"
    }
}

/// `hosted_network::HostedNetworkState`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct NetDetails {
    pub view: NetView,
    pub name: String,
    pub password: String,
    pub qr_svg: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admin(f: impl FnOnce(&mut AdminState)) -> AdminState {
        let mut a = AdminState::default();
        f(&mut a);
        a
    }

    #[test]
    fn the_loader_waits_for_the_checks_then_the_prompt() {
        assert!(shows_loader(false, None, false));
        // no admin step this launch: ready ends it
        assert!(!shows_loader(true, None, false));
        assert!(!shows_loader(true, Some(&AdminState::default()), false));
        // the prompt is up (or its batch runs): no cap
        let waiting = admin(|a| {
            a.pending = true;
            a.busy = true;
            a.missing = vec!["microphone".into()];
        });
        assert!(shows_loader(true, Some(&waiting), false));
        // granted and done, or declined: the cards
        let declined = admin(|a| {
            a.missing = vec!["microphone".into()];
            a.outcome = "declined".into();
            a.ask = true;
        });
        assert!(!shows_loader(true, Some(&declined), false));
    }

    #[test]
    fn once_the_cards_showed_the_loader_stays_gone() {
        let waiting = admin(|a| a.pending = true);
        assert!(!shows_loader(true, Some(&waiting), true));
        assert!(!shows_loader(false, None, true));
    }

    #[test]
    fn the_modal_shows_for_missing_steps_or_a_refused_session_prompt() {
        let missing = |ask| admin(|a| {
            a.missing = vec!["airplay".into()];
            a.ask = ask;
        });
        assert!(missing(true).modal());
        assert!(!missing(false).modal());
        assert!(admin(|a| {
            a.session = true;
            a.ask = true;
        })
        .modal());
        assert!(!admin(|a| a.ask = true).modal());
    }

    #[test]
    fn the_payload_without_the_new_fields_still_reads() {
        let a: AdminState = serde_json::from_str(r#"{"missing":["airplay"],"outcome":"declined","ask":true}"#).unwrap();
        assert!(!a.pending && !a.session && a.modal());
    }
}
