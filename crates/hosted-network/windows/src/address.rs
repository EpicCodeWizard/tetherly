//! The address the access point's virtual adapter holds. An AP that came up but is not serving
//! DHCP has none (or only 169.254/16), and a phone that joins it gets nowhere.
//!
//! The adapter is found by its hardware id, which is never localized: `GetAdaptersAddresses`
//! gives each adapter's GUID, and the network class key in the registry maps that GUID
//! (`NetCfgInstanceId`) to its `ComponentId`. The driver description, an INF display string that
//! is localized, is the fallback only for an adapter whose component id could not be read.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use tetherly_windows::setup::sys::{View, reg_string, reg_subkeys};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR};
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

/// The hardware id prefix of the adapters Windows puts a hosted network on, from the inbox
/// `netvwifimp.inf`: `...\vwifimp_wfd` is the Wi-Fi Direct virtual adapter the Wi-Fi Direct
/// legacy AP rides (seen on Windows 11 26200), `...\vwifimp` the older hosted-network adapter of
/// the netsh tier.
const HOSTED_AP_COMPONENT_PREFIX: &str = "{5d624f94-8850-40c3-a3fa-a4fd2080baf3}\\vwifimp";

/// The English descriptions, kept only for an adapter whose component id did not come back.
const AP_DRIVERS: [&str; 2] = ["Wi-Fi Direct Virtual Adapter", "Hosted Network Virtual Adapter"];

/// Network adapters' device class.
const NET_CLASS: &str = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}";

pub fn is_hosted_ap_adapter(component_id: Option<&str>, driver_description: Option<&str>) -> bool {
    match component_id.filter(|id| !id.is_empty()) {
        Some(id) => id
            .get(..HOSTED_AP_COMPONENT_PREFIX.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(HOSTED_AP_COMPONENT_PREFIX)),
        None => driver_description.is_some_and(|d| AP_DRIVERS.iter().any(|a| d.contains(a))),
    }
}

/// Adapter GUID (`{...}`, lowercase) to its hardware id.
fn component_ids() -> HashMap<String, String> {
    let mut out = HashMap::new();
    for sub in reg_subkeys(HKEY_LOCAL_MACHINE, NET_CLASS, View::Default) {
        // the instance keys are 0000, 0001, ...; "Properties" and the like are not
        if !sub.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let key = format!("{NET_CLASS}\\{sub}");
        let (Some(guid), Some(id)) = (
            reg_string(HKEY_LOCAL_MACHINE, &key, "NetCfgInstanceId", View::Default),
            reg_string(HKEY_LOCAL_MACHINE, &key, "ComponentId", View::Default),
        ) else {
            continue;
        };
        out.insert(guid.to_ascii_lowercase(), id);
    }
    out
}

/// 169.254/16 is what Windows assigns when the AP came up but DHCP did not.
pub fn routable(ip: Ipv4Addr) -> bool {
    !ip.is_link_local() && !ip.is_unspecified() && !ip.is_loopback()
}

/// IPv4 addresses held by the virtual adapter Windows creates for a hosted network.
pub fn hosted_network_ipv4() -> Vec<String> {
    let ids = component_ids();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    let mut filled = false;
    for _ in 0..4 {
        buf = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: buf is at least `size` bytes and 8-aligned.
        let r = unsafe {
            GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size)
        };
        if r == 0 {
            filled = true;
            break;
        }
        // ERROR_BUFFER_OVERFLOW: `size` now says how much
        if r != 111 {
            return Vec::new();
        }
    }
    if !filled {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    // SAFETY: walking the linked list GetAdaptersAddresses filled inside buf.
    unsafe {
        while !p.is_null() {
            let a = &*p;
            p = a.Next;
            let guid = a.AdapterName.to_string().unwrap_or_default().to_ascii_lowercase();
            let desc = if a.Description.is_null() { String::new() } else { a.Description.to_string().unwrap_or_default() };
            if !is_hosted_ap_adapter(ids.get(&guid).map(String::as_str), Some(&desc)) {
                continue;
            }
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let ua = &*u;
                u = ua.Next;
                if let Some(ip) = ipv4(ua.Address.lpSockaddr).filter(|ip| routable(*ip)) {
                    out.push(ip.to_string());
                }
            }
        }
    }
    out
}

/// # Safety
/// `sa` is null or points at a socket address of its family's size.
unsafe fn ipv4(sa: *const SOCKADDR) -> Option<Ipv4Addr> {
    if sa.is_null() || unsafe { (*sa).sa_family } != AF_INET {
        return None;
    }
    // sin_family (2 bytes), sin_port (2), then the address in network order
    let mut b = [0u8; 4];
    unsafe { std::ptr::copy_nonoverlapping((sa as *const u8).add(4), b.as_mut_ptr(), 4) };
    Some(Ipv4Addr::from(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ap_adapter_is_known_by_its_hardware_id() {
        let wfd = r"{5d624f94-8850-40c3-a3fa-a4fd2080baf3}\vwifimp_wfd";
        let legacy = r"{5D624F94-8850-40C3-A3FA-A4FD2080BAF3}\VWIFIMP";
        assert!(is_hosted_ap_adapter(Some(wfd), Some("Microsoft Wi-Fi Direct Virtual Adapter #2")));
        assert!(is_hosted_ap_adapter(Some(legacy), None));
        // a localized description does not matter once the id is known
        assert!(is_hosted_ap_adapter(Some(wfd), Some("Adaptateur virtuel Wi-Fi Direct")));
        // a real Wi-Fi card is not the AP, whatever its name
        assert!(!is_hosted_ap_adapter(Some(r"pci\ven_8086&dev_2725"), Some("Wi-Fi Direct Virtual Adapter")));
        // no id: the English description is all there is
        assert!(is_hosted_ap_adapter(None, Some("Microsoft Hosted Network Virtual Adapter")));
        assert!(is_hosted_ap_adapter(Some(""), Some("Microsoft Wi-Fi Direct Virtual Adapter")));
        assert!(!is_hosted_ap_adapter(None, Some("Intel(R) Wi-Fi 6E AX211 160MHz")));
        assert!(!is_hosted_ap_adapter(None, None));
    }

    #[test]
    fn link_local_is_not_an_address_a_client_can_use() {
        assert!(routable(Ipv4Addr::new(192, 168, 137, 1)));
        assert!(!routable(Ipv4Addr::new(169, 254, 10, 1)));
        assert!(!routable(Ipv4Addr::UNSPECIFIED));
    }

    #[test]
    #[ignore = "read-only report of this machine's AP adapter addresses; run with --ignored --nocapture"]
    fn report_ap_addresses() {
        println!("AP adapter IPv4: {:?}", hosted_network_ipv4());
    }
}
