//! The setup hold. Until setup is complete (the app derives it live from Windows' records: the
//! iPhone's LE bond and classic pairing), nothing but the setup run may make a Bluetooth
//! connection that can start a pairing: the data link's central, ANCS, HID advertising, HFP. The
//! setup run opens the hold for itself once its one pairing is made, so every later step reuses
//! that bond. Closed at process start until the app has looked.
//!
//! The stale hold ([`set_stale_hold`]) closes it the same way after setup is complete: the iPhone
//! forgot this PC while Windows kept the bond ([`crate::stale`]), so every encrypted connect with
//! the old keys would make the iPhone prompt. It lasts until the clean re-pair's run ends with a
//! new bond (that run opens the hold for itself like setup's).

use std::sync::atomic::{AtomicBool, Ordering};

static COMPLETE: AtomicBool = AtomicBool::new(false);
static SETUP_RUN: AtomicBool = AtomicBool::new(false);
static STALE: AtomicBool = AtomicBool::new(false);

/// The reason shown while held (en.json `statusbar.finishSetupFirst`).
pub fn held_text() -> &'static str {
    i18n::t("statusbar.finishSetupFirst")
}

/// The app's live verdict on setup.
pub fn set_complete(on: bool) {
    let was = COMPLETE.swap(on, Ordering::SeqCst);
    if on && !was {
        crate::retry::kick(crate::retry::Source::Event, "setup complete");
    }
    publish_link(on);
}

/// The link service goes up as soon as the bond may be used, so the phone app can connect.
fn publish_link(on: bool) {
    #[cfg(windows)]
    if on {
        std::thread::spawn(|| {
            if let Err(e) = crate::link_gatt::ensure() {
                crate::btlog::log(serde_json::json!({ "link_gatt": "service", "error": e }));
            }
        });
    }
    #[cfg(not(windows))]
    let _ = on;
}

pub fn complete() -> bool {
    COMPLETE.load(Ordering::SeqCst)
}

/// The setup run made its pairing: its own steps may connect from now until it ends.
pub fn set_setup_run(on: bool) {
    SETUP_RUN.store(on, Ordering::SeqCst);
    publish_link(on);
}

/// The iPhone forgot this PC while Windows kept the bond (`on`), or the clean re-pair made a new
/// bond. Logged on a change.
pub fn set_stale_hold(on: bool) {
    if STALE.swap(on, Ordering::SeqCst) != on {
        crate::btlog::log(serde_json::json!({ "gate": "stale hold", "on": on }));
        if !on {
            crate::retry::kick(crate::retry::Source::Event, "stale hold ended");
        }
    }
}

pub fn stale_hold() -> bool {
    STALE.load(Ordering::SeqCst)
}

pub fn open() -> bool {
    decide(complete() && !stale_hold(), SETUP_RUN.load(Ordering::SeqCst))
}

pub fn decide(complete: bool, setup_run: bool) -> bool {
    complete || setup_run
}

/// Pure: [`open`] with the stale hold.
pub fn decide_with_stale(complete: bool, stale: bool, setup_run: bool) -> bool {
    decide(complete && !stale, setup_run)
}

/// Err([`held_text`]) while held.
pub fn check() -> Result<(), String> {
    if open() {
        Ok(())
    } else {
        Err(held_text().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_until_setup_completes_or_its_run_opens_it() {
        assert!(!decide(false, false));
        assert!(decide(true, false));
        assert!(decide(false, true));
        assert!(!held_text().contains('\u{2014}'));
    }

    #[test]
    fn the_stale_hold_closes_a_complete_setup_until_the_re_pair_runs() {
        assert!(!decide_with_stale(true, true, false), "no encrypted connect with the old keys");
        assert!(decide_with_stale(true, true, true), "the re-pair's run uses its new bond");
        assert!(decide_with_stale(true, false, false));
        assert!(!decide_with_stale(false, false, false));
    }
}
