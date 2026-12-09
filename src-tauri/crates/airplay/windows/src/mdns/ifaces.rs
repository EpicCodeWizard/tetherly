//! Which network adapters the phone can reach. AirPlay is advertised on every adapter that is
//! up and real (Mobile hotspot, Wi-Fi, Ethernet, the iPhone's USB tether), each with its own
//! address, and never on WSL, Hyper-V, VMware, VirtualBox, Docker or VPN adapters, whose
//! addresses the phone cannot reach.

use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Windows Mobile hotspot (Wi-Fi Direct virtual adapter, usually 192.168.137.1).
    Hotspot,
    /// The iPhone's Personal Hotspot over USB (Apple Mobile Device Ethernet).
    AppleUsb,
    Wifi,
    Ethernet,
    /// Hyper-V/WSL, VMware, VirtualBox, Docker: only used when it is the PC's only uplink.
    Virtual,
    Vpn,
    Loopback,
}

impl Kind {
    pub fn usable(self) -> bool {
        matches!(self, Kind::Hotspot | Kind::AppleUsb | Kind::Wifi | Kind::Ethernet)
    }
}

const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_PPP: u32 = 23;
const IF_TYPE_LOOPBACK: u32 = 24;
const IF_TYPE_PROP_VIRTUAL: u32 = 53;
const IF_TYPE_IEEE80211: u32 = 71;
const IF_TYPE_TUNNEL: u32 = 131;

const VPN_WORDS: &[&str] = &[
    "vpn", "wireguard", "wintun", "tap-windows", "tap-win", "openvpn", "tailscale", "zerotier", "anyconnect", "fortinet",
    "forticlient", "juniper", "pangp", "globalprotect", "nordlynx", "proton", "mullvad", "cloudflare warp", "hamachi", "sonicwall",
    "checkpoint", "wan miniport",
];
const VIRTUAL_WORDS: &[&str] =
    &["hyper-v", "vethernet", "wsl", "vmware", "virtualbox", "vbox", "docker", "npcap", "loopback", "kernel debug", "parallels", "qemu"];

/// Pure classification from what GetAdaptersAddresses reports.
pub fn classify(description: &str, friendly: &str, if_type: u32) -> Kind {
    let d = description.to_ascii_lowercase();
    let f = friendly.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| d.contains(w) || f.contains(w));
    if if_type == IF_TYPE_LOOPBACK {
        return Kind::Loopback;
    }
    // the hotspot is a "virtual" adapter by name but carries the phone
    if d.contains("wi-fi direct virtual adapter") {
        return Kind::Hotspot;
    }
    if d.contains("apple mobile device ethernet") {
        return Kind::AppleUsb;
    }
    if has(VPN_WORDS) || matches!(if_type, IF_TYPE_PPP | IF_TYPE_TUNNEL | IF_TYPE_PROP_VIRTUAL) {
        return Kind::Vpn;
    }
    if has(VIRTUAL_WORDS) {
        return Kind::Virtual;
    }
    match if_type {
        IF_TYPE_IEEE80211 => Kind::Wifi,
        IF_TYPE_ETHERNET => Kind::Ethernet,
        _ => Kind::Vpn,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iface {
    pub index: u32,
    pub friendly: String,
    pub description: String,
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub has_gateway: bool,
    pub kind: Kind,
}

/// The adapters to advertise on: every usable one; a virtual one with a gateway only when no
/// usable adapter exists (a Hyper-V external switch carries the real NIC). Link-local
/// addresses only on the Apple USB tether.
pub fn choose(all: &[Iface]) -> Vec<Iface> {
    let ok_addr = |i: &Iface| !i.ip.is_loopback() && !i.ip.is_unspecified() && (!i.ip.is_link_local() || i.kind == Kind::AppleUsb);
    let mut v: Vec<Iface> = all.iter().filter(|i| i.kind.usable() && ok_addr(i)).cloned().collect();
    if v.is_empty() {
        v = all.iter().filter(|i| i.kind == Kind::Virtual && i.has_gateway && ok_addr(i)).cloned().collect();
    }
    v.sort_by_key(|i| (i.kind, i.index));
    v.dedup_by_key(|i| i.ip);
    v
}

/// The interface whose subnet holds `peer` (the phone's address on a control connection).
pub fn on_subnet(all: &[Iface], peer: Ipv4Addr) -> Option<&Iface> {
    all.iter().find(|i| {
        let bits = i.prefix_len.min(32) as u32;
        let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
        u32::from(i.ip) & mask == u32::from(peer) & mask
    })
}

/// Every adapter that is up, with its IPv4 unicast addresses.
pub fn list() -> Vec<Iface> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 32 << 10;
    let mut buf: Vec<u64> = Vec::new();
    let mut out = Vec::new();
    for _ in 0..4 {
        buf.resize((size as usize).div_ceil(8), 0);
        let p = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: the buffer is `size` bytes, 8-byte aligned, as the API asks.
        let r = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(p), &mut size) };
        if r == 111 {
            continue; // ERROR_BUFFER_OVERFLOW: size now holds what is needed
        }
        if r != 0 {
            return out;
        }
        let mut a = p as *const IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: a linked list inside `buf`, valid until buf is freed at the end of the call.
        unsafe {
            while !a.is_null() {
                let ad = &*a;
                a = ad.Next;
                if ad.OperStatus != IfOperStatusUp {
                    continue;
                }
                let friendly = ad.FriendlyName.to_string().unwrap_or_default();
                let description = ad.Description.to_string().unwrap_or_default();
                let kind = classify(&description, &friendly, ad.IfType);
                let has_gateway = !ad.FirstGatewayAddress.is_null();
                let mut u = ad.FirstUnicastAddress;
                while !u.is_null() {
                    let ua = &*u;
                    u = ua.Next;
                    let sa = ua.Address.lpSockaddr;
                    if sa.is_null() || (*sa).sa_family != AF_INET {
                        continue;
                    }
                    let sin = &*(sa as *const SOCKADDR_IN);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                    out.push(Iface {
                        index: ad.Anonymous1.Anonymous.IfIndex,
                        friendly: friendly.clone(),
                        description: description.clone(),
                        ip,
                        prefix_len: ua.OnLinkPrefixLength,
                        has_gateway,
                        kind,
                    });
                }
            }
        }
        return out;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i(desc: &str, friendly: &str, t: u32, ip: [u8; 4], gw: bool) -> Iface {
        Iface { index: ip[3] as u32, friendly: friendly.into(), description: desc.into(), ip: ip.into(), prefix_len: 24, has_gateway: gw, kind: classify(desc, friendly, t) }
    }

    #[test]
    fn classification() {
        assert_eq!(classify("Microsoft Wi-Fi Direct Virtual Adapter #2", "Local Area Connection* 10", 71), Kind::Hotspot);
        assert_eq!(classify("Intel(R) Wi-Fi 6E AX211 160MHz", "Wi-Fi", 71), Kind::Wifi);
        assert_eq!(classify("Realtek PCIe GbE Family Controller", "Ethernet", 6), Kind::Ethernet);
        assert_eq!(classify("Apple Mobile Device Ethernet", "Ethernet 3", 6), Kind::AppleUsb);
        assert_eq!(classify("Hyper-V Virtual Ethernet Adapter", "vEthernet (WSL (Hyper-V firewall))", 6), Kind::Virtual);
        assert_eq!(classify("VMware Virtual Ethernet Adapter for VMnet8", "VMware Network Adapter VMnet8", 6), Kind::Virtual);
        assert_eq!(classify("VirtualBox Host-Only Ethernet Adapter", "Ethernet 2", 6), Kind::Virtual);
        assert_eq!(classify("WireGuard Tunnel", "wg0", 53), Kind::Vpn);
        assert_eq!(classify("Tailscale Tunnel", "Tailscale", 53), Kind::Vpn);
        assert_eq!(classify("TAP-Windows Adapter V9", "OpenVPN TAP", 6), Kind::Vpn);
        assert_eq!(classify("Software Loopback Interface 1", "Loopback Pseudo-Interface 1", 24), Kind::Loopback);
    }

    #[test]
    fn choice_with_many_adapters() {
        let all = vec![
            i("Intel Wi-Fi", "Wi-Fi", 71, [192, 168, 1, 20], true),
            i("Microsoft Wi-Fi Direct Virtual Adapter #2", "Local Area Connection* 10", 71, [192, 168, 137, 1], false),
            i("Hyper-V Virtual Ethernet Adapter", "vEthernet (WSL)", 6, [172, 28, 160, 1], false),
            i("VMware Virtual Ethernet Adapter for VMnet1", "VMnet1", 6, [192, 168, 56, 1], false),
            i("WireGuard Tunnel", "wg0", 53, [10, 6, 0, 2], false),
            i("Intel Ethernet", "Ethernet", 6, [169, 254, 3, 4], false),
        ];
        let c = choose(&all);
        assert_eq!(c.iter().map(|x| x.ip).collect::<Vec<_>>(), vec![Ipv4Addr::new(192, 168, 137, 1), Ipv4Addr::new(192, 168, 1, 20)]);
        assert_eq!(on_subnet(&all, Ipv4Addr::new(192, 168, 137, 77)).unwrap().kind, Kind::Hotspot);
        // only a Hyper-V external switch: used, since it carries the uplink
        let only = vec![i("Hyper-V Virtual Ethernet Adapter #2", "vEthernet (External)", 6, [192, 168, 1, 9], true)];
        assert_eq!(choose(&only).len(), 1);
    }

    #[test]
    fn list_does_not_panic() {
        let all = list();
        for x in &all {
            assert!(!x.ip.is_unspecified());
            eprintln!("{:?} {} ({}) {} gw={}", x.kind, x.friendly, x.description, x.ip, x.has_gateway);
        }
        eprintln!("chosen: {:?}", choose(&all).iter().map(|x| x.ip).collect::<Vec<_>>());
    }
}
