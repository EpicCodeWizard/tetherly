//! Raw Win32 `AF_BTH` RFCOMM socket to the iPhone's Hands-Free AG. Unlike WinRT
//! `RfcommDeviceService`, it may connect to the system-reserved HFP UUID 0x111F.

use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_RFCOMM, SOCKADDR_BTH};
use windows::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, shutdown, socket, WSAGetLastError, WSAStartup,
    SD_BOTH, SEND_RECV_FLAGS, SOCKADDR, SOCKET, SOCK_STREAM, WSADATA,
};

use crate::com::{ensure_mta, fmt_err};

type S<T> = Result<T, String>;

const HFP_AG_UUID: windows_core::GUID =
    windows_core::GUID::from_u128(0x0000111f_0000_1000_8000_00805f9b34fb);

fn we<T>(ctx: &str, r: windows_core::Result<T>) -> S<T> {
    r.map_err(|err| fmt_err(ctx, &err))
}

pub struct BtRfcommSocket {
    sock: SOCKET,
}

impl BtRfcommSocket {
    /// `bt_addr` is the 48-bit address; Windows finds the RFCOMM channel through SDP.
    pub fn connect_hfp_ag(bt_addr: u64) -> S<BtRfcommSocket> {
        unsafe {
            let mut wsadata = WSADATA::default();
            let rc = WSAStartup(0x0202, &mut wsadata);
            if rc != 0 {
                return Err(format!("WSAStartup failed ({rc})"));
            }
            let sock = we(
                "socket(AF_BTH, RFCOMM)",
                socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32),
            )?;
            let addr = SOCKADDR_BTH {
                addressFamily: AF_BTH,
                btAddr: bt_addr,
                serviceClassId: HFP_AG_UUID,
                port: 0,
            };
            let rc = connect(
                sock,
                &addr as *const SOCKADDR_BTH as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_BTH>() as i32,
            );
            if rc != 0 {
                let werr = WSAGetLastError().0;
                let _ = closesocket(sock);
                return Err(format!("RFCOMM connect failed (WSA error {werr})"));
            }
            Ok(BtRfcommSocket { sock })
        }
    }

    pub fn send(&self, data: &[u8]) -> S<()> {
        unsafe {
            let n = send(self.sock, data, SEND_RECV_FLAGS(0));
            if n < 0 {
                return Err(format!("send failed (WSA {})", WSAGetLastError().0));
            }
        }
        Ok(())
    }

    pub fn recv(&self, buf: &mut [u8]) -> S<usize> {
        unsafe {
            let n = recv(self.sock, buf, SEND_RECV_FLAGS(0));
            if n < 0 {
                return Err(format!("recv failed (WSA {})", WSAGetLastError().0));
            }
            Ok(n as usize)
        }
    }
}

impl Drop for BtRfcommSocket {
    fn drop(&mut self) {
        unsafe {
            let _ = closesocket(self.sock);
        }
    }
}

#[derive(Clone, Copy)]
pub struct RawSock(pub SOCKET);
// SAFETY: integer handle; Winsock allows concurrent send and recv, our only cross-thread use.
unsafe impl Send for RawSock {}
unsafe impl Sync for RawSock {}

/// Caller closes the socket.
pub fn connect_raw(bt_addr: u64) -> S<RawSock> {
    let sock = open_raw()?;
    match connect_open(sock, bt_addr) {
        Ok(()) => Ok(sock),
        Err(e) => {
            close_raw(sock);
            Err(e)
        }
    }
}

/// Split from [`connect_open`] so another thread can close it to abort a blocking connect.
pub fn open_raw() -> S<RawSock> {
    unsafe {
        let mut wsadata = WSADATA::default();
        let rc = WSAStartup(0x0202, &mut wsadata);
        if rc != 0 {
            return Err(format!("WSAStartup failed ({rc})"));
        }
        let sock = we(
            "socket(AF_BTH, RFCOMM)",
            socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32),
        )?;
        Ok(RawSock(sock))
    }
}

/// On failure the socket stays open for the caller to close.
pub fn connect_open(s: RawSock, bt_addr: u64) -> S<()> {
    let sock = s.0;
    unsafe {
        let addr = SOCKADDR_BTH {
            addressFamily: AF_BTH,
            btAddr: bt_addr,
            serviceClassId: HFP_AG_UUID,
            port: 0,
        };
        let rc = connect(
            sock,
            &addr as *const SOCKADDR_BTH as *const SOCKADDR,
            std::mem::size_of::<SOCKADDR_BTH>() as i32,
        );
        if rc != 0 {
            let werr = WSAGetLastError().0;
            return Err(format!("RFCOMM connect failed (WSA error {werr})"));
        }
        Ok(())
    }
}

pub fn send_raw(s: RawSock, data: &[u8]) -> S<()> {
    unsafe {
        if send(s.0, data, SEND_RECV_FLAGS(0)) < 0 {
            return Err(format!("send failed (WSA {})", WSAGetLastError().0));
        }
    }
    Ok(())
}

pub fn recv_raw(s: RawSock, buf: &mut [u8]) -> S<usize> {
    unsafe {
        let n = recv(s.0, buf, SEND_RECV_FLAGS(0));
        if n < 0 {
            return Err(format!("recv failed (WSA {})", WSAGetLastError().0));
        }
        Ok(n as usize)
    }
}

/// Ends the RFCOMM channel without freeing the handle: a blocked [`recv_raw`] returns, and the
/// owner still closes it once with [`close_raw`].
pub fn shutdown_raw(s: RawSock) {
    unsafe {
        let _ = shutdown(s.0, SD_BOTH);
    }
}

pub fn close_raw(s: RawSock) {
    unsafe {
        let _ = closesocket(s.0);
    }
}

/// After `ms` milliseconds of silence, [`recv_raw`] returns an error instead of blocking.
pub fn set_recv_timeout(s: RawSock, ms: u32) -> S<()> {
    // SO_RCVTIMEO on Windows takes a DWORD of milliseconds
    const SOL_SOCKET_: i32 = 0xffff;
    const SO_RCVTIMEO_: i32 = 0x1006;
    unsafe {
        let v = ms.to_ne_bytes();
        if setsockopt(s.0, SOL_SOCKET_, SO_RCVTIMEO_, Some(&v)) != 0 {
            return Err(format!(
                "setsockopt(SO_RCVTIMEO) failed (WSA {})",
                WSAGetLastError().0
            ));
        }
    }
    Ok(())
}

/// The paired classic iPhone for HFP and PBAP: (48-bit address, name). Only paired records, so
/// Windows holds the link key setup's bridging made and a connect authenticates with it, never
/// with a new pairing. A connected one first (the bridged record is connected while the phone is
/// around), then the first by name.
pub fn iphone_bt_address() -> S<Option<(u64, String)>> {
    ensure_mta();
    let selector = we(
        "GetDeviceSelectorFromPairingState",
        BluetoothDevice::GetDeviceSelectorFromPairingState(true),
    )?;
    let devs = we("FindAllAsync", crate::devices::find_all(&selector))?;
    let mut found: Vec<(u64, String, bool)> = Vec::new();
    for d in devs {
        let name = we("Name", d.Name())?.to_string();
        if !name.to_lowercase().contains("iphone") {
            continue;
        }
        let id = we("Id", d.Id())?;
        let bd = we("BluetoothDevice::FromIdAsync", crate::devices::open_classic(&id))?;
        let addr = we("BluetoothAddress", bd.BluetoothAddress())?;
        found.push((addr, name, crate::devices::classic_connected(&bd)));
    }
    let pick = pick_classic(&found);
    let line = serde_json::json!({
        "classic_target": pick.map(|(a, _)| crate::addr::format_bt_address(a)),
        "candidates": found.len(),
        "connected": pick.is_some_and(|(a, _)| found.iter().any(|f| f.0 == a && f.2)),
        "pairing": "never: paired records only",
    });
    // read every 5 s by the setup check: logged on change only, so the classic link's drops stand out
    static LAST: std::sync::Mutex<Option<serde_json::Value>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&line) {
        *last = Some(line.clone());
        drop(last);
        crate::btlog::log(line);
    }
    Ok(pick.map(|(a, n)| (a, n.to_string())))
}

/// A connected record first, then the first.
pub fn pick_classic(found: &[(u64, String, bool)]) -> Option<(u64, &str)> {
    found.iter().find(|f| f.2).or(found.first()).map(|f| (f.0, f.1.as_str()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_connected_iphone_is_the_target() {
        let f = vec![(1u64, "iPhone old".to_string(), false), (2, "iPhone".to_string(), true)];
        assert_eq!(super::pick_classic(&f), Some((2, "iPhone")));
        assert_eq!(super::pick_classic(&f[..1]), Some((1, "iPhone old")));
        assert_eq!(super::pick_classic(&[]), None);
    }
}
