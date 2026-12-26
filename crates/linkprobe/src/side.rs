//! Options of one side of a probe (PC, or the fake phone in tests).

use crate::methods::{DiffPorts, MethodId, SamePorts};
use crate::netinfo::Adapter;
use std::net::{IpAddr, Ipv4Addr};

pub const DEFAULT_STUN: &[&str] = &["stun.l.google.com:19302", "stun.cloudflare.com:3478", "stun1.l.google.com:19302"];

#[derive(Clone, Debug)]
pub struct SideOpts {
    pub same_ports: SamePorts,
    pub diff_ports: DiffPorts,
    /// Replaces the adapter list (tests: a loopback adapter).
    pub adapters: Option<Vec<Adapter>>,
    /// Replaces the local addresses the cross-network candidates come from.
    pub diff_locals: Option<Vec<IpAddr>>,
    /// Bind address of the cross-network listeners (0.0.0.0, or 127.0.0.1 in tests).
    pub diff_bind: IpAddr,
    /// Also listen on [::] for the cross-network set.
    pub diff_v6: bool,
    pub stun_servers: Vec<String>,
    /// NAT-PMP/PCP/UPnP gateway; None: the default route's gateway.
    pub gateway: Option<IpAddr>,
    pub pmp_port: u16,
    /// Ask the router for port mappings (NAT-PMP, PCP, UPnP-IGD), as the script did.
    pub port_mapping: bool,
    /// mDNS advertise and browse (bonjour). Off in tests: it would talk on the real LAN.
    pub mdns: bool,
    /// Broadcast, multicast, SSDP and WS-Discovery sockets.
    pub multicast: bool,
    /// Loopback addresses count as candidates (tests over 127.0.0.1).
    pub loopback: bool,
    /// Only these methods (None: all).
    pub methods: Option<Vec<MethodId>>,
    pub host: String,
}

impl Default for SideOpts {
    fn default() -> Self {
        // a side-by-side test copy (TETHERLY_INSTANCE) keeps off the LAN and the router
        let shared = !tetherly_windows::instance::active();
        SideOpts {
            same_ports: SamePorts::default(),
            diff_ports: DiffPorts::default(),
            adapters: None,
            diff_locals: None,
            diff_bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            diff_v6: true,
            stun_servers: DEFAULT_STUN.iter().map(|s| s.to_string()).collect(),
            gateway: None,
            pmp_port: 5351,
            port_mapping: shared,
            mdns: shared,
            multicast: shared,
            loopback: false,
            methods: None,
            host: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".into()),
        }
    }
}

impl SideOpts {
    pub fn wants(&self, id: &MethodId) -> bool {
        self.methods.as_ref().is_none_or(|m| m.contains(id))
    }

    /// Options for a test over 127.0.0.1: ports from `base` (same) and `base + 20` (diff), no
    /// mDNS, no multicast, no router, STUN only from `stun`.
    pub fn loopback(base: u16, stun: Vec<String>, methods: Option<Vec<MethodId>>, host: &str) -> SideOpts {
        let lo = Adapter {
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            prefix: 8,
            index: 1,
            alias: "Loopback".into(),
            desc: "Loopback".into(),
            ieee80211: false,
            guid: String::new(),
            gateway: None,
        };
        SideOpts {
            same_ports: SamePorts::at(base),
            diff_ports: DiffPorts { udp: base + 20, tcp: base + 21, quic: base + 22 },
            adapters: Some(vec![lo]),
            diff_locals: Some(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            diff_bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            diff_v6: false,
            stun_servers: stun,
            gateway: None,
            pmp_port: 5351,
            port_mapping: false,
            mdns: false,
            multicast: false,
            loopback: true,
            methods,
            host: host.into(),
        }
    }
}
