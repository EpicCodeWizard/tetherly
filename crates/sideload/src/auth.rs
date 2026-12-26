//! The real Apple login: Impactor's GrandSlam SRP login with 2FA, then the developer session and
//! the team. What leaves this function is the session (`adsid`, `GsIdmsToken`, `sk`, `c`, the
//! Xcode token and its expiry); the password stays in memory until the call ends. [`AppleAuth`]'s
//! `renew` gets a new Xcode token from that session, without the password.

use crate::account::{AskFn, Authenticator, CodeAnswer, CodeRequest};
use crate::progress::{CodeMethod, Phone};
use crate::store::SessionTokens;
use plume_core::auth::{Account, AppToken, TwoFactorAction, TwoFactorMethod, TwoFactorRequest};
use plume_core::developer::DeveloperSession;
use plume_core::AnisetteConfiguration;

pub struct AppleAuth;

/// Extra sign-in attempts, each on the next anisette server, after GSA keeps answering 503.
const SERVER_RETRIES: usize = 2;

/// GrandSlam codes that mean the device registration is stale or does not match the identity:
/// `-29004` (before the password is checked), `-22410` and `-45061`.
const STALE_CODES: [i64; 3] = [-29004, -22410, -45061];

/// What to do after a failed login.
#[derive(Debug, PartialEq, Eq)]
pub enum AfterFailure {
    /// Delete the registration and sign in once more with a new one.
    ResetAndRetry,
    /// Delete the registration, but do not sign in again on our own: a code was already asked
    /// for, so a new attempt would send the user another one.
    ResetOnly,
    Stop,
}

/// The reset decision: one automatic retry, only for a stale registration, only before any code
/// was asked for. A wrong password or code is never retried.
pub fn after_failure(code: Option<i64>, code_asked: bool, retried: bool) -> AfterFailure {
    match code {
        Some(c) if STALE_CODES.contains(&c) && !code_asked && !retried => AfterFailure::ResetAndRetry,
        Some(c) if STALE_CODES.contains(&c) => AfterFailure::ResetOnly,
        _ => AfterFailure::Stop,
    }
}

impl Authenticator for AppleAuth {
    fn login(&self, apple_id: &str, password: &str, ask: &AskFn) -> Result<SessionTokens, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        rt.block_on(async {
            let (id, pw) = (apple_id.trim().to_string(), password.to_string());
            let asked = std::cell::Cell::new(false);
            let tfa = |req: TwoFactorRequest| -> Result<TwoFactorAction, String> {
                asked.set(true);
                let request = CodeRequest {
                    method: match req.method {
                        TwoFactorMethod::Device => CodeMethod::Device,
                        TwoFactorMethod::Sms => CodeMethod::Sms,
                        TwoFactorMethod::Voice => CodeMethod::Voice,
                    },
                    phones: req.trusted_phone_numbers.iter().map(|p| Phone { id: p.id, last_two: p.last_two_digits.clone() }).collect(),
                    retry: req.retry,
                };
                match ask(request)? {
                    CodeAnswer::Code(c) => Ok(TwoFactorAction::SubmitCode(c.trim().to_string())),
                    CodeAnswer::SendSms(id) => Ok(TwoFactorAction::SendSms(id)),
                    CodeAnswer::SendVoice(id) => Ok(TwoFactorAction::SendVoice(id)),
                    CodeAnswer::Cancel => Err("cancelled".into()),
                }
            };
            // A 503 that outlasts plume_core's retries usually means Apple refuses the headers this
            // anisette server makes, so start again on the next one. Only before any 2FA prompt:
            // after it, a fresh login would send the user a second code.
            // A stale registration (-29004, -22410, -45061) is deleted and the login runs once
            // more on a new one; see `after_failure`.
            let mut tries = 0;
            let mut retried = false;
            let account = loop {
                match Account::login(|| Ok((id.clone(), pw.clone())), &tfa, AnisetteConfiguration::default()).await {
                    Err(plume_core::Error::GeneralHttpError { status: 503, .. }) if !asked.get() && tries < SERVER_RETRIES => {
                        tries += 1;
                        crate::anisette::next_server();
                    }
                    Err(e) => {
                        let code = match &e {
                            plume_core::Error::AuthSrpWithMessage(c, _) => Some(*c),
                            plume_core::Error::AnisetteSource(m) if m.contains("-45061") => Some(-45061),
                            _ => None,
                        };
                        match after_failure(code, asked.get(), retried) {
                            AfterFailure::ResetAndRetry => {
                                retried = true;
                                crate::anisette::reset_last();
                            }
                            AfterFailure::ResetOnly => {
                                crate::anisette::reset_last();
                                return Err(format!("{e} (the device registration was reset; sign in again)"));
                            }
                            AfterFailure::Stop => return Err(format!("{e}")),
                        }
                    }
                    Ok(a) => break a,
                }
            };
            let first_name = account.get_name().0;
            let spd = account.spd.clone().unwrap_or_default();
            let text = |k: &str| spd.get(k).and_then(|v| v.as_string()).unwrap_or_default().to_string();
            let data = |k: &str| spd.get(k).and_then(|v| v.as_data()).map(<[u8]>::to_vec).unwrap_or_default();
            let token = account.get_app_token(XCODE_APP).await.map_err(|e| format!("{e}"))?;
            let session = DeveloperSession::new_with_anisette(text("adsid"), token.auth_token.clone(), account.anisette.clone()).await.map_err(|e| format!("{e}"))?;
            let teams = session.qh_list_teams().await.map_err(|e| format!("{e}"))?.teams;
            let team = teams.iter().find(|t| t.status == "active").or(teams.first()).ok_or("this Apple ID has no developer team")?;
            Ok(SessionTokens {
                apple_id: id.to_lowercase(),
                adsid: session.adsid().clone(),
                xcode_gs_token: token.auth_token.clone(),
                xcode_expires_ms: expiry_ms(&token),
                gs_idms_token: text("GsIdmsToken"),
                sk: data("sk"),
                c: data("c"),
                team_id: team.team_id.clone(),
                team_name: team.name.clone(),
                first_name,
            })
        })
    }

    fn renew(&self, t: &SessionTokens) -> Result<SessionTokens, String> {
        if !t.renewable() {
            return Err("no saved GrandSlam session: session has expired".into());
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        rt.block_on(async {
            let mut account = Account::new(AnisetteConfiguration::default()).await.map_err(|e| format!("{e}"))?;
            // the four SPD fields get_app_token reads; nothing else of the sign-in is needed
            let mut spd = plist::Dictionary::new();
            spd.insert("adsid".into(), plist::Value::String(t.adsid.clone()));
            spd.insert("GsIdmsToken".into(), plist::Value::String(t.gs_idms_token.clone()));
            spd.insert("sk".into(), plist::Value::Data(t.sk.clone()));
            spd.insert("c".into(), plist::Value::Data(t.c.clone()));
            account.spd = Some(spd);
            let token = account.get_app_token(XCODE_APP).await.map_err(renew_error)?;
            Ok(SessionTokens { xcode_gs_token: token.auth_token.clone(), xcode_expires_ms: expiry_ms(&token), ..t.clone() })
        })
    }
}

const XCODE_APP: &str = "com.apple.gs.xcode.auth";

/// The `expiry` GrandSlam gives the app token, in Unix milliseconds; 0 when it gives none.
fn expiry_ms(token: &AppToken) -> i64 {
    let entry = token.app_tokens.get(&token.app).and_then(|v| v.as_dictionary());
    match entry.and_then(|d| d.get("expiry")) {
        Some(plist::Value::Integer(i)) => i.as_signed().unwrap_or(0),
        Some(plist::Value::Real(r)) => *r as i64,
        Some(plist::Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// GrandSlam refusing the saved token (any status code but the anisette ones, which `classify`
/// checks first) means the session is over; a network error does not.
fn renew_error(e: plume_core::Error) -> String {
    match e {
        plume_core::Error::AuthSrpWithMessage(code, m) => format!("Authentication SRP error {code}: {m} (the saved session has expired)"),
        e => format!("{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(expiry: Option<plist::Value>) -> AppToken {
        let mut entry = plist::Dictionary::new();
        entry.insert("token".into(), plist::Value::String("t".into()));
        if let Some(v) = expiry {
            entry.insert("expiry".into(), v);
        }
        let mut all = plist::Dictionary::new();
        all.insert(XCODE_APP.into(), plist::Value::Dictionary(entry));
        AppToken { app_tokens: all, auth_token: "t".into(), app: XCODE_APP.into() }
    }

    #[test]
    fn only_a_stale_registration_is_reset_and_retried_once_before_any_code() {
        for c in [-29004, -22410, -45061] {
            assert_eq!(after_failure(Some(c), false, false), AfterFailure::ResetAndRetry, "{c}");
            assert_eq!(after_failure(Some(c), false, true), AfterFailure::ResetOnly, "{c}: one retry only");
            assert_eq!(after_failure(Some(c), true, false), AfterFailure::ResetOnly, "{c}: no new code unasked");
        }
        // a wrong password, a wrong code, Apple's anisette refusals and network errors stop at once
        for c in [Some(-20101), Some(-21669), Some(-80045), Some(-22406), None] {
            assert_eq!(after_failure(c, false, false), AfterFailure::Stop, "{c:?}");
        }
    }

    #[test]
    fn the_503_and_code_limits_stay_small() {
        use plume_core::auth::account::{gsa_backoff, login::MAX_CODES, GSA_ATTEMPTS};
        assert_eq!(GSA_ATTEMPTS, 6);
        let waits: Vec<u128> = (0..GSA_ATTEMPTS - 1).map(|a| gsa_backoff(a).as_millis()).collect();
        assert_eq!(waits, vec![400, 800, 1600, 3200, 4000]);
        assert_eq!(MAX_CODES, 3);
        assert_eq!(SERVER_RETRIES, 2);
    }

    #[test]
    fn wrong_codes_and_sms_limits_are_told_apart() {
        use plume_core::auth::account::login::is_wrong_code;
        use plume_core::auth::account::two_factor_auth::{sms_refusal, SmsRefusal};
        assert!(is_wrong_code(&plume_core::Error::AuthSrpWithMessage(-21669, "Incorrect verification code".into())));
        assert!(is_wrong_code(&plume_core::Error::Bad2faCode));
        assert!(!is_wrong_code(&plume_core::Error::AuthSrpWithMessage(-20101, "x".into())));
        assert_eq!(sms_refusal(423, r#"{"serviceErrors":[{"code":"-22979"}]}"#), SmsRefusal::KeepCode);
        assert_eq!(sms_refusal(400, "-22981"), SmsRefusal::KeepCode);
        assert_eq!(sms_refusal(403, "<html>"), SmsRefusal::UseDevice);
        assert_eq!(sms_refusal(500, ""), SmsRefusal::Fail);
    }

    #[test]
    fn grandslam_status_parsing_needs_no_unwraps() {
        use plume_core::auth::account::{check_error, resync_data, status_hsc};
        let mut st = plist::Dictionary::new();
        st.insert("hsc".into(), plist::Value::Integer(434.into()));
        st.insert("X-Apple-I-MD-DATA".into(), plist::Value::String("sim".into()));
        let mut res = plist::Dictionary::new();
        res.insert("Status".into(), plist::Value::Dictionary(st.clone()));
        assert!(check_error(&res).is_ok());
        assert_eq!(status_hsc(&res), Some(434));
        assert_eq!(resync_data(&res).as_deref(), Some("sim"));
        st.insert("ec".into(), plist::Value::Integer((-29004).into()));
        res.insert("Status".into(), plist::Value::Dictionary(st));
        assert!(matches!(check_error(&res), Err(plume_core::Error::AuthSrpWithMessage(-29004, _))));
    }

    #[test]
    fn the_expiry_is_read_in_any_form_apple_sends() {
        assert_eq!(expiry_ms(&token(Some(plist::Value::Integer(1_900_000_000_000i64.into())))), 1_900_000_000_000);
        assert_eq!(expiry_ms(&token(Some(plist::Value::String("1900000000000".into())))), 1_900_000_000_000);
        assert_eq!(expiry_ms(&token(None)), 0);
    }

    #[test]
    fn a_refused_token_is_needs_sign_in_but_anisette_and_network_errors_are_not() {
        use crate::outcome::{classify, Outcome};
        assert_eq!(classify(&renew_error(plume_core::Error::AuthSrpWithMessage(-22406, "Unauthorized".into()))), Outcome::NeedsSignIn);
        assert_eq!(classify(&renew_error(plume_core::Error::AuthSrpWithMessage(-80045, "x".into()))), Outcome::AnisetteRejected);
        assert_ne!(classify(&renew_error(plume_core::Error::GeneralHttpError { url: "u".into(), status: 503 })), Outcome::NeedsSignIn);
    }

    #[test]
    fn renewing_without_a_saved_grandslam_session_is_needs_sign_in() {
        let e = AppleAuth.renew(&SessionTokens { adsid: "a".into(), ..Default::default() }).unwrap_err();
        assert_eq!(crate::outcome::classify(&e), crate::outcome::Outcome::NeedsSignIn);
    }
}
