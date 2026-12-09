//! The method registry: every method of client2same.py and client2diff.py, with the facts the
//! probe, the measurement and the selection need.

use serde::{Deserialize, Serialize};

/// Which script a method comes from. Both sets always run together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Set {
    Same,
    Diff,
}

impl Set {
    pub fn as_str(self) -> &'static str {
        match self {
            Set::Same => "same",
            Set::Diff => "diff",
        }
    }

    pub fn parse(s: &str) -> Option<Set> {
        match s {
            "same" => Some(Set::Same),
            "diff" => Some(Set::Diff),
            _ => None,
        }
    }
}

/// Who opens the connection for a method's outbound test.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Initiator {
    Both,
    /// Only the phone connects (TLS, QUIC, TFO, LLMNR, NetBIOS: the PC is the server).
    Phone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct MethodInfo {
    pub name: &'static str,
    pub set: Set,
    pub desc: &'static str,
    /// Delivery is reliable and ordered (stream, reliable data channel).
    pub reliable: bool,
    /// Can carry the app's traffic later (ICMP only proves reachability).
    pub selectable: bool,
    pub initiator: Initiator,
}

/// A method's key: name plus set (`webrtc` and `webrtcu` exist in both sets).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MethodId {
    pub set: Set,
    pub name: String,
}

impl MethodId {
    pub fn new(set: Set, name: &str) -> MethodId {
        MethodId { set, name: name.to_string() }
    }

    pub fn info(&self) -> Option<&'static MethodInfo> {
        find(self.set, &self.name)
    }
}

impl std::fmt::Display for MethodId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.set.as_str(), self.name)
    }
}

const fn m(name: &'static str, set: Set, desc: &'static str, reliable: bool, initiator: Initiator) -> MethodInfo {
    MethodInfo { name, set, desc, reliable, selectable: true, initiator }
}

use Initiator::{Both, Phone};
use Set::{Diff, Same};

pub const METHODS: &[MethodInfo] = &[
    // client2same.py, 27 methods, in its order
    m("tcp", Same, "TCP over IPv4", true, Both),
    m("tcp6ll", Same, "TCP over IPv6 link-local (fe80::)", true, Both),
    m("tcp6", Same, "TCP over IPv6 global/ULA", true, Both),
    m("tfo", Same, "TCP Fast Open (iPhone client)", true, Phone),
    m("udp", Same, "UDP unicast IPv4", false, Both),
    m("udp6ll", Same, "UDP unicast IPv6 link-local", false, Both),
    m("udp6", Same, "UDP unicast IPv6 global/ULA", false, Both),
    m("bcast", Same, "UDP limited broadcast 255.255.255.255", false, Both),
    m("dbcast", Same, "UDP subnet-directed broadcast", false, Both),
    m("mcast4", Same, "UDP IPv4 multicast 239.255.77.77", false, Both),
    m("mcast6", Same, "UDP IPv6 link-local multicast ff02::7a7a", false, Both),
    m("bonjour", Same, "mDNS/DNS-SD service discovery -> TCP", true, Both),
    m("mdnsname", Same, "mDNS <host>.local resolution -> TCP", true, Both),
    m("llmnr", Same, "LLMNR name query -> TCP (iPhone asks)", true, Phone),
    m("netbios", Same, "NetBIOS name query -> TCP (iPhone asks)", true, Phone),
    m("ssdp", Same, "SSDP (UPnP) discovery -> TCP", true, Both),
    m("wsd", Same, "WS-Discovery -> TCP", true, Both),
    m("tls", Same, "TLS over TCP, pinned cert (iPhone client)", true, Phone),
    m("http", Same, "HTTP/1.x request/response", true, Both),
    m("https", Same, "HTTPS, pinned cert (iPhone client)", true, Phone),
    m("ws", Same, "WebSocket", true, Both),
    m("wss", Same, "WebSocket over TLS (iPhone client)", true, Phone),
    m("quic", Same, "QUIC stream (iPhone client)", true, Phone),
    m("quicdg", Same, "QUIC DATAGRAM RFC 9221 (iPhone client)", false, Phone),
    m("webrtc", Same, "WebRTC data channel reliable+ordered", true, Both),
    m("webrtcu", Same, "WebRTC data channel unreliable+unordered", false, Both),
    MethodInfo { name: "icmp", set: Same, desc: "ICMP echo payload channel", reliable: false, selectable: false, initiator: Both },
    // client2diff.py, 25 methods, in its order
    m("udp-host", Diff, "UDP to peer's host address", false, Both),
    m("udp-public", Diff, "UDP to peer's public address", false, Both),
    m("udp-overlay", Diff, "UDP to peer's overlay address", false, Both),
    m("udp-ipv6", Diff, "UDP to peer's ipv6 address", false, Both),
    m("udp-teredo", Diff, "UDP to peer's teredo address", false, Both),
    m("udp-srflx", Diff, "UDP hole punch to STUN-mapped address", false, Both),
    m("udp-upnp", Diff, "UDP to UPnP-IGD mapped port", false, Both),
    m("udp-natpmp", Diff, "UDP to NAT-PMP mapped port", false, Both),
    m("udp-pcp", Diff, "UDP to PCP mapped port", false, Both),
    m("udp-predict", Diff, "UDP hole punch with port prediction", false, Both),
    m("udp-birthday", Diff, "UDP birthday-paradox spray (symmetric NAT)", false, Both),
    m("tcp-host", Diff, "TCP to peer's host address", true, Both),
    m("tcp-public", Diff, "TCP to peer's public address", true, Both),
    m("tcp-overlay", Diff, "TCP to peer's overlay address", true, Both),
    m("tcp-ipv6", Diff, "TCP to peer's ipv6 address", true, Both),
    m("tcp-teredo", Diff, "TCP to peer's teredo address", true, Both),
    m("tcp-pp", Diff, "TCP to public IP assuming port-preserving NAT", true, Both),
    m("tcp-upnp", Diff, "TCP to UPnP-IGD mapped port", true, Both),
    m("tcp-natpmp", Diff, "TCP to NAT-PMP mapped port", true, Both),
    m("tcp-pcp", Diff, "TCP to PCP mapped port", true, Both),
    m("tcp-simopen", Diff, "TCP simultaneous open (TCP hole punch)", true, Both),
    m("tcp-lowttl", Diff, "TCP simultaneous open with low-TTL SYN priming (Windows primes)", true, Both),
    m("quic-punch", Diff, "QUIC stream over hole-punched UDP (iPhone client)", true, Phone),
    m("webrtc", Diff, "WebRTC ICE+STUN data channel reliable", true, Both),
    m("webrtcu", Diff, "WebRTC ICE+STUN data channel unreliable", false, Both),
];

pub fn find(set: Set, name: &str) -> Option<&'static MethodInfo> {
    METHODS.iter().find(|x| x.set == set && x.name == name)
}

pub fn all_ids() -> Vec<MethodId> {
    METHODS.iter().map(|x| MethodId::new(x.set, x.name)).collect()
}

/// Ports of the same-network set (both sides; the phone adds bonjour 47009).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamePorts {
    pub tcp: u16,
    pub udp: u16,
    pub tls: u16,
    pub quic: u16,
    pub ws: u16,
    pub wss: u16,
    pub http: u16,
    pub https: u16,
    pub bonjour: u16,
    pub mcast: u16,
    pub tfo: u16,
}

impl Default for SamePorts {
    fn default() -> Self {
        SamePorts {
            tcp: 47001,
            udp: 47002,
            tls: 47003,
            quic: 47004,
            ws: 47005,
            wss: 47006,
            http: 47007,
            https: 47008,
            bonjour: 47009,
            mcast: 47010,
            tfo: 47011,
        }
    }
}

impl SamePorts {
    /// The same layout starting at `base` instead of 47001 (tests).
    pub fn at(base: u16) -> SamePorts {
        SamePorts {
            tcp: base,
            udp: base + 1,
            tls: base + 2,
            quic: base + 3,
            ws: base + 4,
            wss: base + 5,
            http: base + 6,
            https: base + 7,
            bonjour: base + 8,
            mcast: base + 9,
            tfo: base + 10,
        }
    }

    /// The blob's `ports` object, keys as the scripts use them.
    pub fn to_json(&self, with_bonjour: bool) -> serde_json::Value {
        let mut v = serde_json::json!({
            "tcp": self.tcp, "udp": self.udp, "tls": self.tls, "quic": self.quic, "ws": self.ws,
            "wss": self.wss, "http": self.http, "https": self.https, "mcast": self.mcast, "tfo": self.tfo,
        });
        if with_bonjour {
            v["bonjour"] = self.bonjour.into();
        }
        v
    }

    pub fn from_json(v: &serde_json::Value) -> SamePorts {
        let d = SamePorts::default();
        let g = |k: &str, def: u16| v.get(k).and_then(|x| x.as_u64()).map(|x| x as u16).unwrap_or(def);
        SamePorts {
            tcp: g("tcp", d.tcp),
            udp: g("udp", d.udp),
            tls: g("tls", d.tls),
            quic: g("quic", d.quic),
            ws: g("ws", d.ws),
            wss: g("wss", d.wss),
            http: g("http", d.http),
            https: g("https", d.https),
            bonjour: g("bonjour", d.bonjour),
            mcast: g("mcast", d.mcast),
            tfo: g("tfo", d.tfo),
        }
    }
}

/// Ports of the cross-network set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPorts {
    pub udp: u16,
    pub tcp: u16,
    pub quic: u16,
}

impl Default for DiffPorts {
    fn default() -> Self {
        DiffPorts { udp: 47131, tcp: 47132, quic: 47133 }
    }
}

/// Fixed discovery constants of the same-network set.
pub mod consts {
    pub const MCAST4: &str = "239.255.77.77";
    pub const MCAST6: &str = "ff02::7a7a";
    pub const SSDP_GROUP: &str = "239.255.255.250";
    pub const SSDP_PORT: u16 = 1900;
    pub const WSD_PORT: u16 = 3702;
    pub const SSDP_ST: &str = "urn:p2ptest:service:peer:1";
    pub const SVC_TYPE: &str = "_tetherly-link._tcp.local.";
    /// Instance names: the phone's start with this; any other instance of the type is the PC.
    pub const PHONE_INSTANCE: &str = "tetherly-ios";
    pub const ALPN: &[u8] = b"p2ptest";
    pub const SNI: &str = "p2ptest";
    /// usbmux port the phone app listens on for the coordination link.
    pub const COORD_PORT: u16 = 47130;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_matches_the_scripts() {
        assert_eq!(METHODS.iter().filter(|x| x.set == Set::Same).count(), 27);
        assert_eq!(METHODS.iter().filter(|x| x.set == Set::Diff).count(), 25);
        let mut ids = all_ids();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), METHODS.len());
        assert!(!find(Set::Same, "icmp").unwrap().selectable);
        assert!(find(Set::Diff, "webrtc").unwrap().reliable);
    }

    #[test]
    fn ports_json() {
        let p = SamePorts::default();
        let j = p.to_json(false);
        assert_eq!(j["tfo"], 47011);
        assert!(j.get("bonjour").is_none());
        assert_eq!(SamePorts::from_json(&j), p);
        assert_eq!(SamePorts::at(47001), p);
    }
}
