//! Hosted network: a Wi-Fi network on this PC (Wi-Fi Direct legacy AP, else the netsh hosted
//! network) that the phone joins by name and password or by a QR code. Needs no phone link. The
//! row's toggle runs the feature; its commands start and stop the network itself.
//!
//! Events: `hosted-network` (the [`View`] as JSON, no password) on every change. The window reads
//! the name, password and QR code with [`hosted_network_state`].

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hosted_network_windows::api::{self, Backend, ElevatedRun, Elevate, Failure};
use hosted_network_windows::{Credentials, FEATURE, Invalid, Log, handoff, tool};
use serde::Serialize;
use tetherly_windows::Ctx;

use crate::feature::{CommandCall, Feature, Kind, Spec, typed_commands};

pub struct HostedNetwork;

/// The one row, named after the feature.
pub const ROW: &str = FEATURE;
/// The feature event's kind.
pub const EVENT: &str = "hosted-network";

/// How often a running row looks at the network: one the OS took down, an address that came late.
const POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Cmd {
    Start,
    Stop,
    NewPassword,
    Rename(String),
}

fn parse(c: &CommandCall) -> Result<Cmd, String> {
    Ok(match c.id.as_str() {
        "start" => Cmd::Start,
        "stop" => Cmd::Stop,
        "new-password" => Cmd::NewPassword,
        "rename" => Cmd::Rename(c.input.clone().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or("needs a value")?),
        other => return Err(format!("unknown command {other}")),
    })
}

/// What the window shows. `state`: `stopped` (the row is off), `idle`, `starting`, `stopping`,
/// `advertised` (up, no address yet) or `verified` (up, serving addresses). `error` names why
/// the last start or stop failed; the window has the words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct View {
    pub state: &'static str,
    /// What this PC can run, once probed.
    pub probed: Option<Backend>,
    /// What the network runs on.
    pub backend: Option<Backend>,
    pub ssid: String,
    pub host_ipv4: Option<String>,
    pub error: Option<&'static str>,
}

impl Default for View {
    fn default() -> Self {
        View { state: "stopped", probed: None, backend: None, ssid: String::new(), host_ipv4: None, error: None }
    }
}

fn view() -> &'static Mutex<View> {
    static VIEW: Mutex<View> = Mutex::new(View {
        state: "stopped",
        probed: None,
        backend: None,
        ssid: String::new(),
        host_ipv4: None,
        error: None,
    });
    &VIEW
}

fn failure_code(f: &Failure) -> &'static str {
    match f {
        Failure::Invalid(Invalid::PassphraseLength(_) | Invalid::PassphraseNotAscii) => "invalid_password",
        Failure::Invalid(_) => "invalid_name",
        Failure::WifiOff => "wifi_off",
        Failure::HotspotOn => "hotspot_on",
        Failure::Declined => "declined",
        Failure::NoBackend => "no_backend",
    }
}

/// The view from the network's status, with `busy` (`starting`, `stopping`) while one runs.
fn compose(probed: Option<Backend>, status: &api::Status, busy: Option<&'static str>, error: Option<&'static str>) -> View {
    let state = match busy {
        Some(b) => b,
        None if status.advertised && status.host_ipv4.is_some() => "verified",
        None if status.advertised => "advertised",
        None => "idle",
    };
    View {
        state,
        probed,
        backend: status.advertised.then_some(status.backend).flatten(),
        ssid: if status.advertised { status.ssid.clone() } else { String::new() },
        host_ipv4: status.advertised.then(|| status.host_ipv4.clone()).flatten(),
        error,
    }
}

/// Stores `v` and sends it when it changed.
fn publish(ctx: &Ctx, v: View) {
    let mut cur = view().lock().unwrap_or_else(|e| e.into_inner());
    if *cur == v {
        return;
    }
    *cur = v.clone();
    drop(cur);
    ctx.event(EVENT, &serde_json::to_string(&v).unwrap_or_default());
}

fn log_of(ctx: &Ctx) -> Log {
    let ctx = ctx.clone();
    Arc::new(move |l: &str| ctx.out(l))
}

/// `tetherly.exe --tool-log <log> --tool hosted-network <verb> <args..>` elevated and waited for:
/// through the session's elevated helper (its `HostedNetworkStart` / `HostedNetworkStop`), else
/// with its own prompt.
fn elevate() -> Elevate {
    Arc::new(|verb: &str, extra: &[String]| {
        use tetherly_windows::elevate::{DECLINED, can_elevate, is_elevated, run_self_elevated, uac_enabled};
        if !can_elevate(uac_enabled(), is_elevated()) {
            return ElevatedRun::Failed(crate::host::NO_ADMIN_MESSAGE.into());
        }
        let log = crate::host::tool_log_path(FEATURE, verb);
        if let Some(d) = log.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::remove_file(&log);
        let mut args = vec![
            crate::TOOL_LOG_ARG.to_string(),
            log.display().to_string(),
            crate::TOOL_ARG.to_string(),
            FEATURE.to_string(),
            verb.to_string(),
        ];
        args.extend(extra.iter().cloned());
        match run_self_elevated(&args) {
            Ok(DECLINED) => ElevatedRun::Declined,
            Ok(code) => ElevatedRun::Exited(code),
            Err(e) => ElevatedRun::Failed(e),
        }
    })
}

impl Feature for HostedNetwork {
    fn spec(&self) -> Spec {
        Spec::new(FEATURE, i18n::t("settings.featureGroup.network"), Kind::Toggle)
            .variant(ROW, i18n::t("settings.feature.hostedNetwork.label"), i18n::t("settings.feature.hostedNetwork.note"))
            // a stop of the netsh tier may need its elevated step: a quit waits for it rather than
            // leaving the network on the air
            .stop_timeout(Duration::from_secs(75))
            .command("start", i18n::t("settings.feature.hostedNetwork.start"), None)
            .command("stop", i18n::t("settings.feature.hostedNetwork.stop"), None)
            .command("new-password", i18n::t("settings.feature.hostedNetwork.newPassword"), None)
            .command(
                "rename",
                i18n::t("settings.feature.hostedNetwork.rename"),
                Some(i18n::t("settings.feature.hostedNetwork.namePlaceholder")),
            )
    }

    fn run(&self, _variant: &str, ctx: Ctx, commands: Receiver<CommandCall>) -> i32 {
        let log = log_of(&ctx);
        let elevate = elevate();
        // hand-over files a crashed run left behind
        if let Some(d) = handoff::dir() {
            handoff::sweep(&d);
        }
        let probed = Some(api::probe_backend(&log));
        let mut creds = hosted_network_windows::load_credentials();
        let mut error: Option<&'static str> = None;
        ctx.ready(probed.map(Backend::as_str).unwrap_or(""));
        publish(&ctx, compose(probed, &api::current(), None, None));

        let rx = typed_commands(FEATURE, commands, ctx.clone(), parse);
        let start = |creds: &Credentials, error: &mut Option<&'static str>| {
            publish(&ctx, compose(probed, &api::current(), Some("starting"), None));
            *error = api::start(creds, &log, &elevate).err().map(|f| failure_code(&f));
        };
        while !ctx.stop.is_stopped() {
            match rx.recv_timeout(POLL) {
                Ok(Cmd::Start) => start(&creds, &mut error),
                Ok(Cmd::Stop) => {
                    publish(&ctx, compose(probed, &api::current(), Some("stopping"), None));
                    error = (!api::stop(&log, &elevate)).then_some("stop_failed");
                }
                Ok(cmd @ (Cmd::NewPassword | Cmd::Rename(_))) => {
                    let mut next = creds.clone();
                    match cmd {
                        Cmd::Rename(name) => next.name = name,
                        _ => next.password = hosted_network_windows::generate_password(),
                    }
                    if let Err(e) = hosted_network_windows::validate_name(&next.name) {
                        error = Some(failure_code(&Failure::Invalid(e)));
                    } else {
                        if let Err(e) = hosted_network_windows::save_credentials(&next) {
                            ctx.err(&format!("could not save the hosted network's name and password: {e}"));
                        }
                        creds = next;
                        error = None;
                        // a network on the air takes the new name or password at once
                        if api::is_live() {
                            start(&creds, &mut error);
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if api::is_live() && api::current().host_ipv4.is_none() {
                        api::refresh_address();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    ctx.stop.wait_forever();
                    break;
                }
            }
            publish(&ctx, compose(probed, &api::current(), None, error));
        }
        publish(&ctx, compose(probed, &api::current(), Some("stopping"), None));
        if !api::stop(&log, &elevate) {
            ctx.err("the hosted network may still be running");
        }
        publish(&ctx, View::default());
        0
    }

    /// `--tool hosted-network netsh-start <token>` and `netsh-stop`, elevated by the netsh tier.
    fn tool(&self, args: &[String], ctx: Ctx) -> Option<i32> {
        let (verb, rest) = args.split_first()?;
        let sink = Box::new(move |l: &str| ctx.out(l));
        match verb.as_str() {
            tool::VERB_NETSH_START => {
                let (token, rest) = rest.split_first()?;
                Some(tetherly_windows::setup::run_tool(FEATURE, verb, rest, Some(sink), |_, log| {
                    tool::netsh_start(token, &|l| log.line(l))
                }))
            }
            tool::VERB_NETSH_STOP => Some(tetherly_windows::setup::run_tool(FEATURE, verb, rest, Some(sink), |_, log| {
                tool::netsh_stop(&|l| log.line(l))
            })),
            _ => None,
        }
    }
}

/// Everything the window's hosted network dialog shows. Name, password and QR code are empty
/// until the row has run once (it makes and saves them).
#[derive(Debug, Clone, Serialize)]
pub struct HostedNetworkState {
    pub view: View,
    pub name: String,
    pub password: String,
    /// The Wi-Fi join QR code (`WIFI:T:WPA;S:..;P:..;;`) as SVG, dark on white.
    pub qr_svg: String,
}

/// The network's view with the saved name and password and their QR code. The password goes only
/// to a window that asks, never out in an event. Reads only: nothing is made or saved here.
pub async fn hosted_network_state() -> Result<HostedNetworkState, String> {
    crate::rt::spawn_blocking(|| {
        let view = view().lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(c) = hosted_network_windows::saved_credentials() else {
            return Ok(HostedNetworkState { view, name: String::new(), password: String::new(), qr_svg: String::new() });
        };
        let qr_svg = crate::pairflow::qr_svg(&hosted_network_windows::wifi_qr_payload(&c.name, &c.password))?;
        Ok(HostedNetworkState { view, name: c.name, password: c.password, qr_svg })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, input: Option<&str>) -> CommandCall {
        CommandCall { id: id.into(), input: input.map(str::to_string) }
    }

    #[test]
    fn every_row_command_parses() {
        for c in HostedNetwork.spec().commands {
            let input = c.input.map(|_| "Kitchen");
            assert!(parse(&call(c.id, input)).is_ok(), "{}", c.id);
        }
        assert_eq!(parse(&call("rename", Some("  Kitchen  "))).unwrap(), Cmd::Rename("Kitchen".into()));
        assert!(parse(&call("rename", Some("   "))).is_err());
        assert!(parse(&call("rename", None)).is_err());
        assert!(parse(&call("status", None)).is_err());
    }

    #[test]
    fn the_view_says_how_far_the_network_got() {
        let wfd = Some(Backend::WiFiDirect);
        let off = api::Status::default();
        assert_eq!(compose(wfd, &off, None, None).state, "idle");
        assert_eq!(compose(wfd, &off, Some("starting"), None).state, "starting");
        let up = api::Status { backend: wfd, ssid: "Tetherly-ab12".into(), advertised: true, host_ipv4: None };
        let v = compose(wfd, &up, None, None);
        assert_eq!((v.state, v.backend, v.ssid.as_str()), ("advertised", wfd, "Tetherly-ab12"));
        let verified = api::Status { host_ipv4: Some("192.168.137.1".into()), ..up.clone() };
        assert_eq!(compose(wfd, &verified, None, None).state, "verified");
        // a network that is down shows nothing of the last one
        let down = api::Status { advertised: false, ..verified };
        let v = compose(wfd, &down, None, Some("wifi_off"));
        assert_eq!((v.state, v.backend, v.ssid.as_str(), v.host_ipv4, v.error), ("idle", None, "", None, Some("wifi_off")));
    }

    /// The window has words for every code it can get.
    #[test]
    fn every_error_code_has_text() {
        for f in [
            Failure::Invalid(Invalid::PassphraseLength(3)),
            Failure::Invalid(Invalid::NameTooLong),
            Failure::WifiOff,
            Failure::HotspotOn,
            Failure::Declined,
            Failure::NoBackend,
        ] {
            let code = failure_code(&f);
            assert!(i18n::has(&format!("main.hostedNetwork.errors.{code}")), "{code}");
        }
        assert!(i18n::has("main.hostedNetwork.errors.stop_failed"));
        for b in [Backend::WiFiDirect, Backend::NetshLegacy, Backend::Unsupported] {
            assert!(i18n::has(&format!("main.hostedNetwork.backend.{}", b.as_str())), "{b:?}");
        }
        for s in ["stopped", "idle", "starting", "stopping", "advertised", "verified"] {
            assert!(i18n::has(&format!("main.hostedNetwork.states.{s}")), "{s}");
        }
    }

    /// The elevated steps take only a token, and the token names neither the network nor its
    /// password; anything else is not a step.
    #[test]
    fn tool_steps_are_the_two_netsh_verbs() {
        let (ctx, _ctl) = tetherly_windows::Ctx::new(Arc::new(tetherly_windows::StdioHost));
        assert_eq!(HostedNetwork.tool(&crate::features::args(&["netsh-start"]), ctx.clone()), None);
        assert_eq!(HostedNetwork.tool(&crate::features::args(&["setup"]), ctx.clone()), None);
        // a bad token fails before any file or netsh is touched
        assert_eq!(HostedNetwork.tool(&crate::features::args(&["netsh-start", "..\\x"]), ctx), Some(1));
    }
}
