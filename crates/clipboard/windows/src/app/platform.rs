//! LAN interfaces, address changes, Apple device support, single instance; pairing URL and QR from clipboard-ios.

use std::net::Ipv4Addr;
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};
use windows::core::HSTRING;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanInterface {
    pub name: String,
    pub address: Ipv4Addr,
}

pub fn lan_interfaces() -> Vec<LanInterface> {
    let mut out = Vec::new();
    unsafe {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size = 16 * 1024u32;
        let mut buf: Vec<u64> = Vec::new();
        for _ in 0..4 {
            buf = vec![0u64; size as usize / 8 + 1];
            let r = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size);
            if r == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if r != 0 {
                return out;
            }
            break;
        }
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !p.is_null() {
            let a = &*p;
            p = a.Next;
            // IF_TYPE_SOFTWARE_LOOPBACK 24, IF_TYPE_TUNNEL 131
            if a.OperStatus != windows::Win32::NetworkManagement::Ndis::IfOperStatusUp || a.IfType == 24 || a.IfType == 131 {
                continue;
            }
            let name = a.FriendlyName.to_string().unwrap_or_default();
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let ua = &*u;
                u = ua.Next;
                let sa = ua.Address.lpSockaddr;
                if sa.is_null() || (*sa).sa_family != AF_INET {
                    continue;
                }
                let sin = &*(sa as *const SOCKADDR_IN);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                let o = ip.octets();
                if ip.is_loopback() || (o[0] == 169 && o[1] == 254) {
                    continue;
                }
                out.push(LanInterface { name: name.clone(), address: ip });
            }
        }
    }
    out
}

pub struct AddressWatch {
    handle: HANDLE,
    _tx: Box<tokio::sync::mpsc::UnboundedSender<()>>,
}

unsafe impl Send for AddressWatch {}
unsafe impl Sync for AddressWatch {}

unsafe extern "system" fn on_change(ctx: *const core::ffi::c_void, _row: *const MIB_IPINTERFACE_ROW, _t: MIB_NOTIFICATION_TYPE) {
    let tx = unsafe { &*(ctx as *const tokio::sync::mpsc::UnboundedSender<()>) };
    let _ = tx.send(());
}

impl AddressWatch {
    pub fn start() -> Option<(Self, tokio::sync::mpsc::UnboundedReceiver<()>)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let tx = Box::new(tx);
        let mut handle = HANDLE::default();
        let r = unsafe { NotifyIpInterfaceChange(AF_UNSPEC, Some(on_change), Some(&*tx as *const _ as *const _), false, &mut handle) };
        if r.is_err() {
            return None;
        }
        Some((Self { handle, _tx: tx }, rx))
    }
}

impl Drop for AddressWatch {
    fn drop(&mut self) {
        unsafe {
            let _ = CancelMibChangeNotify2(self.handle);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleSupportState {
    Ready,
    NoDevice,
    NotAnswering,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdsCheck {
    pub state: AppleSupportState,
    pub devices: usize,
}

impl AmdsCheck {
    pub fn short(&self) -> &'static str {
        match self.state {
            AppleSupportState::Ready => "iPhone connected",
            AppleSupportState::NoDevice => "No iPhone connected",
            AppleSupportState::NotAnswering => "Apple device support not responding",
            AppleSupportState::Missing => "Apple Devices not installed",
        }
    }
    pub fn summary(&self) -> &'static str {
        match self.state {
            AppleSupportState::Ready => "Apple device support is running and an iPhone is connected.",
            AppleSupportState::NoDevice => "Apple device support is running. No iPhone is connected over USB right now.",
            AppleSupportState::NotAnswering => {
                "The cable service (csmuxd) does not answer. Plug the iPhone in and accept the driver prompt, or restart Tetherly."
            }
            AppleSupportState::Missing => "Apple device support is not installed. Install Apple Devices from the Microsoft Store, or iTunes.",
        }
    }
    pub fn log_line(&self) -> &'static str {
        match self.state {
            AppleSupportState::Ready => "usbmux up, iphone attached",
            AppleSupportState::NoDevice => "usbmux up, no iphone attached",
            AppleSupportState::NotAnswering => "usbmux not answering",
            AppleSupportState::Missing => "apple device support not installed",
        }
    }
}

pub async fn check_apple() -> AmdsCheck {
    let t = Duration::from_millis(700);
    let ep = crate::usbmux::client::default_endpoint();
    if tokio::time::timeout(t, tokio::net::TcpStream::connect(ep)).await.is_ok_and(|r| r.is_ok()) {
        let mut c = crate::usbmux::client::new_client(None);
        c.reply_timeout = t;
        let n = tokio::time::timeout(t, c.list_devices()).await.ok().and_then(|r| r.ok()).map(|l| l.iter().filter(|d| d.is_usb()).count());
        return match n {
            Some(n) if n > 0 => AmdsCheck { state: AppleSupportState::Ready, devices: n },
            _ => AmdsCheck { state: AppleSupportState::NoDevice, devices: 0 },
        };
    }
    let installed = service_installed() || process_running("AppleMobileDeviceProcess.exe") || package_present();
    AmdsCheck { state: if installed { AppleSupportState::NotAnswering } else { AppleSupportState::Missing }, devices: 0 }
}

fn service_installed() -> bool {
    use windows::Win32::System::Services::*;
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else { return false };
        let r = OpenServiceW(scm, &HSTRING::from("Apple Mobile Device Service"), SERVICE_QUERY_STATUS);
        let installed = match r {
            Ok(s) => {
                let _ = CloseServiceHandle(s);
                true
            }
            Err(e) => e.code() != ERROR_SERVICE_DOES_NOT_EXIST.to_hresult(),
        };
        let _ = CloseServiceHandle(scm);
        installed
    }
}

fn process_running(exe: &str) -> bool {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = false;
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(260)]);
                if n.eq_ignore_ascii_case(exe) {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

fn package_present() -> bool {
    let roots = [
        std::env::var_os("LOCALAPPDATA").map(|p| std::path::PathBuf::from(p).join("Packages")),
        std::env::var_os("ProgramFiles").map(|p| std::path::PathBuf::from(p).join("WindowsApps")),
    ];
    roots.into_iter().flatten().any(|r| {
        std::fs::read_dir(r).map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("AppleInc.AppleDevices_"))).unwrap_or(false)
    })
}

pub struct SingleInstance {
    handle: HANDLE,
    pub is_first: bool,
    pub show_message: u32,
}

impl SingleInstance {
    pub fn acquire(name: &str) -> Self {
        // the mutex and the broadcast message both carry a test copy's TETHERLY_INSTANCE id
        let name = &tetherly_windows::instance::name(name);
        use windows::Win32::System::Threading::*;
        use windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW;
        unsafe {
            let handle = CreateMutexW(None, false, &HSTRING::from(format!("Local\\{name}"))).unwrap_or_default();
            let w = WaitForSingleObject(handle, 0);
            // WAIT_ABANDONED: the previous instance crashed; the mutex is ours now
            let is_first = !handle.is_invalid() && (w == WAIT_OBJECT_0 || w == WAIT_ABANDONED);
            let show_message = RegisterWindowMessageW(&HSTRING::from(format!("{name}.Show")));
            Self { handle, is_first, show_message }
        }
    }

    pub fn signal_first_instance(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{HWND_BROADCAST, PostMessageW};
        if self.show_message != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND_BROADCAST), self.show_message, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            if self.is_first {
                let _ = windows::Win32::System::Threading::ReleaseMutex(self.handle);
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

pub use clipboard_ios::app::pairing::*;
