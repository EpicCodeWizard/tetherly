//! The elevated half of the netsh tier: `tetherly.exe --tool hosted-network netsh-start <token>`
//! and `... netsh-stop`. The name and passphrase come from the hand-over file the token names,
//! so they are on no command line, this process's or netsh's: the passphrase goes through the
//! WLAN service in memory.

use crate::{handoff, netsh, wlan};

pub const VERB_NETSH_START: &str = "netsh-start";
pub const VERB_NETSH_STOP: &str = "netsh-stop";

pub fn netsh_start(token: &str, log: &dyn Fn(&str)) -> Result<(), String> {
    if !handoff::valid_token(token) {
        return Err("not a hand-over token".into());
    }
    let dir = handoff::dir().ok_or("LOCALAPPDATA is not set: no hand-over directory")?;
    let c = handoff::take(&dir, token)?;
    // validate before anything changes: a passphrase the WLAN service would refuse must not
    // leave the SSID rewritten and no network started
    crate::validate_name(&c.name).map_err(|e| e.to_string())?;
    crate::validate_passphrase(&c.password).map_err(|e| e.to_string())?;
    log(&format!("setting the hosted network's name to '{}'", c.name));
    netsh::set_ssid(&c.name)?;
    wlan::set_legacy_passphrase(&c.password)?;
    log("starting the hosted network");
    netsh::start()
}

pub fn netsh_stop(log: &dyn Fn(&str)) -> Result<(), String> {
    log("stopping the hosted network");
    netsh::stop()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_token_touches_nothing() {
        let log = |_: &str| {};
        for t in ["", "..\\..\\x", "ABABABABABABABABABABABABABABABAB", &"a".repeat(33)] {
            assert_eq!(netsh_start(t, &log), Err("not a hand-over token".to_string()), "{t:?}");
        }
    }
}
