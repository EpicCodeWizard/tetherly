//! Link probe setup: inbound firewall rules for tetherly.exe so the phone's half of the probe
//! (phone -> PC directions, and every method where the phone is the client) can reach the PC's
//! listeners. Private and public profiles: eduroam, hotel Wi-Fi and the Mobile hotspot often
//! come up as public. Fixed rule names, no record: uninstall removes those names.
//!
//! The probe runs without the rules; the in column then mostly stays empty and only methods
//! the PC starts (or hole punching) work.

use crate::methods::{DiffPorts, SamePorts};
use tetherly_windows::setup::firewall::{self, Profiles, Protocol, Rule};
use tetherly_windows::setup::{run_steps, Log, Opts, Outcome, SetupReport, Step};

pub const RULE_TCP: &str = "Tetherly link probe (TCP)";
pub const RULE_UDP: &str = "Tetherly link probe (UDP)";
/// WebRTC host candidates use ephemeral UDP ports: any port, this program only.
pub const RULE_RTC: &str = "Tetherly link probe (WebRTC)";
pub const RULES: [&str; 3] = [RULE_TCP, RULE_UDP, RULE_RTC];

pub const FIREWALL: Step = Step { id: "linkprobe-firewall", title: "Firewall rules for the network link probe (private and public networks)", admin: true };
pub const REMOVE_FIREWALL: Step = Step { id: "linkprobe-remove-firewall", title: "Remove the network link probe firewall rules", admin: true };

fn program() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

/// TCP: tcp, tls, ws, wss, http, https, tfo (same network) and tcp (cross network).
pub fn tcp_ports() -> String {
    let s = SamePorts::default();
    let d = DiffPorts::default();
    [s.tcp, s.tls, s.ws, s.wss, s.http, s.https, s.tfo, d.tcp].iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",")
}

/// UDP: udp, quic, multicast, SSDP 1900, WS-Discovery 3702, mDNS 5353 (same network);
/// udp and quic (cross network).
pub fn udp_ports() -> String {
    let s = SamePorts::default();
    let d = DiffPorts::default();
    [s.udp, s.quic, s.mcast, 1900, 3702, 5353, d.udp, d.quic].iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",")
}

pub fn rules(program: &str) -> Vec<Rule> {
    let rule = |name: &str, protocol, ports: String| Rule {
        name: name.into(),
        protocol,
        local_ports: ports,
        profiles: Profiles::PrivatePublic,
        program: Some(program.to_string()),
    };
    vec![rule(RULE_TCP, Protocol::Tcp, tcp_ports()), rule(RULE_UDP, Protocol::Udp, udp_ports()), rule(RULE_RTC, Protocol::Udp, "*".into())]
}

fn rule_ok(name: &str, prog: &str) -> bool {
    firewall::rule_program(name).is_some_and(|p| p.eq_ignore_ascii_case(prog))
}

/// Read-only. Optional items: the probe works without them, with fewer methods.
pub fn check() -> SetupReport {
    let prog = program();
    let mut r = SetupReport::default();
    for (id, rule) in [("linkprobe-firewall-tcp", RULE_TCP), ("linkprobe-firewall-udp", RULE_UDP), ("linkprobe-firewall-webrtc", RULE_RTC)] {
        let (ok, detail) = match firewall::rule_program(rule) {
            Some(p) if p.eq_ignore_ascii_case(&prog) => (true, "present".to_string()),
            Some(p) => (false, format!("present for another program ({p}): run Set up again")),
            None => (false, "missing: the phone cannot open connections to this PC".to_string()),
        };
        r.push(id, rule, ok, false, detail);
    }
    r
}

pub fn needs_admin() -> bool {
    let prog = program();
    !RULES.iter().all(|n| rule_ok(n, &prog))
}

/// Admin. Adds what is missing; a rule left from another exe path is replaced.
pub fn add_firewall_rules(_o: &Opts, log: &Log) -> Outcome {
    let prog = program();
    if prog.is_empty() {
        return Outcome::Failed("cannot tell where tetherly.exe is".into());
    }
    let mut added = Vec::new();
    for rule in rules(&prog) {
        if rule_ok(&rule.name, &prog) {
            continue;
        }
        if firewall::rule_exists(&rule.name) {
            if let Err(e) = firewall::remove_rules(&rule.name) {
                return Outcome::Failed(e);
            }
            log.line(format!("replaced {} (it was for another program)", rule.name));
        }
        if let Err(e) = firewall::add_rule(&rule) {
            return Outcome::Failed(e);
        }
        if !rule_ok(&rule.name, &prog) {
            return Outcome::Failed(format!("the rule {} was not created", rule.name));
        }
        added.push(format!(
            "{} {}",
            match rule.protocol {
                Protocol::Tcp => "TCP",
                Protocol::Udp => "UDP",
            },
            rule.local_ports
        ));
    }
    if added.is_empty() {
        Outcome::AlreadyDone("the link probe rules are present".into())
    } else {
        Outcome::Done(format!("inbound {} for tetherly.exe", added.join("; ")))
    }
}

/// Admin.
pub fn remove_firewall_rules(_o: &Opts, _log: &Log) -> Outcome {
    let mut n = 0;
    for name in RULES {
        match firewall::remove_rules(name) {
            Ok(k) => n += k,
            Err(e) => return Outcome::Failed(e),
        }
    }
    if n == 0 {
        Outcome::AlreadyDone("no link probe rules".into())
    } else {
        Outcome::Done(format!("removed {n} rule(s)"))
    }
}

pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    run_steps(log, true, vec![(&FIREWALL, Box::new(|| add_firewall_rules(o, log)))])
}

pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    run_steps(log, false, vec![(&REMOVE_FIREWALL, Box::new(|| remove_firewall_rules(o, log)))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_shape() {
        let r = rules(r"C:\x\tetherly.exe");
        assert_eq!(r[0].local_ports, "47001,47003,47005,47006,47007,47008,47011,47132");
        assert_eq!(r[1].local_ports, "47002,47004,47010,1900,3702,5353,47131,47133");
        assert_eq!(r[2].local_ports, "*");
        assert!(r.iter().all(|x| x.profiles == Profiles::PrivatePublic && x.program.as_deref() == Some(r"C:\x\tetherly.exe")));
    }

    /// Read-only: never adds or removes a rule.
    #[test]
    fn check_is_read_only() {
        assert_eq!(check().items.len(), 3);
    }
}
