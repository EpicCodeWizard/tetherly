//! A connection to a device port through csmuxd, for the lockdown handshake when csmuxd owns
//! the usbmux interface. Setup only: the video path never touches a socket.

use crate::link::ByteChannel;
use crate::plist::{Layout, Node};
use crate::usbmux::{self, Client, Ident, KeyOrder, Port, RESULT_OK, send_frame};
use logging::qpc::{freq, qpc};
use std::io::Read;
use std::net::TcpStream;
use std::time::Duration;

/// The mirror's requests to csmuxd (MessageType, ProgName, ClientVersionString), one dict line.
pub const CLIENT: Client = Client {
    port: Port::Fixed(usbmux::CSMUXD_PORT),
    ident: Ident {
        prog_name: "ContinuityScreen",
        client_version: "ContinuityScreen-1",
        order: KeyOrder::TypeProgVersion,
        lib_version: None,
        layout: Layout::DictLines,
    },
    app: "ContinuityScreen",
    conn_refused_hint: "ConnRefused",
    daemon: "csmuxd",
    not_listening: |port| format!("127.0.0.1:{port} not reachable"),
    io_timeout: None,
    max_frame: 1 << 20,
};

#[derive(Default)]
pub struct MuxdChannel {
    s: Option<TcpStream>,
}

/// DeviceID of the phone with serial `flat` (dashes removed) in a ListDevices reply, or -1.
pub fn find_device(reply: &Node, flat: &str) -> i64 {
    reply
        .get("DeviceList")
        .and_then(Node::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(usbmux::parse_device)
        .find(|d| usbmux::flat_serial(&d.udid).eq_ignore_ascii_case(flat))
        .map_or(-1, |d| d.device_id as i64)
}

impl MuxdChannel {
    /// Waits up to `wait_ms` for csmuxd to list the phone, then connects to the device port.
    pub fn connect(
        &mut self,
        serial: &str,
        device_port: u16,
        wait_ms: u64,
        log: &mut String,
    ) -> bool {
        self.close();
        let flat = usbmux::flat_serial(serial);
        let deadline = qpc() + wait_ms * freq() / 1000;
        let mut last = String::new();
        let mut attempt = 0;
        loop {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(100));
            }
            attempt += 1;
            if logging::console::mirror().quit() {
                return false;
            }
            if qpc() > deadline {
                *log += &format!(
                    "csmuxd: {}",
                    if last.is_empty() {
                        "phone not listed"
                    } else {
                        &last
                    }
                );
                return false;
            }
            let Ok(mut s) = CLIENT.open() else {
                last = format!("127.0.0.1:{} not reachable", usbmux::CSMUXD_PORT);
                continue;
            };
            let mut id = -1;
            if send_frame(&mut s, &CLIENT.request("ListDevices", &[]), 1) {
                if let Ok((reply, _)) = CLIENT.recv(&mut s) {
                    id = find_device(&reply, &flat);
                }
            }
            drop(s);
            if id < 0 {
                last = format!("phone {flat} not listed yet");
                continue;
            }
            let Ok(mut s) = CLIENT.open() else {
                continue;
            };
            let wire = usbmux::wire_port(device_port);
            let mut res = String::new();
            let ok = send_frame(
                &mut s,
                &CLIENT.request("Connect", &[("DeviceID", id), ("PortNumber", wire as i64)]),
                2,
            ) && CLIENT.recv(&mut s).is_ok_and(|(reply, _)| {
                res = reply.text("Number");
                reply.get_int("Number") == Some(RESULT_OK)
            });
            if !ok {
                last = format!(
                    "Connect to port {device_port} failed (result {})",
                    if res.is_empty() { "?" } else { &res }
                );
                continue;
            }
            self.s = Some(s);
            *log += &format!(
                "csmuxd: connected to device port {device_port} (DeviceID {id}, {attempt} attempt(s)); "
            );
            return true;
        }
    }

    pub fn close(&mut self) {
        self.s = None;
    }
}

impl ByteChannel for MuxdChannel {
    fn send_data(&mut self, p: &[u8]) -> bool {
        use std::io::Write;
        self.s.as_mut().is_some_and(|s| s.write_all(p).is_ok())
    }

    fn recv_data(&mut self, out: &mut Vec<u8>, timeout_ms: i32) -> bool {
        let Some(s) = self.s.as_mut() else {
            return false;
        };
        let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms.max(1) as u64)));
        let mut b = [0u8; 16384];
        match s.read(&mut b) {
            Ok(n) if n > 0 => {
                out.extend_from_slice(&b[..n]);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_device_by_flat_serial() {
        let entry = |id: i64, sn: &str| {
            Node::Dict(vec![
                ("DeviceID".into(), id.into()),
                ("MessageType".into(), "Attached".into()),
                (
                    "Properties".into(),
                    Node::Dict(vec![("DeviceID".into(), id.into()), ("SerialNumber".into(), sn.into())]),
                ),
            ])
        };
        let x = Node::Dict(vec![(
            "DeviceList".into(),
            Node::Array(vec![entry(3, "00008110-AAAA"), entry(9, "00008110-0000000000000001")]),
        )]);
        assert_eq!(find_device(&x, "000081100000000000000001"), 9);
        assert_eq!(find_device(&x, "00008110aaaa"), 3);
        assert_eq!(find_device(&x, "nope"), -1);
    }

    #[test]
    fn request_bytes() {
        let x = CLIENT.request("Connect", &[("DeviceID", 7), ("PortNumber", 0x7EF2)]);
        assert!(x.ends_with("<plist version=\"1.0\">\n<dict><key>MessageType</key><string>Connect</string><key>ProgName</key><string>ContinuityScreen</string><key>ClientVersionString</key><string>ContinuityScreen-1</string><key>DeviceID</key><integer>7</integer><key>PortNumber</key><integer>32498</integer></dict>\n</plist>\n"), "{x}");
    }
}
