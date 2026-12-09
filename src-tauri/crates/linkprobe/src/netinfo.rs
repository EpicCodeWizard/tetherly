//! Local adapters, the shared-subnet choice, interface pinning and the network identity, all
//! through Win32 APIs (the scripts used PowerShell and `route print`).

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// One local address with its adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Adapter {
    pub ip: IpAddr,
    pub prefix: u8,
    /// IPv4 or IPv6 interface index (they are the same on current Windows).
    pub index: u32,
    pub alias: String,
    pub desc: String,
    /// IF_TYPE_IEEE80211 (Wi-Fi, Wi-Fi Direct virtual adapters included).
    pub ieee80211: bool,
    /// `{GUID}` adapter name, matches the WLAN interface GUID.
    pub guid: String,
    pub gateway: Option<IpAddr>,
}

impl Adapter {
    /// The PC's own Mobile hotspot and Wi-Fi Direct sit on these virtual adapters.
    pub fn is_wifi_direct(&self) -> bool {
        self.desc.to_ascii_lowercase().contains("wi-fi direct")
    }

    pub fn is_wifi(&self) -> bool {
        self.ieee80211 && !self.is_wifi_direct()
    }

    /// Label for results, as the script printed it: `if Wi-Fi wifi 192.168.1.20`.
    pub fn tag(&self) -> String {
        let kind = if self.is_wifi() {
            "wifi"
        } else if self.is_wifi_direct() {
            "wifi hotspot"
        } else if self.ip.is_loopback() {
            "loopback"
        } else {
            "other media"
        };
        format!("if {} {} {}", self.alias, kind, self.ip)
    }

    pub fn netmask_v4(&self) -> Option<Ipv4Addr> {
        match self.ip {
            IpAddr::V4(_) => Some(prefix_mask(self.prefix)),
            IpAddr::V6(_) => None,
        }
    }
}

pub fn prefix_mask(prefix: u8) -> Ipv4Addr {
    let p = prefix.min(32) as u32;
    Ipv4Addr::from(if p == 0 { 0 } else { u32::MAX << (32 - p) })
}

pub fn mask_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).count_ones() as u8
}

pub fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u8) -> bool {
    let m = u32::from(prefix_mask(prefix));
    u32::from(a) & m == u32::from(b) & m
}

pub fn broadcast_of(ip: Ipv4Addr, prefix: u8) -> Option<Ipv4Addr> {
    (prefix < 31).then(|| Ipv4Addr::from(u32::from(ip) | !u32::from(prefix_mask(prefix))))
}

pub fn is_link_local6(a: &Ipv6Addr) -> bool {
    a.segments()[0] & 0xffc0 == 0xfe80
}

/// The local IPv4 on the phone's Wi-Fi subnet: Wi-Fi adapters first, other media next, the
/// Wi-Fi Direct virtual adapter (the PC's Mobile hotspot) last; longer prefix wins a tie.
pub fn pick_shared<'a>(table: &'a [Adapter], peer_ips: &[Ipv4Addr]) -> Option<&'a Adapter> {
    let mut hits: Vec<(u8, i32, String, &Adapter)> = Vec::new();
    for r in table {
        let IpAddr::V4(ip) = r.ip else { continue };
        if peer_ips.iter().any(|p| same_subnet(ip, *p, r.prefix)) {
            let rank = if r.is_wifi() {
                0
            } else if r.is_wifi_direct() {
                2
            } else {
                1
            };
            hits.push((rank, -(r.prefix as i32), ip.to_string(), r));
        }
    }
    hits.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    hits.first().map(|h| h.3)
}

/// Why the phone and the PC count as being on the same network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedHow {
    /// A shared IPv4 subnet (the script's rule).
    V4Subnet,
    /// The same IPv6 /64 (campus Wi-Fi gives separate IPv4 subnets but one /64, or none).
    V6Prefix64,
    /// Both have a global IPv6 address: a direct routed path is likely, and the probe will say.
    V6Route,
    /// Both are on Wi-Fi with no better evidence; the methods themselves decide.
    WifiFallback,
    /// The phone has local addresses but nothing above matched (a PC on Ethernet, say, in another
    /// subnet of the same site): the set runs on the PC's main adapter and the methods decide, so
    /// the combined run stays as exhaustive as either set alone.
    AnyAdapter,
}

impl SharedHow {
    pub fn text(self) -> &'static str {
        match self {
            SharedHow::V4Subnet => "shared IPv4 subnet",
            SharedHow::V6Prefix64 => "same IPv6 /64",
            SharedHow::V6Route => "both sides have global IPv6, direct route assumed",
            SharedHow::WifiFallback => "both on Wi-Fi",
            SharedHow::AnyAdapter => "no shared subnet found, trying anyway on the main adapter",
        }
    }
}

pub fn same_prefix64(a: &Ipv6Addr, b: &Ipv6Addr) -> bool {
    a.segments()[..4] == b.segments()[..4]
}

fn is_global6(a: &Ipv6Addr) -> bool {
    matches!(v6type(*a), Some("ipv6"))
}

/// The local adapter for the same-network set. IPv4 subnet first, then IPv6 (same /64, then any
/// global route), then the Wi-Fi adapter when the phone is on Wi-Fi too, then any other adapter
/// with a routable IPv4 (so the set is never skipped while the phone has a local address; only a
/// phone with none, on cellular alone, leaves nothing to aim at). The PC's own hotspot
/// adapter (Wi-Fi Direct) is chosen only by a real shared subnet, never as a fallback. The
/// returned adapter is IPv4 when its interface has one (the sockets bind on it), else IPv6.
pub fn pick_shared_any<'a>(table: &'a [Adapter], peer4: &[Ipv4Addr], peer6: &[Ipv6Addr], phone_on_wifi: bool) -> Option<(&'a Adapter, SharedHow)> {
    if let Some(a) = pick_shared(table, peer4) {
        return Some((a, SharedHow::V4Subnet));
    }
    let eligible = |a: &Adapter| !a.ip.is_loopback() && !a.is_wifi_direct();
    let with_v4 = |idx: u32| table.iter().find(|a| a.ip.is_ipv4() && a.index == idx && eligible(a) && !matches!(a.ip, IpAddr::V4(x) if x.is_link_local()));
    let mut by64: Vec<&Adapter> = Vec::new();
    let mut by_global: Vec<&Adapter> = Vec::new();
    for r in table.iter().filter(|a| eligible(a)) {
        let IpAddr::V6(ip) = r.ip else { continue };
        if !is_global6(&ip) && !(v6type(ip) == Some("host")) {
            continue;
        }
        if peer6.iter().any(|p| same_prefix64(&ip, p)) {
            by64.push(r);
        } else if peer6.iter().any(is_global6) && is_global6(&ip) {
            by_global.push(r);
        }
    }
    let rank = |a: &&Adapter| (!a.is_wifi(), a.index);
    by64.sort_by_key(rank);
    by_global.sort_by_key(rank);
    for (v, how) in [(by64, SharedHow::V6Prefix64), (by_global, SharedHow::V6Route)] {
        if let Some(r) = v.first() {
            return Some((with_v4(r.index).unwrap_or(r), how));
        }
    }
    if phone_on_wifi {
        let w = table.iter().filter(|a| a.is_wifi() && a.ip.is_ipv4() && !matches!(a.ip, IpAddr::V4(x) if x.is_link_local())).min_by_key(|a| a.index);
        if let Some(w) = w {
            return Some((w, SharedHow::WifiFallback));
        }
        let any = table
            .iter()
            .filter(|a| eligible(a) && a.ip.is_ipv4() && !matches!(a.ip, IpAddr::V4(x) if x.is_link_local()))
            .min_by_key(|a| a.index);
        if let Some(a) = any {
            return Some((a, SharedHow::AnyAdapter));
        }
    }
    None
}

/// The script's candidate types for IPv4.
pub fn v4type(ip: Ipv4Addr) -> &'static str {
    let o = ip.octets();
    if o[0] == 100 && (64..128).contains(&o[1]) {
        "overlay"
    } else if ip.is_private() || ip.is_link_local() || ip.is_loopback() {
        "host"
    } else {
        "public"
    }
}

/// The script's candidate types for IPv6 (None: link-local or loopback, not a candidate).
pub fn v6type(ip: Ipv6Addr) -> Option<&'static str> {
    let s = ip.segments();
    if is_link_local6(&ip) || ip.is_loopback() {
        None
    } else if s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0 {
        Some("overlay")
    } else if s[0] == 0x2001 && s[1] == 0 {
        Some("teredo")
    } else if s[0] & 0xfe00 == 0xfc00 {
        Some("host")
    } else {
        Some("ipv6")
    }
}

/// SHA-256 of a MAC address (lower case, colon separated), first 16 bytes as hex. What is kept
/// of a gateway's MAC: enough to tell routers apart, nothing that names the hardware.
pub fn hash_mac(mac: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(format!("tetherly-gateway-v1|{}", mac.to_ascii_lowercase()).as_bytes());
    d[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// `192.168.1.0/24` for an IPv4 address and prefix.
pub fn subnet_of(ip: Ipv4Addr, prefix: u8) -> String {
    let n = u32::from(ip) & u32::from(prefix_mask(prefix));
    format!("{}/{}", Ipv4Addr::from(n), prefix.min(32))
}

/// What the network looked like when the link was chosen; compared on the next start.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkIdentity {
    pub ssid: Option<String>,
    pub gateway: Option<String>,
    /// SHA-256 digest ([`hash_mac`]) of the gateway's MAC: the raw MAC is never stored. Files
    /// from before profiles hold the raw MAC under `gateway_mac`; the migration hashes it.
    #[serde(alias = "gateway_mac")]
    pub gateway_hash: Option<String>,
    pub local_ip: Option<String>,
    pub if_alias: Option<String>,
}

impl NetworkIdentity {
    /// Same network: the gateway MAC hash matches when both have one, else the SSID, else the
    /// gateway address.
    pub fn same_network(&self, other: &NetworkIdentity) -> bool {
        if let (Some(a), Some(b)) = (&self.gateway_hash, &other.gateway_hash) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (&self.ssid, &other.ssid) {
            return a == b;
        }
        match (&self.gateway, &other.gateway) {
            (Some(a), Some(b)) => a == b,
            _ => self.local_ip == other.local_ip,
        }
    }
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::*;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::NetworkManagement::WiFi::*;
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_INET};

    unsafe fn sockaddr_ip(sa: *const SOCKADDR) -> Option<IpAddr> {
        if sa.is_null() {
            return None;
        }
        let fam = unsafe { (*sa).sa_family };
        let p = sa as *const u8;
        if fam == AF_INET {
            let mut b = [0u8; 4];
            unsafe { std::ptr::copy_nonoverlapping(p.add(4), b.as_mut_ptr(), 4) };
            Some(IpAddr::V4(Ipv4Addr::from(b)))
        } else if fam == AF_INET6 {
            let mut b = [0u8; 16];
            unsafe { std::ptr::copy_nonoverlapping(p.add(8), b.as_mut_ptr(), 16) };
            Some(IpAddr::V6(Ipv6Addr::from(b)))
        } else {
            None
        }
    }

    unsafe fn wide(p: windows::core::PWSTR) -> String {
        if p.is_null() {
            String::new()
        } else {
            unsafe { p.to_string() }.unwrap_or_default()
        }
    }

    /// Every unicast address of every adapter that is up, loopback excluded.
    pub fn adapters() -> Vec<Adapter> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 32 * 1024;
        let mut buf: Vec<u64> = Vec::new();
        for _ in 0..4 {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            // SAFETY: buf is at least `size` bytes and 8-aligned.
            let r = unsafe {
                GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size)
            };
            if r == 0 {
                break;
            }
            if r != 111 {
                return Vec::new();
            }
        }
        let mut out = Vec::new();
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: walking the linked list GetAdaptersAddresses filled inside buf.
        unsafe {
            while !p.is_null() {
                let a = &*p;
                p = a.Next;
                if a.OperStatus != IfOperStatusUp {
                    continue;
                }
                let alias = wide(a.FriendlyName);
                let desc = wide(a.Description);
                let guid = a.AdapterName.to_string().unwrap_or_default();
                let index = a.Anonymous1.Anonymous.IfIndex;
                let ieee80211 = a.IfType == 71;
                let mut gw4 = None;
                let mut g = a.FirstGatewayAddress;
                while !g.is_null() {
                    if let Some(ip) = sockaddr_ip((*g).Address.lpSockaddr) {
                        if ip.is_ipv4() && gw4.is_none() {
                            gw4 = Some(ip);
                        }
                    }
                    g = (*g).Next;
                }
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() {
                    let ua = &*u;
                    u = ua.Next;
                    let Some(ip) = sockaddr_ip(ua.Address.lpSockaddr) else { continue };
                    if ip.is_loopback() {
                        continue;
                    }
                    out.push(Adapter {
                        ip,
                        prefix: ua.OnLinkPrefixLength,
                        index: if ip.is_ipv6() && a.Ipv6IfIndex != 0 { a.Ipv6IfIndex } else { index },
                        alias: alias.clone(),
                        desc: desc.clone(),
                        ieee80211,
                        guid: guid.clone(),
                        gateway: gw4,
                    });
                }
            }
        }
        out
    }

    /// The gateway's MAC from the neighbor table (ARP if not cached).
    pub fn neighbor_mac(ip: Ipv4Addr, if_index: u32) -> Option<String> {
        let mut row = MIB_IPNET_ROW2::default();
        let mut inet = SOCKADDR_INET::default();
        inet.Ipv4.sin_family = AF_INET;
        inet.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
        row.Address = inet;
        row.InterfaceIndex = if_index;
        // SAFETY: row is a valid MIB_IPNET_ROW2 with address and index set.
        let mut ok = unsafe { GetIpNetEntry2(&mut row) }.is_ok() && row.PhysicalAddressLength == 6;
        if !ok {
            ok = unsafe { ResolveIpNetEntry2(&mut row, None) }.is_ok() && row.PhysicalAddressLength == 6;
        }
        ok.then(|| row.PhysicalAddress[..6].iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"))
    }

    pub fn guid_str(g: &windows::core::GUID) -> String {
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            g.data1, g.data2, g.data3, g.data4[0], g.data4[1], g.data4[2], g.data4[3], g.data4[4], g.data4[5], g.data4[6], g.data4[7]
        )
    }

    /// The WLAN API, looked up in System32 at run time: wlanapi.dll is missing on Windows
    /// Server without the Wireless LAN Service feature, and a static import would stop the whole
    /// exe from starting there. Windows Vista or later (client version 2); Windows 10 1809 has it.
    struct Wlan {
        open: unsafe extern "system" fn(u32, *const core::ffi::c_void, *mut u32, *mut HANDLE) -> u32,
        enum_if: unsafe extern "system" fn(HANDLE, *const core::ffi::c_void, *mut *mut WLAN_INTERFACE_INFO_LIST) -> u32,
        query: unsafe extern "system" fn(
            HANDLE,
            *const windows::core::GUID,
            WLAN_INTF_OPCODE,
            *const core::ffi::c_void,
            *mut u32,
            *mut *mut core::ffi::c_void,
            *mut WLAN_OPCODE_VALUE_TYPE,
        ) -> u32,
        free: unsafe extern "system" fn(*const core::ffi::c_void),
        close: unsafe extern "system" fn(HANDLE, *const core::ffi::c_void) -> u32,
    }

    #[allow(clippy::missing_transmute_annotations)]
    fn wlan() -> Option<&'static Wlan> {
        use windows::core::{s, w};
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
        static W: std::sync::OnceLock<Option<Wlan>> = std::sync::OnceLock::new();
        W.get_or_init(|| {
            // SAFETY: System32 only; every symbol is cast to its documented signature.
            unsafe {
                let m = LoadLibraryExW(w!("wlanapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
                Some(Wlan {
                    open: std::mem::transmute(GetProcAddress(m, s!("WlanOpenHandle"))?),
                    enum_if: std::mem::transmute(GetProcAddress(m, s!("WlanEnumInterfaces"))?),
                    query: std::mem::transmute(GetProcAddress(m, s!("WlanQueryInterface"))?),
                    free: std::mem::transmute(GetProcAddress(m, s!("WlanFreeMemory"))?),
                    close: std::mem::transmute(GetProcAddress(m, s!("WlanCloseHandle"))?),
                })
            }
        })
        .as_ref()
    }

    /// SSID of the WLAN interface with this adapter GUID. None when not connected, no WLAN
    /// service, or Windows withholds it (location permission).
    pub fn ssid_of(adapter_guid: &str) -> Option<String> {
        let w = wlan()?;
        let mut ver = 0u32;
        let mut h = HANDLE::default();
        // SAFETY: plain WLAN API calls; every buffer is freed with WlanFreeMemory.
        unsafe {
            if (w.open)(2, std::ptr::null(), &mut ver, &mut h) != 0 {
                return None;
            }
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            let mut res = None;
            if (w.enum_if)(h, std::ptr::null(), &mut list) == 0 && !list.is_null() {
                let n = (*list).dwNumberOfItems as usize;
                let items = std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), n);
                for it in items {
                    if !guid_str(&it.InterfaceGuid).eq_ignore_ascii_case(adapter_guid) {
                        continue;
                    }
                    let mut size = 0u32;
                    let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
                    if (w.query)(h, &it.InterfaceGuid, wlan_intf_opcode_current_connection, std::ptr::null(), &mut size, &mut data, std::ptr::null_mut()) == 0
                        && !data.is_null()
                    {
                        let c = &*(data as *const WLAN_CONNECTION_ATTRIBUTES);
                        let s = &c.wlanAssociationAttributes.dot11Ssid;
                        let len = (s.uSSIDLength as usize).min(32);
                        if len > 0 {
                            res = Some(String::from_utf8_lossy(&s.ucSSID[..len]).into_owned());
                        }
                        (w.free)(data);
                    }
                }
                (w.free)(list as *const _);
            }
            (w.close)(h, std::ptr::null());
            res
        }
    }

    /// The identity of the network an adapter is on.
    pub fn identity_of(a: &Adapter) -> NetworkIdentity {
        let gw = a.gateway;
        NetworkIdentity {
            ssid: if a.ieee80211 { ssid_of(&a.guid) } else { None },
            gateway: gw.map(|g| g.to_string()),
            gateway_hash: match gw {
                Some(IpAddr::V4(g)) => neighbor_mac(g, a.index).map(|m| hash_mac(&m)),
                _ => None,
            },
            local_ip: Some(a.ip.to_string()),
            if_alias: Some(a.alias.clone()),
        }
    }

    /// The adapter that holds the default IPv4 route with the lowest metric; the PC's
    /// network identity for the cross-network set.
    pub fn primary_adapter(table: &[Adapter]) -> Option<Adapter> {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        // connect() on UDP only picks a route; nothing is sent
        probe.connect("192.0.2.1:9").ok()?;
        let ip = probe.local_addr().ok()?.ip();
        table.iter().find(|a| a.ip == ip).cloned()
    }

    // ------------------------------------------------------------------ socket options

    use windows::Win32::Networking::WinSock::{setsockopt, SOCKET};

    pub const IP_UNICAST_IF: i32 = 31;
    pub const IPV6_UNICAST_IF: i32 = 31;
    pub const TCP_FASTOPEN: i32 = 15;
    const IPPROTO_IP: i32 = 0;
    const IPPROTO_IPV6: i32 = 41;
    const IPPROTO_TCP: i32 = 6;

    fn set_int(raw: u64, level: i32, name: i32, v: u32) -> std::io::Result<()> {
        // SAFETY: an int option on a socket handle the caller owns.
        let r = unsafe { setsockopt(SOCKET(raw as usize), level, name, Some(&v.to_ne_bytes())) };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Pins a socket's sends to one interface (no admin needed). IPv4 takes the index in
    /// network byte order.
    pub fn pin_iface(s: &impl std::os::windows::io::AsRawSocket, v6: bool, index: u32) -> std::io::Result<()> {
        if v6 {
            set_int(s.as_raw_socket(), IPPROTO_IPV6, IPV6_UNICAST_IF, index)
        } else {
            set_int(s.as_raw_socket(), IPPROTO_IP, IP_UNICAST_IF, index.to_be())
        }
    }

    pub fn set_fastopen(s: &impl std::os::windows::io::AsRawSocket) -> std::io::Result<()> {
        set_int(s.as_raw_socket(), IPPROTO_TCP, TCP_FASTOPEN, 1)
    }

    /// Stops a UDP socket from failing with WSAECONNRESET after an ICMP port unreachable.
    pub fn no_connreset(s: &impl std::os::windows::io::AsRawSocket) {
        use windows::Win32::Networking::WinSock::WSAIoctl;
        const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
        let flag: u32 = 0;
        let mut ret = 0u32;
        // SAFETY: documented ioctl with a 4-byte input.
        unsafe {
            let _ = WSAIoctl(
                SOCKET(s.as_raw_socket() as usize),
                SIO_UDP_CONNRESET,
                Some(&flag as *const u32 as *const _),
                4,
                None,
                0,
                &mut ret,
                None,
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(ip: &str, prefix: u8, alias: &str, wifi: bool, desc: &str) -> Adapter {
        Adapter {
            ip: ip.parse().unwrap(),
            prefix,
            index: 4,
            alias: alias.into(),
            desc: desc.into(),
            ieee80211: wifi,
            guid: String::new(),
            gateway: None,
        }
    }

    #[test]
    fn shared_adapter_choice_matches_the_script() {
        let t = vec![
            a("192.168.50.10", 24, "Wi-Fi", true, "Intel Wi-Fi 6"),
            a("192.168.50.20", 24, "Ethernet", false, "Realtek"),
            a("10.0.0.5", 24, "VMnet8", false, "VMware"),
            a("172.16.9.1", 24, "Local Area Connection* 2", true, "Microsoft Wi-Fi Direct Virtual Adapter #2"),
            a("fe80::1", 64, "Wi-Fi", true, "Intel Wi-Fi 6"),
        ];
        assert_eq!(pick_shared(&t, &["192.168.50.77".parse().unwrap()]).unwrap().alias, "Wi-Fi");
        let h = pick_shared(&t, &["172.16.9.9".parse().unwrap()]).unwrap();
        assert!(h.is_wifi_direct());
        assert!(h.tag().contains("wifi hotspot"));
        assert!(pick_shared(&t, &["10.9.9.9".parse().unwrap()]).is_none());
    }

    #[test]
    fn separate_ipv4_subnets_still_share_the_ipv6_network() {
        // eduroam: the phone is 10.x, the PC 172.x, but they share a /64 (or at least global IPv6)
        let t = vec![
            a("172.20.5.9", 20, "Wi-Fi", true, "Intel Wi-Fi 6"),
            a("2001:db8:7:1::22", 64, "Wi-Fi", true, "Intel Wi-Fi 6"),
            a("fe80::1", 64, "Wi-Fi", true, "Intel Wi-Fi 6"),
            a("172.16.9.1", 24, "Local Area Connection* 2", true, "Microsoft Wi-Fi Direct Virtual Adapter #2"),
        ];
        let p4: Vec<Ipv4Addr> = vec!["10.30.4.8".parse().unwrap()];
        let (ad, how) = pick_shared_any(&t, &p4, &["2001:db8:7:1::abcd".parse().unwrap()], true).unwrap();
        assert_eq!(how, SharedHow::V6Prefix64);
        assert!(ad.ip.is_ipv4() && ad.alias == "Wi-Fi", "binds on the IPv4 of the same interface");
        let (_, how) = pick_shared_any(&t, &p4, &["2001:db8:99:5::1".parse().unwrap()], true).unwrap();
        assert_eq!(how, SharedHow::V6Route);
        let (ad, how) = pick_shared_any(&t, &p4, &[], true).unwrap();
        assert_eq!((how, ad.alias.as_str()), (SharedHow::WifiFallback, "Wi-Fi"));
        // never the PC's own hotspot as a fallback, and nothing when the phone is not on Wi-Fi
        assert!(pick_shared_any(&t, &p4, &[], false).is_none());
        // a PC on Ethernet only, in another subnet: the set still runs there
        let eth = vec![a("10.80.1.5", 24, "Ethernet", false, "Intel I219"), t[3].clone()];
        let (ad, how) = pick_shared_any(&eth, &p4, &[], true).unwrap();
        assert_eq!((how, ad.alias.as_str()), (SharedHow::AnyAdapter, "Ethernet"));
        let only_hotspot = vec![t[3].clone()];
        assert!(pick_shared_any(&only_hotspot, &p4, &["2001:db8::1".parse().unwrap()], true).is_none());
        // a real shared subnet still wins, hotspot included, as before
        let (h, how) = pick_shared_any(&t, &["172.16.9.9".parse().unwrap()], &[], true).unwrap();
        assert!(h.is_wifi_direct() && how == SharedHow::V4Subnet);
    }

    #[test]
    fn candidate_types_match_the_app() {
        for (ip, t) in [("192.168.1.2", "host"), ("10.0.0.3", "host"), ("169.254.1.1", "host"), ("100.100.1.1", "overlay"), ("8.8.8.8", "public")] {
            assert_eq!(v4type(ip.parse().unwrap()), t, "{ip}");
        }
        for (ip, t) in [
            ("fe80::1", None),
            ("fd7a:115c:a1e0::1", Some("overlay")),
            ("fd00::1", Some("host")),
            ("2001:0:4136:e378:8000:63bf:3fff:fdd2", Some("teredo")),
            ("2600:1700::1", Some("ipv6")),
        ] {
            assert_eq!(v6type(ip.parse().unwrap()), t, "{ip}");
        }
    }

    #[test]
    fn masks() {
        assert_eq!(prefix_mask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(mask_prefix(Ipv4Addr::new(255, 255, 252, 0)), 22);
        assert_eq!(broadcast_of(Ipv4Addr::new(192, 168, 1, 7), 24), Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(broadcast_of(Ipv4Addr::new(192, 168, 1, 7), 31), None);
    }

    #[test]
    fn identity_compare() {
        let x = NetworkIdentity { gateway_hash: Some("aa".into()), ssid: Some("a".into()), ..Default::default() };
        let y = NetworkIdentity { gateway_hash: Some("aa".into()), ssid: Some("b".into()), ..Default::default() };
        assert!(x.same_network(&y));
        let z = NetworkIdentity { gateway_hash: Some("bb".into()), ..Default::default() };
        assert!(!x.same_network(&z));
    }

    #[cfg(windows)]
    #[test]
    fn reads_adapters_and_pins() {
        let t = adapters();
        assert!(t.iter().all(|x| !x.ip.is_loopback()));
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        pin_iface(&s, false, 1).unwrap();
        no_connreset(&s);
    }
}
