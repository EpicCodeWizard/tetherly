//! `netsh wlan ... hostednetwork`: the legacy tier's own commands, and the English-only readbacks
//! used when the WLAN service does not answer. netsh is started from System32 by full path, with
//! no console window.

use std::os::windows::process::CommandExt;
use std::process::{Command, Output};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn netsh() -> Command {
    let mut c = Command::new(tetherly_windows::setup::sys::system32().join("netsh.exe"));
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

/// Runs `netsh <args>` and waits for it.
pub fn run(args: &[&str]) -> std::io::Result<Output> {
    netsh().args(args).output()
}

/// `netsh wlan set hostednetwork mode=allow ssid=<name>`. Elevated only. The name is one argv
/// entry (std quotes it), which is how netsh reads its `tag=value` tokens.
pub fn set_ssid(name: &str) -> Result<(), String> {
    check("set hostednetwork", run(&["wlan", "set", "hostednetwork", "mode=allow", &format!("ssid={name}")]))
}

/// `netsh wlan start hostednetwork`. Elevated only.
pub fn start() -> Result<(), String> {
    check("start hostednetwork", run(&["wlan", "start", "hostednetwork"]))
}

/// `netsh wlan stop hostednetwork`. Tried unelevated first; elevated when that is refused.
pub fn stop() -> Result<(), String> {
    check("stop hostednetwork", run(&["wlan", "stop", "hostednetwork"]))
}

fn check(what: &str, out: std::io::Result<Output>) -> Result<(), String> {
    let out = out.map_err(|e| format!("could not run netsh wlan {what}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Err(format!(
        "netsh wlan {what} exited with {}: {}",
        out.status.code().unwrap_or(-1),
        text.trim().lines().last().unwrap_or("")
    ))
}

/// "Hosted network supported : Yes" in `netsh wlan show drivers`. `None` when the phrase is not
/// there at all: localized Windows never prints the English phrase, so that is unknown, not a no.
pub fn parse_drivers(text: &str) -> Option<bool> {
    if !text.contains("Hosted network supported") {
        return None;
    }
    Some(text.split("Hosted network supported").skip(1).any(|s| s.trim_start().starts_with(": Yes")))
}

/// "Status : Started" in `netsh wlan show hostednetwork`. English only: on a localized Windows a
/// running hosted network reads as stopped here.
pub fn parse_hostednetwork(text: &str) -> bool {
    text.contains("Status") && text.split("Status").skip(1).any(|s| s.trim_start().starts_with(": Started"))
}

/// Reached only when the WLAN service could not answer whether a driver can host.
pub fn drivers_capable() -> Option<bool> {
    let out = run(&["wlan", "show", "drivers"]).ok()?;
    parse_drivers(&String::from_utf8_lossy(&out.stdout))
}

/// Reached only when the WLAN service could not say whether the legacy network runs.
pub fn hostednetwork_started() -> bool {
    run(&["wlan", "show", "hostednetwork"]).is_ok_and(|out| parse_hostednetwork(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_output_is_read_only_in_english() {
        let yes = "    Radio types supported     : 802.11n 802.11a\r\n    Hosted network supported  : Yes\r\n";
        let no = "    Hosted network supported  : No\r\n";
        assert_eq!(parse_drivers(yes), Some(true));
        assert_eq!(parse_drivers(no), Some(false));
        // two adapters, the second can host
        assert_eq!(parse_drivers(&format!("{no}{yes}")), Some(true));
        // a localized Windows: unknown, not a no
        assert_eq!(parse_drivers("    Gehostetes Netzwerk unterstützt : Ja\r\n"), None);
        assert_eq!(parse_drivers(""), None);
    }

    #[test]
    fn hostednetwork_status_is_read_only_in_english() {
        let started = "Hosted network status\r\n---------------------\r\n    Status                 : Started\r\n";
        let stopped = "Hosted network status\r\n---------------------\r\n    Status                 : Not started\r\n";
        assert!(parse_hostednetwork(started));
        assert!(!parse_hostednetwork(stopped));
        assert!(!parse_hostednetwork(""));
    }

    #[test]
    fn netsh_comes_from_system32() {
        let c = netsh();
        let p = std::path::Path::new(c.get_program());
        assert!(p.is_absolute(), "{p:?}");
        assert!(p.ends_with("netsh.exe"));
    }
}
