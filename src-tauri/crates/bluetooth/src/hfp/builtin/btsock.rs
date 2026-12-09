//! Raw Win32 `AF_BTH` RFCOMM socket to the iPhone's Hands-Free AG. Unlike WinRT
//! `RfcommDeviceService`, it may connect to the system-reserved HFP UUID 0x111F.

use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_RFCOMM, SOCKADDR_BTH};
use windows::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, socket, WSAGetLastError, WSAStartup,
    SEND_RECV_FLAGS, SOCKADDR, SOCKET, SOCK_STREAM, WSADATA,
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

/// First paired device whose name contains "iPhone": (48-bit address, name).
pub fn iphone_bt_address() -> S<Option<(u64, String)>> {
    ensure_mta();
    let selector = we(
        "GetDeviceSelectorFromPairingState",
        BluetoothDevice::GetDeviceSelectorFromPairingState(true),
    )?;
    let devs = we("FindAllAsync", crate::devices::find_all(&selector))?;
    for d in devs {
        let name = we("Name", d.Name())?.to_string();
        if !name.to_lowercase().contains("iphone") {
            continue;
        }
        let id = we("Id", d.Id())?;
        let bd = we("BluetoothDevice::FromIdAsync", crate::devices::open_classic(&id))?;
        let addr = we("BluetoothAddress", bd.BluetoothAddress())?;
        return Ok(Some((addr, name)));
    }
    Ok(None)
}
