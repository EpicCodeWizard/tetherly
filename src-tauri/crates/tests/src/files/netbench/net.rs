//! Adapter queries, the Personal Hotspot beacon and Bonjour advertising for netbench.

use windows_mic as windows;
use std::net::{Ipv4Addr, UdpSocket};

use windows::Win32::NetworkManagement::Dns::{
    DNS_SERVICE_INSTANCE, DNS_SERVICE_REGISTER_REQUEST, DNS_QUERY_REQUEST_VERSION1,
    DnsServiceConstructInstance, DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH, IF_TYPE_SOFTWARE_LOOPBACK,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};
use windows::core::HSTRING;

const DNS_REQUEST_PENDING: u32 = 9506;

pub struct Adapter {
    pub name: String,
    pub ipv4: Vec<Ipv4Addr>,
    pub gateways: Vec<Ipv4Addr>,
}

unsafe fn v4(sa: *const windows::Win32::Networking::WinSock::SOCKADDR) -> Option<Ipv4Addr> {
    if sa.is_null() || unsafe { (*sa).sa_family } != AF_INET {
        return None;
    }
    let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
    Some(Ipv4Addr::from(u32::from_be(unsafe { sin.sin_addr.S_un.S_addr })))
}

pub fn adapters() -> Vec<Adapter> {
    let mut out = Vec::new();
    let mut size: u32 = 32 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..3 {
        buf = vec![0u64; size as usize / 8 + 1];
        let r = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                GAA_FLAG_INCLUDE_GATEWAYS,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
        if r == 0 {
            break;
        }
        if r != 111 {
            return out; // 111 is ERROR_BUFFER_OVERFLOW
        }
    }
    let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    unsafe {
        while !p.is_null() {
            let a = &*p;
            if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                let mut ad =
                    Adapter { name: a.FriendlyName.to_string().unwrap_or_default(), ipv4: Vec::new(), gateways: Vec::new() };
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() {
                    if let Some(ip) = v4((*u).Address.lpSockaddr) {
                        ad.ipv4.push(ip);
                    }
                    u = (*u).Next;
                }
                let mut g = a.FirstGatewayAddress;
                while !g.is_null() {
                    if let Some(ip) = v4((*g).Address.lpSockaddr) {
                        ad.gateways.push(ip);
                    }
                    g = (*g).Next;
                }
                out.push(ad);
            }
            p = a.Next;
        }
    }
    out
}

pub fn local_addresses() -> Vec<String> {
    adapters().iter().flat_map(|a| a.ipv4.iter().map(move |ip| format!("{ip}  ({})", a.name))).collect()
}

/// The first IPv4 of an adapter with a gateway.
pub fn bonjour_address() -> Option<Ipv4Addr> {
    adapters().into_iter().filter(|a| !a.gateways.is_empty()).find_map(|a| a.ipv4.first().copied())
}

/// On an iPhone's Personal Hotspot (172.20.10.0/28, phone at .1), tell the phone
/// where this PC is.
pub fn hotspot_beacon(machine: &str) {
    let gw = Ipv4Addr::new(172, 20, 10, 1);
    if adapters().iter().any(|a| a.gateways.contains(&gw)) {
        if let Ok(u) = UdpSocket::bind("0.0.0.0:0") {
            let _ = u.send_to(format!("TBCN {machine}").as_bytes(), (gw, 47110));
        }
    }
}

unsafe extern "system" fn register_complete(status: u32, _ctx: *const core::ffi::c_void, _inst: *const DNS_SERVICE_INSTANCE) {
    if status != 0 {
        println!("mDNS registration status {status}");
    }
}

/// Through the Windows mDNS API (dnsapi), so the phone finds this PC by itself.
#[derive(Default)]
pub struct Bonjour {
    instance: Option<*mut DNS_SERVICE_INSTANCE>,
    ip4: Box<u32>,
}

impl Bonjour {
    pub fn register(&mut self, name: &str, port: u16) -> bool {
        let host = HSTRING::from(format!("{name}.local"));
        let service = HSTRING::from(format!("{name}.{}.local", super::SERVICE));
        let ip = bonjour_address();
        if let Some(ip) = ip {
            *self.ip4 = u32::from_ne_bytes(ip.octets());
        }
        let ip4ptr = if ip.is_some() { Some(&*self.ip4 as *const u32) } else { None };
        let inst = unsafe { DnsServiceConstructInstance(&service, &host, ip4ptr, None, port, 0, 0, 0, std::ptr::null(), std::ptr::null()) };
        if inst.is_null() {
            return false;
        }
        let req = DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0,
            InterfaceIndex: 0,
            pServiceInstance: inst,
            pRegisterCompletionCallback: Some(register_complete),
            pQueryContext: std::ptr::null_mut(),
            hCredentials: Default::default(),
            unicastEnabled: false.into(),
        };
        let rc = unsafe { DnsServiceRegister(&req, None) };
        if rc == DNS_REQUEST_PENDING {
            self.instance = Some(inst);
            true
        } else {
            unsafe { DnsServiceFreeInstance(inst) };
            false
        }
    }

    pub fn deregister(&mut self) {
        if let Some(inst) = self.instance.take() {
            let req = DNS_SERVICE_REGISTER_REQUEST {
                Version: DNS_QUERY_REQUEST_VERSION1.0,
                InterfaceIndex: 0,
                pServiceInstance: inst,
                pRegisterCompletionCallback: Some(register_complete),
                pQueryContext: std::ptr::null_mut(),
                hCredentials: Default::default(),
                unicastEnabled: false.into(),
            };
            unsafe { DnsServiceDeRegister(&req, None) };
        }
    }
}
