//! USB only: every socket this process holds must be TCP from 127.0.0.1 to the usbmux daemon on
//! 127.0.0.1, or a feature's own loopback server (the microphone's USB/IP server). No other
//! listener, no UDP, no IPv6.

use std::collections::BTreeSet;
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    GetExtendedTcpTable, GetExtendedUdpTable, IP_ADAPTER_ADDRESSES_LH, MIB_TCP6TABLE_OWNER_PID,
    MIB_TCPTABLE_OWNER_PID, MIB_UDP6TABLE_OWNER_PID, MIB_UDPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_ALL, UDP_TABLE_OWNER_PID,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC};

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_BUFFER_OVERFLOW: u32 = 111;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const LISTEN: u32 = 2;
const LOOP_NET: u32 = u32::from_ne_bytes([127, 0, 0, 1]);

/// What a feature may hold.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// The usbmux daemon's port on 127.0.0.1 (Apple's, csmuxd's, or a test fake's).
    pub usbmux_port: u16,
    /// A loopback server of the feature itself (listener and its accepted sockets).
    pub local_server: Option<u16>,
}

impl Policy {
    pub fn new(usbmux_port: u16) -> Self {
        Policy {
            usbmux_port,
            local_server: None,
        }
    }

    pub fn with_local_server(mut self, port: u16) -> Self {
        self.local_server = Some(port);
        self
    }

    fn server_side(port: u16, local: u32, lport: u16, remote: u32, state: u32) -> bool {
        local == LOOP_NET && lport == port && (state == LISTEN || remote == LOOP_NET)
    }

    fn tcp4_allowed(&self, local: u32, lport: u16, remote: u32, rport: u16, state: u32) -> bool {
        let usbmux = state != LISTEN
            && local == LOOP_NET
            && remote == LOOP_NET
            && rport == self.usbmux_port;
        // a test fake moved the daemon off the real ports and stands in for it in this process:
        // its listener and accepted sockets are the daemon's end of the same loopback pairs
        let fake_daemon = !matches!(self.usbmux_port, crate::usbmux::APPLE_PORT | crate::usbmux::CSMUXD_PORT)
            && Self::server_side(self.usbmux_port, local, lport, remote, state);
        let own = self
            .local_server
            .is_some_and(|p| Self::server_side(p, local, lport, remote, state));
        usbmux || fake_daemon || own
    }
}

#[derive(Default, Debug)]
pub struct Snapshot {
    pub sockets: Vec<String>,
    pub violations: Vec<String>,
}

fn ip4(net: u32) -> String {
    let b = net.to_ne_bytes();
    format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
}

fn port(net: u32) -> u16 {
    u16::from_be(net as u16)
}

fn tcp_state(s: u32) -> &'static str {
    match s {
        1 => "CLOSED",
        2 => "LISTEN",
        3 => "SYN_SENT",
        4 => "SYN_RCVD",
        5 => "ESTABLISHED",
        6 => "FIN_WAIT1",
        7 => "FIN_WAIT2",
        8 => "CLOSE_WAIT",
        9 => "CLOSING",
        10 => "LAST_ACK",
        11 => "TIME_WAIT",
        12 => "DELETE_TCB",
        _ => "?",
    }
}

/// The owner-pid table, in a u64 buffer so the row structs are aligned.
fn table(af: u32, tcp: bool) -> Result<Vec<u64>, String> {
    let mut buf = vec![0u64; 8 * 1024];
    for _ in 0..4 {
        let mut size = (buf.len() * 8) as u32;
        let r = unsafe {
            if tcp {
                GetExtendedTcpTable(Some(buf.as_mut_ptr() as _), &mut size, false, af, TCP_TABLE_OWNER_PID_ALL, 0)
            } else {
                GetExtendedUdpTable(Some(buf.as_mut_ptr() as _), &mut size, false, af, UDP_TABLE_OWNER_PID, 0)
            }
        };
        if r == ERROR_INSUFFICIENT_BUFFER {
            buf.resize((size as usize + 4096) / 8, 0);
            continue;
        }
        if r != 0 {
            return Err(format!("Get{}Table failed: {r}", if tcp { "Tcp" } else { "Udp" }));
        }
        return Ok(buf);
    }
    Err("socket table kept growing".into())
}

pub fn snapshot(policy: &Policy) -> Result<Snapshot, String> {
    let mut out = Snapshot::default();
    let pid = std::process::id();
    unsafe {
        let b = table(AF_INET.0 as u32, true)?;
        let t = &*(b.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        for r in std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize) {
            if r.dwOwningPid != pid {
                continue;
            }
            let line = format!(
                "tcp4 {}:{} -> {}:{} {}",
                ip4(r.dwLocalAddr),
                port(r.dwLocalPort),
                ip4(r.dwRemoteAddr),
                port(r.dwRemotePort),
                tcp_state(r.dwState)
            );
            out.sockets.push(line.clone());
            if !policy.tcp4_allowed(
                r.dwLocalAddr,
                port(r.dwLocalPort),
                r.dwRemoteAddr,
                port(r.dwRemotePort),
                r.dwState,
            ) {
                out.violations.push(line);
            }
        }
        let b = table(AF_INET6.0 as u32, true)?;
        let t = &*(b.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
        for r in std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize) {
            if r.dwOwningPid != pid {
                continue;
            }
            let line = format!("tcp6 socket (state {})", tcp_state(r.dwState));
            out.sockets.push(line.clone());
            out.violations.push(line);
        }
        let b = table(AF_INET.0 as u32, false)?;
        let t = &*(b.as_ptr() as *const MIB_UDPTABLE_OWNER_PID);
        for r in std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize) {
            if r.dwOwningPid != pid {
                continue;
            }
            let line = format!("udp4 {}:{}", ip4(r.dwLocalAddr), port(r.dwLocalPort));
            out.sockets.push(line.clone());
            out.violations.push(line);
        }
        let b = table(AF_INET6.0 as u32, false)?;
        let t = &*(b.as_ptr() as *const MIB_UDP6TABLE_OWNER_PID);
        for r in std::slice::from_raw_parts(t.table.as_ptr(), t.dwNumEntries as usize) {
            if r.dwOwningPid != pid {
                continue;
            }
            let line = format!("udp6 port {}", port(r.dwLocalPort));
            out.sockets.push(line.clone());
            out.violations.push(line);
        }
    }
    Ok(out)
}

/// Unique sockets over a run (`--verify-no-network`).
#[derive(Default)]
pub struct Recorder {
    pub seen: BTreeSet<String>,
    pub violations: BTreeSet<String>,
    pub samples: u32,
}

impl Recorder {
    pub fn sample(&mut self, policy: &Policy) {
        match snapshot(policy) {
            Ok(s) => {
                self.samples += 1;
                self.seen.extend(s.sockets);
                self.violations.extend(s.violations);
            }
            Err(e) => {
                self.violations.insert(format!("socket table query failed: {e}"));
            }
        }
    }
}

/// The mirror's `--verify-no-network`: nothing but transient usbmux sockets to csmuxd's port
/// (the mirror always runs on libusb0, served by csmuxd).
pub fn check_no_sockets() -> Result<(), String> {
    let s = snapshot(&Policy::new(crate::usbmux::CSMUXD_PORT))?;
    if s.violations.is_empty() {
        return Ok(());
    }
    let n = |p: &str| s.violations.iter().filter(|v| v.starts_with(p)).count();
    Err(format!(
        "process holds sockets: tcp4 {} tcp6 {} udp4 {} udp6 {}",
        n("tcp4"),
        n("tcp6"),
        n("udp4"),
        n("udp6")
    ))
}

/// Friendly names of the network adapters that are up, loopback excluded.
pub fn active_adapters() -> Vec<String> {
    let mut out = Vec::new();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 * 1024u32;
    let mut buf = vec![0u64; size as usize / 8];
    unsafe {
        let mut r = GetAdaptersAddresses(
            AF_UNSPEC.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut size,
        );
        if r == ERROR_BUFFER_OVERFLOW {
            buf.resize(size as usize / 8 + 1, 0);
            r = GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
        }
        if r != 0 {
            return out;
        }
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let x = &*a;
            if x.IfType != IF_TYPE_SOFTWARE_LOOPBACK && x.OperStatus == IfOperStatusUp {
                out.push(if x.FriendlyName.is_null() {
                    "?".into()
                } else {
                    x.FriendlyName.to_string().unwrap_or_default()
                });
            }
            a = x.Next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LO: u32 = LOOP_NET;
    const LAN: u32 = u32::from_ne_bytes([192, 168, 1, 2]);
    const ESTABLISHED: u32 = 5;
    const M: u16 = crate::usbmux::CSMUXD_PORT;

    #[test]
    fn rules() {
        let p = Policy::new(M);
        assert!(p.tcp4_allowed(LO, 50000, LO, M, ESTABLISHED));
        assert!(!p.tcp4_allowed(LO, M, 0, 0, LISTEN));
        assert!(!p.tcp4_allowed(LAN, 50000, LO, M, ESTABLISHED));
        assert!(!p.tcp4_allowed(LO, 50000, LO, 80, ESTABLISHED));
        let mic = p.with_local_server(3241);
        assert!(mic.tcp4_allowed(LO, 3241, 0, 0, LISTEN));
        assert!(mic.tcp4_allowed(LO, 3241, LO, 50001, ESTABLISHED));
        assert!(!mic.tcp4_allowed(LO, 3241, LAN, 50001, ESTABLISHED));
        // a test fake on another port: its own server side is the daemon's end
        let fake = Policy::new(50123);
        assert!(fake.tcp4_allowed(LO, 50123, 0, 0, LISTEN));
        assert!(fake.tcp4_allowed(LO, 50123, LO, 50200, ESTABLISHED));
        assert!(fake.tcp4_allowed(LO, 50200, LO, 50123, ESTABLISHED));
        assert!(!fake.tcp4_allowed(LO, 50200, LO, M, ESTABLISHED));
    }

    #[test]
    fn snapshot_runs() {
        let s = snapshot(&Policy::new(M)).unwrap();
        assert!(s.sockets.len() >= s.violations.len());
    }
}
