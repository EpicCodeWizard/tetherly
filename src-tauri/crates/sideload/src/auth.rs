//! The real Apple login: Impactor's GrandSlam SRP login with 2FA, then the developer session and
//! the team. Only the account's `adsid` and the Xcode token leave this function; the password
//! stays in memory until the call ends.

use crate::account::{AskFn, Authenticator, CodeAnswer, CodeRequest};
use crate::progress::{CodeMethod, Phone};
use crate::store::SessionTokens;
use plume_core::auth::{Account, TwoFactorAction, TwoFactorMethod, TwoFactorRequest};
use plume_core::developer::DeveloperSession;
use plume_core::AnisetteConfiguration;

pub struct AppleAuth;

impl Authenticator for AppleAuth {
    fn login(&self, apple_id: &str, password: &str, ask: &AskFn) -> Result<SessionTokens, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        rt.block_on(async {
            let (id, pw) = (apple_id.trim().to_string(), password.to_string());
            let tfa = |req: TwoFactorRequest| -> Result<TwoFactorAction, String> {
                let request = CodeRequest {
                    method: match req.method {
                        TwoFactorMethod::Device => CodeMethod::Device,
                        TwoFactorMethod::Sms => CodeMethod::Sms,
                        TwoFactorMethod::Voice => CodeMethod::Voice,
                    },
                    phones: req.trusted_phone_numbers.iter().map(|p| Phone { id: p.id, last_two: p.last_two_digits.clone() }).collect(),
                };
                match ask(request)? {
                    CodeAnswer::Code(c) => Ok(TwoFactorAction::SubmitCode(c.trim().to_string())),
                    CodeAnswer::SendSms(id) => Ok(TwoFactorAction::SendSms(id)),
                    CodeAnswer::SendVoice(id) => Ok(TwoFactorAction::SendVoice(id)),
                    CodeAnswer::Cancel => Err("cancelled".into()),
                }
            };
            let account = Account::login(|| Ok((id.clone(), pw.clone())), tfa, AnisetteConfiguration::default()).await.map_err(|e| format!("{e}"))?;
            let first_name = account.get_name().0;
            let session = DeveloperSession::using_account(account).await.map_err(|e| format!("{e}"))?;
            let teams = session.qh_list_teams().await.map_err(|e| format!("{e}"))?.teams;
            let team = teams.iter().find(|t| t.status == "active").or(teams.first()).ok_or("this Apple ID has no developer team")?;
            Ok(SessionTokens {
                apple_id: id.to_lowercase(),
                adsid: session.adsid().clone(),
                xcode_gs_token: session.xcode_gs_token().clone(),
                team_id: team.team_id.clone(),
                team_name: team.name.clone(),
                first_name,
            })
        })
    }
}
