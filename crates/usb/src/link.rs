//! Minimal usbmux link on the phone's usbmux interface (FF/FE/02): VERSION (v1 header), SETUP
//! (v2, 0xFEEDFACE) and enough of the TCP-like protocol to reach a device port. Big-endian.

use crate::libusb0::{self, Handle};

/// A byte stream to one device port: our own usbmux link, or a connection through csmuxd.
pub trait ByteChannel {
    fn send_data(&mut self, p: &[u8]) -> bool;
    fn recv_data(&mut self, out: &mut Vec<u8>, timeout_ms: i32) -> bool;
}

pub const PROTO_VERSION: u32 = 0;
pub const PROTO_CONTROL: u32 = 1;
pub const PROTO_SETUP: u32 = 2;
pub const PROTO_TCP: u32 = 6;
pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const ACK: u8 = 0x10;

pub fn be32(p: &mut [u8], v: u32) {
    p[..4].copy_from_slice(&v.to_be_bytes());
}
pub fn be16(p: &mut [u8], v: u16) {
    p[..2].copy_from_slice(&v.to_be_bytes());
}
pub fn rbe32(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap())
}
pub fn rbe16(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}

fn hex(p: &[u8]) -> String {
    p.iter().take(48).map(|b| format!("{b:02x} ")).collect()
}

pub struct UsbmuxLink {
    h: Handle,
    iface: u8,
    ep_in: u8,
    ep_out: u8,
    version: u32,
    tx_seq: u16,
    rx_seq: u16,
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    in_buf: Vec<u8>,
}

impl Default for UsbmuxLink {
    fn default() -> Self {
        UsbmuxLink {
            h: std::ptr::null_mut(),
            iface: 0,
            ep_in: 0,
            ep_out: 0,
            version: 0,
            tx_seq: 0,
            rx_seq: 0,
            sport: 0,
            dport: 0,
            seq: 0,
            ack: 0,
            in_buf: Vec::new(),
        }
    }
}

unsafe impl Send for UsbmuxLink {}

pub fn encode_packet(
    version: u32,
    proto: u32,
    tx_seq: u16,
    rx_seq: u16,
    payload: &[u8],
) -> Vec<u8> {
    let hdr = if version >= 2 { 16 } else { 8 };
    let mut v = vec![0u8; hdr + payload.len()];
    be32(&mut v, proto);
    be32(&mut v[4..], (hdr + payload.len()) as u32);
    if version >= 2 {
        be32(&mut v[8..], 0xFEED_FACE);
        be16(&mut v[12..], tx_seq);
        be16(&mut v[14..], rx_seq);
    }
    v[hdr..].copy_from_slice(payload);
    v
}

pub fn encode_tcp(
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window_bytes: u32,
    data: &[u8],
) -> Vec<u8> {
    let mut v = vec![0u8; 20 + data.len()];
    be16(&mut v, sport);
    be16(&mut v[2..], dport);
    be32(&mut v[4..], seq);
    be32(&mut v[8..], ack);
    v[12] = 5 << 4;
    v[13] = flags;
    be16(&mut v[14..], (window_bytes >> 8).min(0xFFFF) as u16); // usbmuxd scales by 256
    v[20..].copy_from_slice(data);
    v
}

impl UsbmuxLink {
    pub fn version(&self) -> u32 {
        self.version
    }

    fn send_packet(&mut self, proto: u32, payload: &[u8]) -> bool {
        let hdr = if self.version >= 2 { 16 } else { 8 };
        if hdr + payload.len() > 65536 {
            return false;
        }
        if self.version >= 2 && proto == PROTO_SETUP {
            self.tx_seq = 0;
            self.rx_seq = 0xFFFF;
        }
        let mut v = encode_packet(self.version, proto, self.tx_seq, self.rx_seq, payload);
        if self.version >= 2 {
            self.tx_seq = self.tx_seq.wrapping_add(1);
        }
        let r = unsafe {
            (libusb0::api().usb_bulk_write)(
                self.h,
                self.ep_out as i32,
                v.as_mut_ptr() as *mut _,
                v.len() as i32,
                1000,
            )
        };
        r == v.len() as i32
    }

    fn read_packet(&mut self, timeout_ms: i32) -> Option<(u32, Vec<u8>)> {
        let hdr = if self.version >= 2 { 16 } else { 8 };
        loop {
            if self.in_buf.len() >= hdr {
                let len = rbe32(&self.in_buf[4..]) as usize;
                if len < hdr || len > (1 << 20) {
                    self.in_buf.clear();
                    return None;
                }
                if self.in_buf.len() >= len {
                    let proto = rbe32(&self.in_buf);
                    if self.version >= 2 {
                        self.rx_seq = rbe16(&self.in_buf[12..]);
                    }
                    let pl = self.in_buf[hdr..len].to_vec();
                    self.in_buf.drain(..len);
                    return Some((proto, pl));
                }
            }
            let mut b = [0u8; 16384];
            let r = unsafe {
                (libusb0::api().usb_bulk_read)(
                    self.h,
                    self.ep_in as i32,
                    b.as_mut_ptr() as *mut _,
                    b.len() as i32,
                    timeout_ms,
                )
            };
            if r <= 0 {
                return None;
            }
            self.in_buf.extend_from_slice(&b[..r as usize]);
        }
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn open(&mut self, h: Handle, iface: u8, ep_in: u8, ep_out: u8, log: &mut String) -> bool {
        *self = UsbmuxLink {
            h,
            iface,
            ep_in,
            ep_out,
            ..Default::default()
        };
        let a = libusb0::api();
        let c = unsafe { (a.usb_claim_interface)(h, iface as i32) };
        *log += &format!("usbmux: claim interface {iface}: {c}; ");
        if c < 0 {
            return false;
        }
        // VERSION (v1 header): major 2, minor 0, padding 0.
        let mut v = [0u8; 12];
        be32(&mut v, 2);
        if !self.send_packet(PROTO_VERSION, &v) {
            *log += &format!("VERSION write failed: {}", a.last_error());
            return false;
        }
        let Some((proto, pl)) = self.read_packet(2000) else {
            *log += "no VERSION reply";
            return false;
        };
        *log += &format!("reply proto {proto}: {}; ", hex(&pl));
        if proto != PROTO_VERSION || pl.len() < 8 {
            return false;
        }
        self.version = rbe32(&pl);
        *log += &format!(
            "device usbmux version {}.{}; ",
            self.version,
            rbe32(&pl[4..])
        );
        if self.version >= 2 {
            if !self.send_packet(PROTO_SETUP, &[0x07]) {
                *log += "SETUP write failed";
                return false;
            }
            *log += "SETUP sent; ";
        }
        true
    }

    fn send_tcp(&mut self, flags: u8, data: &[u8]) -> bool {
        if 20 + data.len() > 65000 {
            return data.chunks(32768).all(|c| self.send_tcp(flags, c));
        }
        let t = encode_tcp(
            self.sport, self.dport, self.seq, self.ack, flags, 131072, data,
        );
        let ok = self.send_packet(PROTO_TCP, &t);
        self.seq = self.seq.wrapping_add(data.len() as u32);
        ok
    }

    pub fn connect(&mut self, port: u16, log: &mut String) -> bool {
        self.sport = 0x4567;
        self.dport = port;
        self.seq = 0;
        self.ack = 0;
        if !self.send_tcp(SYN, &[]) {
            return false;
        }
        for _ in 0..20 {
            let Some((proto, pl)) = self.read_packet(1000) else {
                break;
            };
            if proto == PROTO_TCP && pl.len() >= 20 {
                let fl = pl[13];
                *log += &format!("tcp from device flags 0x{fl:02x}; ");
                if fl & (SYN | ACK) == (SYN | ACK) {
                    self.ack = rbe32(&pl[4..]).wrapping_add(1);
                    self.seq = 1;
                    self.send_tcp(ACK, &[]);
                    return true;
                }
                if fl & RST != 0 {
                    return false;
                }
            } else {
                *log += &format!("packet proto {proto} ({} bytes): {}; ", pl.len(), hex(&pl));
            }
        }
        false
    }

    pub fn close(&mut self) {
        if !self.h.is_null() && self.dport != 0 {
            self.send_tcp(RST, &[]);
        }
        if !self.h.is_null() {
            unsafe { (libusb0::api().usb_release_interface)(self.h, self.iface as i32) };
        }
        self.h = std::ptr::null_mut();
        self.dport = 0;
        self.version = 0;
        self.in_buf.clear();
    }
}

impl ByteChannel for UsbmuxLink {
    /// The device rejects PSH.
    fn send_data(&mut self, p: &[u8]) -> bool {
        self.send_tcp(ACK, p)
    }

    fn recv_data(&mut self, out: &mut Vec<u8>, timeout_ms: i32) -> bool {
        while let Some((proto, pl)) = self.read_packet(timeout_ms) {
            if proto != PROTO_TCP || pl.len() < 20 {
                continue;
            }
            let off = (pl[12] >> 4) as usize * 4;
            logging::verbose!(logging::console::mirror();
                "  [mux rx] tcp seq {} ack {} flags 0x{:02x} payload {}",
                rbe32(&pl[4..]),
                rbe32(&pl[8..]),
                pl[13],
                pl.len().saturating_sub(off)
            );
            if pl.len() > off {
                out.extend_from_slice(&pl[off..]);
                self.ack = self.ack.wrapping_add((pl.len() - off) as u32);
                self.send_tcp(ACK, &[]);
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        let v1 = encode_packet(
            0,
            PROTO_VERSION,
            0,
            0,
            &[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        assert_eq!(&v1[..8], &[0, 0, 0, 0, 0, 0, 0, 20]);
        let v2 = encode_packet(2, PROTO_SETUP, 0, 0xFFFF, &[7]);
        assert_eq!(
            v2,
            vec![
                0, 0, 0, 2, 0, 0, 0, 17, 0xFE, 0xED, 0xFA, 0xCE, 0, 0, 0xFF, 0xFF, 7
            ]
        );
        let t = encode_tcp(0x4567, 62078, 1, 2, SYN, 131072, &[]);
        assert_eq!(
            t,
            vec![
                0x45, 0x67, 0xF2, 0x7E, 0, 0, 0, 1, 0, 0, 0, 2, 0x50, 0x02, 0x02, 0x00, 0, 0, 0, 0
            ]
        );
    }
}
