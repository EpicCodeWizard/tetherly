//! RFCOMM socket to the phone's PBAP server (PSE, 0x112F): Windows finds the channel through SDP.
//! Like `bluetooth::hfp::builtin::btsock`, which is fixed to the HFP UUID.

use std::time::{Duration, Instant};

use windows::core::GUID;
use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_RFCOMM, SOCKADDR_BTH, SOL_RFCOMM, SO_BTH_AUTHENTICATE, SO_BTH_ENCRYPT};
use windows::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, socket, WSAGetLastError, WSAStartup, SEND_RECV_FLAGS, SOCKADDR, SOCKET, SOCK_STREAM, WSADATA,
};

use super::obex::Link;

pub const PSE: u128 = 0x0000112F_0000_1000_8000_00805F9B34FB;

fn last() -> i32 {
    unsafe { WSAGetLastError().0 }
}

pub struct BtSock {
    s: SOCKET,
}

// SAFETY: a socket handle is an integer; one thread uses it at a time.
unsafe impl Send for BtSock {}

#[derive(Clone, Copy)]
struct Raw(usize);
// SAFETY: integer handle only.
unsafe impl Send for Raw {}

impl BtSock {
    /// Authenticated and encrypted RFCOMM connect to `class` on `addr`, within `timeout`.
    pub fn connect(addr: u64, class: u128, timeout: Duration) -> Result<BtSock, String> {
        unsafe {
            let mut d = WSADATA::default();
            let rc = WSAStartup(0x0202, &mut d);
            if rc != 0 {
                return Err(format!("WSAStartup failed ({rc})"));
            }
        }
        let s = unsafe { socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32) }.map_err(|_| format!("socket failed (WSA {})", last()))?;
        let one = 1u32.to_ne_bytes();
        // `addr` is a paired record (`iphone_bt_address`): this authenticates with the link key
        // setup's bridging made, it never starts a pairing
        unsafe {
            let _ = setsockopt(s, SOL_RFCOMM as i32, SO_BTH_AUTHENTICATE as i32, Some(&one));
            let _ = setsockopt(s, SOL_RFCOMM as i32, SO_BTH_ENCRYPT as i32, Some(&one));
        }
        let sa = SOCKADDR_BTH { addressFamily: AF_BTH, btAddr: addr, serviceClassId: GUID::from_u128(class), port: 0 };
        let raw = Raw(s.0);
        let (tx, rx) = std::sync::mpsc::channel();
        // connect blocks with no timeout of its own; closing the socket aborts it
        std::thread::Builder::new()
            .name("pbap-connect".into())
            .spawn(move || {
                let raw = raw;
                let rc = unsafe { connect(SOCKET(raw.0), &sa as *const SOCKADDR_BTH as *const SOCKADDR, std::mem::size_of::<SOCKADDR_BTH>() as i32) };
                let _ = tx.send(if rc == 0 { 0 } else { last() });
            })
            .map_err(|e| e.to_string())?;
        match rx.recv_timeout(timeout) {
            Ok(0) => Ok(BtSock { s }),
            Ok(e) => {
                unsafe {
                    let _ = closesocket(s);
                }
                Err(format!("RFCOMM connect failed (WSA {e})"))
            }
            Err(_) => {
                unsafe {
                    let _ = closesocket(s);
                }
                let _ = rx.recv_timeout(Duration::from_secs(5));
                Err(format!("RFCOMM connect timed out after {} s", timeout.as_secs()))
            }
        }
    }

    fn set_timeout(&self, ms: u32) {
        const SOL_SOCKET_: i32 = 0xffff;
        const SO_RCVTIMEO_: i32 = 0x1006;
        let v = ms.max(1).to_ne_bytes();
        unsafe {
            let _ = setsockopt(self.s, SOL_SOCKET_, SO_RCVTIMEO_, Some(&v));
        }
    }
}

impl Link for BtSock {
    fn send(&mut self, b: &[u8]) -> Result<(), String> {
        let mut off = 0;
        while off < b.len() {
            let n = unsafe { send(self.s, &b[off..], SEND_RECV_FLAGS(0)) };
            if n <= 0 {
                return Err(format!("send failed (WSA {})", last()));
            }
            off += n as usize;
        }
        Ok(())
    }

    fn recv_exact(&mut self, n: usize, deadline: Instant) -> Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(n);
        let mut buf = vec![0u8; n.max(1)];
        while out.len() < n {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("timed out after {} of {n} bytes", out.len()));
            }
            self.set_timeout(left.as_millis().min(u32::MAX as u128) as u32);
            let want = n - out.len();
            let got = unsafe { recv(self.s, &mut buf[..want], SEND_RECV_FLAGS(0)) };
            if got == 0 {
                return Err("the phone closed the channel".into());
            }
            if got < 0 {
                let e = last();
                if e == 10060 {
                    continue;
                }
                return Err(format!("recv failed (WSA {e})"));
            }
            out.extend_from_slice(&buf[..got as usize]);
        }
        Ok(out)
    }
}

impl Drop for BtSock {
    fn drop(&mut self) {
        unsafe {
            let _ = closesocket(self.s);
        }
    }
}
