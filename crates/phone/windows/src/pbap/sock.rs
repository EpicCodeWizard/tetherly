//! RFCOMM socket to the phone's PBAP server (PSE, 0x112F): Windows finds the channel through SDP.
//! Like `bluetooth::hfp::builtin::btsock`, which is fixed to the HFP UUID.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::GUID;
use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_RFCOMM, SOCKADDR_BTH, SOL_RFCOMM, SO_BTH_AUTHENTICATE, SO_BTH_ENCRYPT};
use windows::Win32::Networking::WinSock::{
    closesocket, connect, recv, send, setsockopt, socket, WSAGetLastError, WSAStartup, SEND_RECV_FLAGS, SOCKADDR, SOCKET, SOCK_STREAM, WSADATA,
};

use super::obex::Link;
use super::ConnectError;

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
    /// Authenticated and encrypted RFCOMM connect to `class` on `addr`, within `timeout` (the wait
    /// for the shared connect turn included). The socket is closed on every failure: by this
    /// thread on an error, or on the timeout, which also aborts the blocked `connect`.
    pub fn connect(addr: u64, class: u128, timeout: Duration) -> Result<BtSock, ConnectError> {
        let t0 = Instant::now();
        static WSA: OnceLock<i32> = OnceLock::new();
        // SAFETY: WSAStartup with a WSADATA out-param; once per process, never cleaned up
        let rc = *WSA.get_or_init(|| unsafe {
            let mut d = WSADATA::default();
            WSAStartup(0x0202, &mut d)
        });
        if rc != 0 {
            return Err(ConnectError::Setup(format!("WSAStartup failed ({rc})")));
        }
        // HFP and PBAP connects to the phone run one at a time
        let turn = bluetooth::hfp::builtin::btsock::connect_turn(timeout).ok_or(ConnectError::Busy)?;
        let s = unsafe { socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32) }.map_err(|_| ConnectError::Wsa(last()))?;
        let one = 1u32.to_ne_bytes();
        // `addr` is a paired record (`iphone_bt_address`): this authenticates with the link key
        // setup's bridging made, it never starts a pairing
        unsafe {
            let _ = setsockopt(s, SOL_RFCOMM as i32, SO_BTH_AUTHENTICATE as i32, Some(&one));
            let _ = setsockopt(s, SOL_RFCOMM as i32, SO_BTH_ENCRYPT as i32, Some(&one));
        }
        let sa = SOCKADDR_BTH { addressFamily: AF_BTH, btAddr: addr, serviceClassId: GUID::from_u128(class), port: 0 };
        let raw = Raw(s.0);
        let turn_wait_ms = t0.elapsed().as_millis() as u64;
        let (tx, rx) = std::sync::mpsc::channel();
        // connect blocks with no timeout of its own; closing the socket aborts it. The thread
        // keeps the turn until connect returns, so an abandoned connect still blocks the next one
        let spawned = std::thread::Builder::new().name("pbap-connect".into()).spawn(move || {
            let raw = raw;
            let rc = unsafe { connect(SOCKET(raw.0), &sa as *const SOCKADDR_BTH as *const SOCKADDR, std::mem::size_of::<SOCKADDR_BTH>() as i32) };
            let _ = tx.send(if rc == 0 { 0 } else { last() });
            drop(turn);
        });
        if let Err(e) = spawned {
            unsafe {
                let _ = closesocket(s);
            }
            return Err(ConnectError::Setup(e.to_string()));
        }
        let left = timeout.saturating_sub(t0.elapsed()).max(Duration::from_secs(1));
        match rx.recv_timeout(left) {
            Ok(0) => Ok(BtSock { s }),
            Ok(e) => {
                unsafe {
                    let _ = closesocket(s);
                }
                // where it failed: a few ms is this PC's stack (no page), about 0.5 to 3 s is the
                // phone answering the page and refusing, 5 s is a page timeout (10060)
                let connect_ms = (t0.elapsed().as_millis() as u64).saturating_sub(turn_wait_ms);
                bluetooth::btlog::log(serde_json::json!({ "svc": "pbap", "rfcomm": "failed", "wsa": e, "connect_ms": connect_ms, "turn_wait_ms": turn_wait_ms }));
                Err(ConnectError::Wsa(e))
            }
            Err(_) => {
                unsafe {
                    let _ = closesocket(s);
                }
                let _ = rx.recv_timeout(Duration::from_secs(5));
                Err(ConnectError::TimedOut(timeout.as_secs()))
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

#[cfg(test)]
mod tests {
    use windows::Win32::Devices::Bluetooth::{AF_BTH, BTHPROTO_RFCOMM};
    use windows::Win32::Networking::WinSock::{closesocket, socket, SOCK_STREAM};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn handles() -> u32 {
        let mut n = 0u32;
        unsafe {
            let _ = GetProcessHandleCount(GetCurrentProcess(), &mut n);
        }
        n
    }

    /// The WSA 10055 on 25 Dec was not this PC leaking sockets: opening and closing RFCOMM sockets
    /// the way HFP and PBAP do leaves the process's handle count flat. Local only: no connect,
    /// so nothing goes over the air.
    #[test]
    fn rfcomm_sockets_do_not_leak() {
        // HFP's open, which starts Winsock once
        let Ok(first) = bluetooth::hfp::builtin::btsock::open_raw() else {
            eprintln!("no Bluetooth socket provider: skipped");
            return;
        };
        bluetooth::hfp::builtin::btsock::close_raw(first);
        let before = handles();
        for _ in 0..500 {
            let s = bluetooth::hfp::builtin::btsock::open_raw().expect("HFP socket");
            bluetooth::hfp::builtin::btsock::shutdown_raw(s);
            bluetooth::hfp::builtin::btsock::close_raw(s);
            let p = unsafe { socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32) }.expect("PBAP socket");
            unsafe {
                let _ = closesocket(p);
            }
        }
        let after = handles();
        assert!(after <= before + 16, "handles grew from {before} to {after} over 1000 sockets");
    }
}
