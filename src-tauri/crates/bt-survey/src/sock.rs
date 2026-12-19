//! Raw Win32 `AF_BTH` sockets: RFCOMM connects with a timeout (by service class UUID through SDP,
//! or by channel), timed receives, and the L2CAP socket attempts that prove what user mode cannot
//! open. Modeled on `bluetooth::hfp::builtin::btsock`, generalized to any UUID and port.

use crate::util::{Fail, R};
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_L2CAP, BTHPROTO_RFCOMM, SOCKADDR_BTH, SOL_RFCOMM, SO_BTH_AUTHENTICATE, SO_BTH_ENCRYPT};
use windows::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, socket, WSAGetLastError, WSAStartup, SEND_RECV_FLAGS, SOCKADDR, SOCKET, SOCK_DGRAM,
    SOCK_SEQPACKET, SOCK_STREAM, WINSOCK_SOCKET_TYPE, WSADATA,
};

pub fn startup() -> R<()> {
    unsafe {
        let mut d = WSADATA::default();
        let rc = WSAStartup(0x0202, &mut d);
        if rc != 0 {
            return Err(Fail::wsa("WSAStartup", rc));
        }
    }
    Ok(())
}

fn last() -> i32 {
    unsafe { WSAGetLastError().0 }
}

pub struct BtSock {
    s: SOCKET,
    closed: bool,
}

// SAFETY: a socket handle is an integer; Winsock allows send and recv from different threads.
unsafe impl Send for BtSock {}

#[derive(Clone, Copy)]
struct Raw(usize);
// SAFETY: integer handle only.
unsafe impl Send for Raw {}

impl BtSock {
    /// RFCOMM connect. `class` with `port` 0 lets Windows find the channel through SDP; a
    /// non-zero `port` connects to that channel directly. `secure` sets SO_BTH_AUTHENTICATE and
    /// SO_BTH_ENCRYPT first.
    pub fn connect(addr: u64, class: Option<u128>, port: u32, timeout: Duration, secure: bool) -> R<BtSock> {
        startup()?;
        let desc = match (class, port) {
            (Some(c), 0) => format!("RFCOMM to {} on {}", crate::sdp::uuid_name(c), bluetooth::addr::format_bt_address(addr)),
            (_, p) => format!("RFCOMM channel {p} on {}", bluetooth::addr::format_bt_address(addr)),
        };
        let s = unsafe { socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32) }
            .map_err(|_| Fail::wsa("socket(AF_BTH, SOCK_STREAM, RFCOMM)", last()))?;
        if secure {
            let one = 1u32.to_ne_bytes();
            unsafe {
                if setsockopt(s, SOL_RFCOMM as i32, SO_BTH_AUTHENTICATE as i32, Some(&one)) != 0 {
                    crate::log::text_only(&format!("setsockopt SO_BTH_AUTHENTICATE failed: WSA {}", last()));
                }
                if setsockopt(s, SOL_RFCOMM as i32, SO_BTH_ENCRYPT as i32, Some(&one)) != 0 {
                    crate::log::text_only(&format!("setsockopt SO_BTH_ENCRYPT failed: WSA {}", last()));
                }
            }
        }
        let sa = SOCKADDR_BTH {
            addressFamily: AF_BTH,
            btAddr: addr,
            serviceClassId: class.map(GUID::from_u128).unwrap_or_default(),
            port,
        };
        let raw = Raw(s.0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let sock = SOCKET(raw.0);
            let rc = unsafe {
                connect(sock, &sa as *const SOCKADDR_BTH as *const SOCKADDR, std::mem::size_of::<SOCKADDR_BTH>() as i32)
            };
            let _ = tx.send(if rc == 0 { 0 } else { last() });
        });
        match rx.recv_timeout(timeout) {
            Ok(0) => Ok(BtSock { s, closed: false }),
            Ok(e) => {
                unsafe {
                    let _ = closesocket(s);
                }
                Err(Fail::wsa(&format!("connect ({desc})"), e))
            }
            Err(_) => {
                // closing the socket aborts the pending connect
                unsafe {
                    let _ = closesocket(s);
                }
                let _ = rx.recv_timeout(Duration::from_secs(5));
                Err(Fail::timeout(&format!("connect ({desc})"), timeout.as_secs_f64()))
            }
        }
    }

    pub fn send(&self, b: &[u8]) -> R<()> {
        let mut off = 0;
        while off < b.len() {
            let n = unsafe { send(self.s, &b[off..], SEND_RECV_FLAGS(0)) };
            if n <= 0 {
                return Err(Fail::wsa("send", last()));
            }
            off += n as usize;
        }
        Ok(())
    }

    fn set_timeout(&self, ms: u32) {
        const SOL_SOCKET_: i32 = 0xffff;
        const SO_RCVTIMEO_: i32 = 0x1006;
        let v = ms.max(1).to_ne_bytes();
        unsafe {
            let _ = setsockopt(self.s, SOL_SOCKET_, SO_RCVTIMEO_, Some(&v));
        }
    }

    /// Up to `max` bytes within `timeout`; `Ok(None)` when nothing arrived. A closed channel is
    /// an error with code CLOSED.
    pub fn recv_some(&self, max: usize, timeout: Duration) -> R<Option<Vec<u8>>> {
        if self.closed {
            return Err(Fail::new("CLOSED", "socket already closed"));
        }
        self.set_timeout(timeout.as_millis().clamp(1, u32::MAX as u128) as u32);
        let mut buf = vec![0u8; max.max(1)];
        let n = unsafe { recv(self.s, &mut buf, SEND_RECV_FLAGS(0)) };
        if n == 0 {
            return Err(Fail::new("CLOSED", "the phone closed the channel (recv returned 0)"));
        }
        if n < 0 {
            let e = last();
            if e == 10060 {
                return Ok(None);
            }
            return Err(Fail::wsa("recv", e));
        }
        buf.truncate(n as usize);
        Ok(Some(buf))
    }

    /// Exactly `n` bytes before `deadline`.
    pub fn recv_exact(&self, n: usize, deadline: Instant) -> R<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Fail::new("TIMEOUT", format!("got {} of {n} bytes before the deadline", out.len())));
            }
            if let Some(b) = self.recv_some(n - out.len(), left.min(Duration::from_millis(500)))? {
                out.extend(b);
            }
        }
        Ok(out)
    }

    pub fn close(&mut self) {
        if !self.closed {
            unsafe {
                let _ = closesocket(self.s);
            }
            self.closed = true;
        }
    }
}

impl Drop for BtSock {
    fn drop(&mut self) {
        self.close();
    }
}

/// Tries to create an AF_BTH socket of a type and protocol; returns the WSA error if refused.
/// A created socket is closed at once.
pub fn try_socket(kind: WINSOCK_SOCKET_TYPE, proto: u32) -> R<()> {
    startup()?;
    match unsafe { socket(AF_BTH as i32, kind, proto as i32) } {
        Ok(s) => {
            unsafe {
                let _ = closesocket(s);
            }
            Ok(())
        }
        Err(_) => Err(Fail::wsa("socket", last())),
    }
}

pub fn sock_stream() -> WINSOCK_SOCKET_TYPE {
    SOCK_STREAM
}
pub fn sock_seqpacket() -> WINSOCK_SOCKET_TYPE {
    SOCK_SEQPACKET
}
pub fn sock_dgram() -> WINSOCK_SOCKET_TYPE {
    SOCK_DGRAM
}
pub const L2CAP: u32 = BTHPROTO_L2CAP;
pub const RFCOMM: u32 = BTHPROTO_RFCOMM;

/// L2CAP connect attempt to a PSM (expected to fail at `socket()` already).
pub fn l2cap_connect(addr: u64, psm: u16, timeout: Duration) -> R<()> {
    startup()?;
    let s = unsafe { socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_L2CAP as i32) }
        .map_err(|_| Fail::wsa("socket(AF_BTH, SOCK_STREAM, BTHPROTO_L2CAP)", last()))?;
    let sa = SOCKADDR_BTH { addressFamily: AF_BTH, btAddr: addr, serviceClassId: GUID::zeroed(), port: psm as u32 };
    let raw = Raw(s.0);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rc = unsafe {
            connect(SOCKET(raw.0), &sa as *const SOCKADDR_BTH as *const SOCKADDR, std::mem::size_of::<SOCKADDR_BTH>() as i32)
        };
        let _ = tx.send(if rc == 0 { 0 } else { last() });
    });
    let r = match rx.recv_timeout(timeout) {
        Ok(0) => Ok(()),
        Ok(e) => Err(Fail::wsa(&format!("connect L2CAP PSM 0x{psm:04X}"), e)),
        Err(_) => Err(Fail::timeout("connect L2CAP", timeout.as_secs_f64())),
    };
    unsafe {
        let _ = closesocket(s);
    }
    r
}
