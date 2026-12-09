//! AirPlay setup: inbound firewall rules for tetherly.exe on the receiver's fixed ports, on
//! private and public networks (a USB tether or the Mobile hotspot can come up as public).
//! Without them Windows drops the phone's connections and the receiver never shows up, or
//! stalls after the first frame when UDP timing is blocked. Rules have fixed names, so no
//! record is kept: uninstall removes those names.

use tetherly_windows::setup::firewall::{self, Profiles, Protocol, Rule};
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step, run_steps};

use crate::server::Ports;

pub const RULE_TCP: &str = "Tetherly AirPlay (TCP)";
pub const RULE_UDP: &str = "Tetherly AirPlay (UDP)";
/// Only used when the built-in mDNS responder stands in for Windows' own.
pub const RULE_MDNS: &str = "Tetherly AirPlay discovery";

pub const FIREWALL: Step = Step { id: "firewall", title: "Firewall rules for AirPlay (private and public networks)", admin: true };
pub const REMOVE_FIREWALL: Step = Step { id: "remove-firewall", title: "Remove the AirPlay firewall rules", admin: true };

fn program() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
}

/// The three rules for `program`.
pub fn rules(program: &str) -> Vec<Rule> {
    let p = Ports::default();
    let rule = |name: &str, protocol, ports: String| Rule {
        name: name.into(),
        protocol,
        local_ports: ports,
        profiles: Profiles::PrivatePublic,
        program: Some(program.to_string()),
    };
    vec![
        rule(RULE_TCP, Protocol::Tcp, format!("{},{}", p.rtsp, p.data)),
        rule(RULE_UDP, Protocol::Udp, format!("{},{},{}", p.audio, p.audio_control(), p.timing)),
        rule(RULE_MDNS, Protocol::Udp, "5353".into()),
    ]
}

/// Present and limited to this exe.
fn rule_ok(name: &str, prog: &str) -> bool {
    firewall::rule_program(name).is_some_and(|p| p.eq_ignore_ascii_case(prog))
}

/// Read-only.
pub fn check() -> SetupReport {
    let prog = program();
    let mut r = SetupReport::default();
    for (id, rule) in [("firewall-tcp", RULE_TCP), ("firewall-udp", RULE_UDP), ("firewall-mdns", RULE_MDNS)] {
        let (ok, detail) = match firewall::rule_program(rule) {
            Some(p) if p.eq_ignore_ascii_case(&prog) => (true, "present".to_string()),
            Some(p) => (false, format!("present for another program ({p}): run Set up again")),
            None => (false, "missing: run Set up".to_string()),
        };
        r.push(id, rule, ok, id != "firewall-mdns", detail);
    }
    r
}

pub fn needs_admin() -> bool {
    let prog = program();
    ![RULE_TCP, RULE_UDP, RULE_MDNS].iter().all(|n| rule_ok(n, &prog))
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
        added.push(format!("{} {}", match rule.protocol { Protocol::Tcp => "TCP", Protocol::Udp => "UDP" }, rule.local_ports));
    }
    if added.is_empty() {
        Outcome::AlreadyDone("the AirPlay rules are present".into())
    } else {
        Outcome::Done(format!("inbound {} for tetherly.exe", added.join(", ")))
    }
}

/// Admin.
pub fn remove_firewall_rules(_o: &Opts, _log: &Log) -> Outcome {
    let mut n = 0;
    for name in [RULE_TCP, RULE_UDP, RULE_MDNS] {
        match firewall::remove_rules(name) {
            Ok(k) => n += k,
            Err(e) => return Outcome::Failed(e),
        }
    }
    if n == 0 { Outcome::AlreadyDone("no AirPlay rules".into()) } else { Outcome::Done(format!("removed {n} rule(s)")) }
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
        assert_eq!(r[0].local_ports, "7000,7100");
        assert_eq!(r[1].local_ports, "6000,6001,7011");
        assert_eq!(r[2].local_ports, "5353");
        assert!(r.iter().all(|x| x.profiles == Profiles::PrivatePublic && x.program.as_deref() == Some(r"C:\x\tetherly.exe")));
    }

    /// Read-only: never adds or removes a rule.
    #[test]
    fn check_is_read_only() {
        let r = check();
        assert_eq!(r.items.len(), 3);
    }
}
