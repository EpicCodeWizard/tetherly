//! DNS-SD registration through Windows' own mDNS (DnsServiceRegister, windns.h, Windows 10+).
//! No extra exe and no socket of ours on 5353, so it coexists with Bonjour and with the
//! Windows mDNS responder. The registration ends with [`Registration::drop`] or the process.

use std::net::Ipv4Addr;
use std::sync::mpsc;
use std::time::Duration;

use windows::Win32::NetworkManagement::Dns::{
    DNS_QUERY_REQUEST_VERSION1, DNS_SERVICE_INSTANCE, DNS_SERVICE_REGISTER_REQUEST, DnsServiceConstructInstance,
    DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister,
};
use windows::core::{HSTRING, PCWSTR};

const DNS_REQUEST_PENDING: u32 = 9506;

/// The PC's DNS host name (`DESKTOP-PC` for `DESKTOP-PC.local`), the name Windows mDNS answers A queries for.
pub fn machine_host() -> Option<String> {
    use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    // SAFETY: the buffer holds n UTF-16 units.
    unsafe { GetComputerNameExW(ComputerNameDnsHostname, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut n) }.ok()?;
    let s = String::from_utf16_lossy(&buf[..n as usize]);
    (!s.is_empty()).then_some(s)
}
const WAIT: Duration = Duration::from_secs(5);

struct Ctx {
    tx: mpsc::SyncSender<u32>,
}

unsafe extern "system" fn on_complete(status: u32, ctx: *const core::ffi::c_void, instance: *const DNS_SERVICE_INSTANCE) {
    // SAFETY: `ctx` is the boxed Ctx of the request, alive until after deregistration waits.
    unsafe {
        if !instance.is_null() {
            DnsServiceFreeInstance(instance);
        }
        if let Some(c) = (ctx as *const Ctx).as_ref() {
            let _ = c.tx.try_send(status);
        }
    }
}

/// One registered service instance on one interface.
pub struct Registration {
    instance: *mut DNS_SERVICE_INSTANCE,
    req: Box<DNS_SERVICE_REGISTER_REQUEST>,
    ctx: Box<Ctx>,
    rx: mpsc::Receiver<u32>,
    pub name: String,
}

// the raw pointers are only used by the owner and the completion callback
unsafe impl Send for Registration {}

impl Registration {
    /// Registers `<instance>.<service>.local` (`service` like `_airplay._tcp`) pointing at
    /// `host.local` = `ip`, port `port`, with these TXT pairs, on `if_index` (0: all).
    pub fn register(instance: &str, service: &str, host: &str, ip: Ipv4Addr, port: u16, txt: &[(String, String)], if_index: u32) -> Result<Registration, String> {
        let name = format!("{instance}.{service}.local");
        let hname = HSTRING::from(name.as_str());
        let hhost = HSTRING::from(format!("{host}.local"));
        let keys: Vec<HSTRING> = txt.iter().map(|(k, _)| HSTRING::from(k.as_str())).collect();
        let vals: Vec<HSTRING> = txt.iter().map(|(_, v)| HSTRING::from(v.as_str())).collect();
        let kp: Vec<PCWSTR> = keys.iter().map(|h| PCWSTR(h.as_ptr())).collect();
        let vp: Vec<PCWSTR> = vals.iter().map(|h| PCWSTR(h.as_ptr())).collect();
        // IP4_ADDRESS is the address in network order, as it sits in memory
        let ip4 = u32::from_ne_bytes(ip.octets());
        // SAFETY: every pointer is valid for the call; the instance copies the strings.
        let inst = unsafe {
            DnsServiceConstructInstance(&hname, &hhost, Some(&ip4), None, port, 0, 0, kp.len() as u32, kp.as_ptr(), vp.as_ptr())
        };
        if inst.is_null() {
            return Err("DnsServiceConstructInstance failed".into());
        }
        let (tx, rx) = mpsc::sync_channel(4);
        let ctx = Box::new(Ctx { tx });
        let req = Box::new(DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0,
            InterfaceIndex: if_index,
            pServiceInstance: inst,
            pRegisterCompletionCallback: Some(on_complete),
            pQueryContext: &*ctx as *const Ctx as *mut core::ffi::c_void,
            ..Default::default()
        });
        // SAFETY: req, its instance and ctx live in the returned Registration.
        let r = unsafe { DnsServiceRegister(&*req, None) };
        let reg = Registration { instance: inst, req, ctx, rx, name };
        if r != DNS_REQUEST_PENDING {
            return Err(format!("DnsServiceRegister failed ({r})"));
        }
        match reg.rx.recv_timeout(WAIT) {
            Ok(0) => Ok(reg),
            Ok(s) => Err(format!("DnsServiceRegister completed with error {s}")),
            Err(_) => {
                // a late callback would find freed memory: leak this one instead
                std::mem::forget(reg);
                Err("DnsServiceRegister did not complete".into())
            }
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: the request registered this instance; the callback fires once more and is
        // waited for before ctx and the instance go.
        unsafe {
            while self.rx.try_recv().is_ok() {}
            if DnsServiceDeRegister(&*self.req, None) == DNS_REQUEST_PENDING {
                let _ = self.rx.recv_timeout(WAIT);
            }
            DnsServiceFreeInstance(self.instance);
        }
        let _ = &self.ctx;
    }
}
