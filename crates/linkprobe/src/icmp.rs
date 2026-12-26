//! ICMP echo with a payload through IcmpSendEcho2Ex (no raw socket, no admin, no ping.exe).
//! The phone's kernel echoes the payload, so a PING text sent here and seen again in the reply
//! proves the payload channel in the PC -> phone direction. The phone -> PC direction would
//! need a raw socket (Administrator) to read and is reported as n/a.

use std::net::Ipv4Addr;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct EchoReply {
    pub rtt: Duration,
    /// The reply carried exactly the payload that was sent.
    pub payload_echoed: bool,
}

/// One echo from `src` (0.0.0.0 = any) to `dst`. Blocking: call from spawn_blocking.
#[cfg(windows)]
pub fn echo(src: Ipv4Addr, dst: Ipv4Addr, payload: &[u8], timeout: Duration) -> Result<EchoReply, String> {
    use windows::Win32::NetworkManagement::IpHelper::{IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho2Ex, ICMP_ECHO_REPLY};
    if payload.len() > 1400 {
        return Err("payload too large".into());
    }
    // SAFETY: the handle is closed below; the reply buffer is large enough for one reply
    // (ICMP_ECHO_REPLY + payload + 8 bytes of ICMP error data), 8-aligned.
    unsafe {
        let h = IcmpCreateFile().map_err(|e| format!("IcmpCreateFile: {e}"))?;
        let size = std::mem::size_of::<ICMP_ECHO_REPLY>() + payload.len() + 8 + 64;
        let mut buf = vec![0u64; size.div_ceil(8)];
        let n = IcmpSendEcho2Ex(
            h,
            None,
            None,
            None,
            u32::from_ne_bytes(src.octets()),
            u32::from_ne_bytes(dst.octets()),
            payload.as_ptr() as *const _,
            payload.len() as u16,
            None,
            buf.as_mut_ptr() as *mut _,
            (buf.len() * 8) as u32,
            timeout.as_millis().clamp(1, 60_000) as u32,
        );
        let err = std::io::Error::last_os_error();
        let _ = IcmpCloseHandle(h);
        if n == 0 {
            return Err(format!("no echo reply ({err})"));
        }
        let r = &*(buf.as_ptr() as *const ICMP_ECHO_REPLY);
        if r.Status != 0 {
            return Err(format!("ICMP status {}", r.Status));
        }
        let data = if r.Data.is_null() { &[][..] } else { std::slice::from_raw_parts(r.Data as *const u8, r.DataSize as usize) };
        let rtt = Duration::from_millis(r.RoundTripTime as u64);
        Ok(EchoReply { rtt, payload_echoed: data == payload })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn loopback_echo_carries_payload() {
        let r = super::echo(
            "127.0.0.1".parse().unwrap(),
            "127.0.0.1".parse().unwrap(),
            b"P2P1|icmp|win|PING|00|x",
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        assert!(r.payload_echoed);
    }
}
