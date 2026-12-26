//! How a setup call ended, in names the UI can switch on, and the mapping from the texts of the
//! libraries' errors (Impactor, idevice, lockdownd, installd) to those names.
//!
//! The names reuse `linkprobe` and `reconnect` wording where it applies: `phone_locked`,
//! `apple_service_missing`, `no_cable`, `cancelled`.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The step finished.
    Ok,
    /// No stored session for that Apple ID, or Apple no longer accepts it.
    NeedsSignIn,
    /// Apple said the Apple ID or the password is wrong.
    BadPassword,
    /// The 2FA code was refused or no code was given.
    TwoFactorFailed,
    /// Too many failed sign-ins in a short time; Tetherly waits before asking Apple again.
    TooManyAttempts,
    /// Apple rejected the anisette data or the device registration (-80044, -80045, -80046,
    /// -29003, -29004, -22410, -45061) or every anisette server failed.
    AnisetteRejected,
    /// The Apple ID is blocked from installing: 0xe8008024 or 0xe8008018.
    AccountBanned,
    /// Developer Mode is off on the phone (the app may still be installed).
    NeedsDeveloperMode,
    /// The free account's 10 App IDs per 7 days are used up.
    AppIdLimit,
    /// The phone already holds the 3 apps a free account may have.
    ThreeAppLimit,
    /// The bundle id is registered to another Apple ID.
    BundleIdUnavailable,
    /// No phone on the cable.
    NoCable,
    /// The phone is on the cable but locked or has not trusted this PC.
    PhoneLocked,
    /// Apple's usbmux (Apple Mobile Device Service, 127.0.0.1:27015) is not running or refused the
    /// connection. Installs never go through Tetherly's csmuxd.
    AppleServiceMissing,
    /// No IPA to install (not bundled in this build, not found).
    NoIpa,
    /// Refresh or uninstall: this PC has no record of installing the app on that phone.
    NotInstalled,
    Cancelled,
    /// Anything else; the message says what.
    Failed,
}

impl Outcome {
    pub fn is_ok(self) -> bool {
        self == Outcome::Ok
    }

    /// Suggested UI text (sentence case, no dashes). `Failed` has none: show the message.
    pub fn text(self) -> &'static str {
        match self {
            Outcome::Ok => "Done",
            Outcome::NeedsSignIn => "Sign in with your Apple ID again",
            Outcome::BadPassword => "The Apple ID or password is not right",
            Outcome::TwoFactorFailed => "That verification code did not work. Try again",
            Outcome::AnisetteRejected => "Apple did not accept this PC's device registration. Reset the sign in data and try again",
            Outcome::TooManyAttempts => "Too many failed attempts to sign in. Wait 15 minutes before you try again",
            Outcome::AccountBanned => "Apple has blocked this Apple ID from installing apps on iPhones. Use a different Apple ID",
            Outcome::NeedsDeveloperMode => "Turn on Developer Mode on your iPhone in Settings, Privacy and Security, Developer Mode, then restart it",
            Outcome::AppIdLimit => "This Apple ID has registered too many App IDs this week. Wait a few days or use a different Apple ID",
            Outcome::ThreeAppLimit => "A free Apple ID can have 3 apps on one iPhone. Delete one of your sideloaded apps and try again",
            Outcome::BundleIdUnavailable => "Another Apple ID has already registered this app's identifier. Set bundle_id_mode to team_suffix in sideload.json",
            Outcome::NoCable => "Connect your iPhone with the cable",
            Outcome::PhoneLocked => "Unlock your iPhone and tap Trust",
            Outcome::AppleServiceMissing => "Apple's iPhone service is not running. Open the Apple Devices app (or iTunes) and try again",
            Outcome::NoIpa => "The Tetherly iPhone app is not part of this build",
            Outcome::NotInstalled => "The Tetherly app has not been installed from this PC yet",
            Outcome::Cancelled => "Cancelled",
            Outcome::Failed => "Something went wrong",
        }
    }
}

/// Maps the text of an error (its Display and Debug forms joined) to an outcome. The order is
/// the order of certainty: an account ban is never mistaken for a limit.
pub fn classify(error_text: &str) -> Outcome {
    let t = error_text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| t.contains(n));
    if has(&["e8008024", "e8008018"]) {
        Outcome::AccountBanned
    } else if has(&["-80044", "-80045", "-80046", "-29003", "-29004", "-22410", "-45061", "anisette source error", "anisette not provisioned"]) {
        Outcome::AnisetteRejected
    } else if has(&["-20101", "apple id or password is incorrect", "password is incorrect"]) {
        Outcome::BadPassword
    } else if has(&["bad 2fa code", "verification code is incorrect", "incorrect verification code", "failed to get 2fa code", "failed to get sms 2fa code"]) {
        Outcome::TwoFactorFailed
    } else if (t.contains("app id") || t.contains("appid")) && has(&["maximum", "limit", "cannot create more", "too many", "reached"]) {
        Outcome::AppIdLimit
    } else if has(&["maximum number of apps", "maximum number of installed apps", "free development profile", "free developer profile", "maximum apps"]) {
        Outcome::ThreeAppLimit
    } else if has(&["developer mode"]) {
        Outcome::NeedsDeveloperMode
    } else if (t.contains("app id") || t.contains("identifier")) && has(&["is not available", "already exists", "not available. please enter a different"]) {
        Outcome::BundleIdUnavailable
    } else if has(&["passwordprotected", "pairingdialogresponsepending", "userdeniedpairing", "invalidhostid", "device is locked", "device locked", "not trusted", "trust this computer", "pairing file", "pair record"]) {
        Outcome::PhoneLocked
    } else if has(&["connectionrefused", "connection refused", "10061", "apple mobile device service"]) {
        Outcome::AppleServiceMissing
    } else if has(&["no device", "device not found", "no iphone", "devicenotfound", "device is not connected", "not connected via usb"]) {
        Outcome::NoCable
    } else if has(&["session has expired", "please log in", "invalid session", "not signed in", "authentication failed", "gs token"]) {
        Outcome::NeedsSignIn
    } else {
        Outcome::Failed
    }
}

/// The message for a failed call: the suggested text for a known outcome, else the error itself
/// (first line, trimmed to a UI sized sentence).
pub fn describe(outcome: Outcome, error_text: &str) -> String {
    if outcome == Outcome::Failed {
        let first = error_text.lines().next().unwrap_or("").trim();
        let first: String = first.chars().take(240).collect();
        if first.is_empty() { Outcome::Failed.text().to_string() } else { first }
    } else {
        outcome.text().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_ban_codes() {
        for t in [
            "installation proxy operation failed: ApplicationVerificationFailed 0xe8008024 (profile banned)",
            "Failed to verify code signature: 0xe8008018 (The identity used to sign the executable is no longer valid.)",
            "0xE8008024",
        ] {
            assert_eq!(classify(t), Outcome::AccountBanned, "{t}");
        }
    }

    #[test]
    fn anisette_codes_and_server_failures() {
        assert_eq!(classify("Authentication SRP error -80046: anisette invalid"), Outcome::AnisetteRejected);
        assert_eq!(classify("Authentication SRP error -80045: x"), Outcome::AnisetteRejected);
        assert_eq!(classify("Anisette source error: all 3 servers failed"), Outcome::AnisetteRejected);
        assert_eq!(classify("Authentication SRP error -29004: x"), Outcome::AnisetteRejected);
        assert_eq!(classify("Authentication SRP error -22410: x"), Outcome::AnisetteRejected);
    }

    #[test]
    fn password_and_code_errors() {
        assert_eq!(classify("Authentication SRP error -20101: Your Apple ID or password is incorrect."), Outcome::BadPassword);
        assert_eq!(classify("Bad 2FA code"), Outcome::TwoFactorFailed);
    }

    #[test]
    fn limits() {
        assert_eq!(
            classify("Developer API error 35 (HTTP None): Your maximum App ID limit has been reached. You may create up to 10 App IDs every 7 days. [URL: x]"),
            Outcome::AppIdLimit
        );
        assert_eq!(
            classify("installation proxy operation failed: This device has reached the maximum number of apps for free development profiles"),
            Outcome::ThreeAppLimit
        );
    }

    #[test]
    fn a_ban_wins_over_a_limit_and_anisette_wins_over_the_rest() {
        assert_eq!(classify("0xe8008024 maximum number of apps"), Outcome::AccountBanned);
        assert_eq!(classify("-80045 token session has expired"), Outcome::AnisetteRejected);
    }

    #[test]
    fn developer_mode_bundle_id_and_session() {
        assert_eq!(classify("the app needs Developer Mode"), Outcome::NeedsDeveloperMode);
        assert_eq!(
            classify("Developer API error 35: An App ID with Identifier 'com.x.y' is not available. Please enter a different string."),
            Outcome::BundleIdUnavailable
        );
        assert_eq!(classify("Developer API error 1100: Your session has expired. Please log in."), Outcome::NeedsSignIn);
    }

    #[test]
    fn device_states() {
        assert_eq!(classify("PasswordProtected"), Outcome::PhoneLocked);
        assert_eq!(classify("UserDeniedPairing"), Outcome::PhoneLocked);
        assert_eq!(classify("Socket(Os { code: 10061, kind: ConnectionRefused, message: \"refused\" })"), Outcome::AppleServiceMissing);
        assert_eq!(classify("Device is not connected via USB"), Outcome::NoCable);
    }

    #[test]
    fn unknown_errors_stay_failed_and_keep_their_text() {
        assert_eq!(classify("something odd"), Outcome::Failed);
        assert_eq!(describe(Outcome::Failed, "something odd\nsecond line"), "something odd");
        assert_eq!(describe(Outcome::Failed, ""), "Something went wrong");
        assert_eq!(describe(Outcome::PhoneLocked, "PasswordProtected"), "Unlock your iPhone and tap Trust");
    }

    #[test]
    fn serde_names_match_the_documented_strings() {
        assert_eq!(serde_json::to_string(&Outcome::AccountBanned).unwrap(), "\"account_banned\"");
        assert_eq!(serde_json::to_string(&Outcome::AppleServiceMissing).unwrap(), "\"apple_service_missing\"");
        assert_eq!(serde_json::to_string(&Outcome::PhoneLocked).unwrap(), "\"phone_locked\"");
    }

    #[test]
    fn ui_text_has_no_dashes_or_emoji() {
        for o in [
            Outcome::Ok, Outcome::NeedsSignIn, Outcome::BadPassword, Outcome::TwoFactorFailed, Outcome::TooManyAttempts, Outcome::AnisetteRejected,
            Outcome::AccountBanned, Outcome::NeedsDeveloperMode, Outcome::AppIdLimit, Outcome::ThreeAppLimit,
            Outcome::BundleIdUnavailable, Outcome::NoCable, Outcome::PhoneLocked, Outcome::AppleServiceMissing, Outcome::NoIpa,
            Outcome::NotInstalled, Outcome::Cancelled, Outcome::Failed,
        ] {
            let t = o.text();
            assert!(t.is_ascii() && !t.contains('-'), "{t}");
            assert!(t.chars().next().unwrap().is_uppercase(), "{t}");
        }
    }
}
