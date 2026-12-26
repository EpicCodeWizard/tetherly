//! Windows Firewall rules through INetFwPolicy2 (COM). A rule's `Name` here is what
//! `New-NetFirewallRule -DisplayName` sets and what the firewall console shows.

use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::NetworkManagement::WindowsFirewall::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::BSTR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profiles {
    Private,
    /// Private and Public, not Domain (a USB tether can come up as Public).
    PrivatePublic,
    All,
}

/// An inbound allow rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub protocol: Protocol,
    /// `47433` or `47100,47101`.
    pub local_ports: String,
    pub profiles: Profiles,
    /// Only this program, when set.
    pub program: Option<String>,
}

struct Com(bool);
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balanced with a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn with_rules<T>(f: impl FnOnce(&INetFwRules) -> windows::core::Result<T>) -> Result<T, String> {
    // SAFETY: COM is initialised for the call and released after; the policy object is
    // released before CoUninitialize by scope order.
    unsafe {
        let _com = Com(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
        let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("cannot open Windows Firewall: {e}"))?;
        let rules = policy.Rules().map_err(|e| format!("cannot read firewall rules: {e}"))?;
        let r = f(&rules).map_err(|e| format!("firewall: {e}"));
        drop(rules);
        drop(policy);
        r
    }
}

/// A rule with this name exists. Read-only; works without elevation.
pub fn rule_exists(name: &str) -> bool {
    with_rules(|r| Ok(unsafe { r.Item(&BSTR::from(name)) }.is_ok())).unwrap_or(false)
}

/// The program a rule is limited to ("" for any), or None when there is no such rule.
pub fn rule_program(name: &str) -> Option<String> {
    with_rules(|r| {
        Ok(match unsafe { r.Item(&BSTR::from(name)) } {
            Ok(rule) => Some(unsafe { rule.ApplicationName() }.map(|b| b.to_string()).unwrap_or_default()),
            Err(_) => None,
        })
    })
    .ok()
    .flatten()
}

/// Adds the rule. Needs elevation.
pub fn add_rule(rule: &Rule) -> Result<(), String> {
    with_rules(|rules| unsafe {
        let r: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        r.SetName(&BSTR::from(rule.name.as_str()))?;
        r.SetDirection(NET_FW_RULE_DIR_IN)?;
        r.SetAction(NET_FW_ACTION_ALLOW)?;
        r.SetProtocol(match rule.protocol {
            Protocol::Tcp => NET_FW_IP_PROTOCOL_TCP.0,
            Protocol::Udp => NET_FW_IP_PROTOCOL_UDP.0,
        })?;
        r.SetLocalPorts(&BSTR::from(rule.local_ports.as_str()))?;
        r.SetProfiles(match rule.profiles {
            Profiles::Private => NET_FW_PROFILE2_PRIVATE.0,
            Profiles::PrivatePublic => NET_FW_PROFILE2_PRIVATE.0 | NET_FW_PROFILE2_PUBLIC.0,
            Profiles::All => NET_FW_PROFILE2_ALL.0,
        })?;
        if let Some(p) = &rule.program {
            r.SetApplicationName(&BSTR::from(p.as_str()))?;
        }
        r.SetEnabled(VARIANT_TRUE)?;
        rules.Add(&r)
    })
}

/// Removes every rule with this name; how many were removed. Needs elevation.
pub fn remove_rules(name: &str) -> Result<usize, String> {
    with_rules(|rules| {
        let b = BSTR::from(name);
        let mut n = 0;
        // Remove takes one rule per call when several share a name
        while n < 64 && unsafe { rules.Item(&b) }.is_ok() {
            unsafe { rules.Remove(&b)? };
            n += 1;
        }
        Ok(n)
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_rule_is_absent() {
        assert!(!super::rule_exists("tetherly test rule that does not exist"));
        assert!(super::rule_program("tetherly test rule that does not exist").is_none());
    }
}
