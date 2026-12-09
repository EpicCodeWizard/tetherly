//! lockdownd (port 62078 on the phone, reached through usbmux): its framing (a 4-byte
//! big-endian length, then a plist), the unpaired GetValue queries, the pair record and the two
//! TLS sessions: rustls over a usbmux socket (phone status) and SChannel over the mirror's own
//! usbmux link.
//!
//! The pair record never leaves memory: it is not printed, logged, copied to disk or given a
//! `Debug` impl, and its key bytes are wiped on drop.

pub mod schannel;
pub mod tls;

use crate::plist::{self, Node, Writer};
use crate::usbmux::Client;
use std::io::{Read, Write};
use std::net::TcpStream;

pub const PORT: u16 = 62078;

pub fn send(s: &mut impl Write, xml: &str) -> bool {
    let mut m = Vec::with_capacity(4 + xml.len());
    m.extend_from_slice(&(xml.len() as u32).to_be_bytes());
    m.extend_from_slice(xml.as_bytes());
    s.write_all(&m).is_ok()
}

/// One reply of at most `max` bytes.
pub fn recv(s: &mut impl Read, max: u32) -> Result<Node, String> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)
        .map_err(|_| "lockdownd closed the connection".to_string())?;
    let n = u32::from_be_bytes(len);
    if n == 0 || n > max {
        return Err("bad lockdownd frame length".into());
    }
    let mut body = vec![0u8; n as usize];
    s.read_exact(&mut body)
        .map_err(|_| "short lockdownd frame".to_string())?;
    plist::parse(&body).ok_or_else(|| "unparseable lockdownd reply".to_string())
}

/// GetValue(DeviceName) without pairing or a session, labelled with the client's ProgName.
pub fn query_device_name(client: &Client, device_id: u32) -> Result<String, String> {
    let mut s: TcpStream = client.connect_device(device_id, PORT)?;
    let label = client.ident.prog_name;
    let q = Writer::default().kv("Label", label).kv("Request", "QueryType").finish();
    if !send(&mut s, &q) {
        return Err("lockdownd closed the connection".into());
    }
    recv(&mut s, 1 << 20)?;
    let g = Writer::default()
        .kv("Label", label)
        .kv("Key", "DeviceName")
        .kv("Request", "GetValue")
        .finish();
    if !send(&mut s, &g) {
        return Err("lockdownd closed the connection".into());
    }
    let v = recv(&mut s, 1 << 20)?;
    if let Some(n) = v.get_string("Value") {
        if n.is_empty() {
            Err(String::new())
        } else {
            Ok(n.to_string())
        }
    } else if let Some(e) = v.get_string("Error") {
        Err(format!("lockdownd GetValue(DeviceName): {e}"))
    } else {
        Err(String::new())
    }
}

/// The host side of a pairing: what StartSession and the TLS client identity need.
pub struct PairRecord {
    pub host_id: String,
    pub system_buid: String,
    pub host_cert_pem: Vec<u8>,
    pub host_key_pem: Vec<u8>,
}

impl Drop for PairRecord {
    fn drop(&mut self) {
        // best effort: do not leave the key bytes in freed memory
        wipe(&mut self.host_key_pem);
    }
}

pub fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        unsafe { std::ptr::write_volatile(x, 0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairRecordError {
    /// Not a plist dict.
    Malformed,
    /// No host certificate or key.
    Incomplete,
}

impl PairRecord {
    /// XML or binary. Errors never carry any of the record's contents.
    pub fn parse(bytes: &[u8]) -> Result<PairRecord, PairRecordError> {
        let d = plist::parse_any(bytes).ok_or(PairRecordError::Malformed)?;
        if !matches!(d, Node::Dict(_)) {
            return Err(PairRecordError::Malformed);
        }
        let s = |k: &str| d.get_string(k).unwrap_or_default().to_string();
        let b = |k: &str| d.get_data(k).map(<[u8]>::to_vec).unwrap_or_default();
        let pr = PairRecord {
            host_id: s("HostID"),
            system_buid: s("SystemBUID"),
            host_cert_pem: b("HostCertificate"),
            host_key_pem: b("HostPrivateKey"),
        };
        let mut d = d;
        wipe_node(&mut d);
        if pr.host_cert_pem.is_empty() || pr.host_key_pem.is_empty() {
            return Err(PairRecordError::Incomplete);
        }
        Ok(pr)
    }
}

fn wipe_node(n: &mut Node) {
    match n {
        Node::Data(d) => wipe(d),
        Node::Dict(kv) => kv.iter_mut().for_each(|(_, v)| wipe_node(v)),
        Node::Array(a) => a.iter_mut().for_each(wipe_node),
        _ => {}
    }
}

/// Where Apple's service keeps pair records: %ProgramData%\Apple\Lockdown.
pub fn pair_record_dir() -> std::path::PathBuf {
    // the known folder, not the environment variable
    tetherly_windows::setup::sys::program_data().join("Apple").join("Lockdown")
}

pub fn pair_record_path(udid: &str) -> std::path::PathBuf {
    pair_record_dir().join(format!("{udid}.plist"))
}

/// The record from Apple's folder; the file bytes are wiped after parsing.
pub fn load_pair_record(udid: &str) -> Result<PairRecord, String> {
    let p = pair_record_path(udid);
    let mut b = std::fs::read(&p).unwrap_or_default();
    if b.is_empty() {
        return Err(format!(
            "no pair record for {udid} in {}\\ (trust this PC once with the Apple Devices app / iTunes, or pair with pymobiledevice3)",
            pair_record_dir().display()
        ));
    }
    let r = PairRecord::parse(&b);
    wipe(&mut b);
    match r {
        Ok(pr) if !pr.host_id.is_empty() => Ok(pr),
        Err(PairRecordError::Malformed) => Err("pair record: malformed plist".into()),
        _ => Err("pair record lacks HostID / HostCertificate / HostPrivateKey".into()),
    }
}

/// lockdownd on tokio.
pub mod aio {
    use super::{PairRecord, PairRecordError};
    use crate::plist::{self, Node};
    use crate::usbmux::Ident;
    use crate::usbmux::aio::{MAX_BODY, connect_tcp, exchange};
    use std::io;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    /// One request and its reply (XML or binary), at most 1 MiB.
    pub async fn request<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, body: &[u8]) -> io::Result<Node> {
        s.write_all(&(body.len() as u32).to_be_bytes()).await?;
        s.write_all(body).await?;
        s.flush().await?;
        let mut len = [0u8; 4];
        s.read_exact(&mut len).await?;
        let n = u32::from_be_bytes(len) as usize;
        if n == 0 || n > MAX_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad lockdown reply length {n}"),
            ));
        }
        let mut reply = vec![0u8; n];
        s.read_exact(&mut reply).await?;
        plist::parse_any(&reply)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unreadable lockdown reply"))
    }

    /// `Ok(None)`: no record for this phone. `Ok(Some(None))`: the record lacks the cert or key.
    pub async fn read_pair_record(mux: &str, ident: &Ident, udid: &str) -> io::Result<Option<Option<PairRecord>>> {
        let mut c = connect_tcp(mux).await?;
        let msg = ident.request_with("ReadPairRecord", &[("PairRecordID", Node::from(udid))]);
        let mut r = exchange(&mut c, msg.as_bytes(), 2).await?;
        let rec = match r.get_data("PairRecordData") {
            None => return Ok(None),
            Some(data) => PairRecord::parse(data),
        };
        if let Node::Dict(kv) = &mut r {
            for (_, v) in kv.iter_mut() {
                if let Node::Data(d) = v {
                    super::wipe(d);
                }
            }
        }
        match rec {
            Ok(pr) => Ok(Some(Some(pr))),
            Err(PairRecordError::Incomplete) => Ok(Some(None)),
            Err(PairRecordError::Malformed) => Ok(None),
        }
    }

    /// Whether usbmux has a usable pairing record for this phone. The record itself is dropped
    /// unread.
    pub async fn pair_record_present(mux: &str, ident: &Ident, udid: &str) -> io::Result<bool> {
        Ok(matches!(read_pair_record(mux, ident, udid).await?, Some(Some(_))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(binary: bool, with_key: bool) -> Vec<u8> {
        let mut d = ::plist::Dictionary::new();
        d.insert("HostID".into(), "HOST-ID".into());
        d.insert("SystemBUID".into(), "BUID".into());
        d.insert(
            "HostCertificate".into(),
            ::plist::Value::Data(b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n".to_vec()),
        );
        if with_key {
            d.insert(
                "HostPrivateKey".into(),
                ::plist::Value::Data(b"-----BEGIN RSA PRIVATE KEY-----\nAA==\n-----END RSA PRIVATE KEY-----\n".to_vec()),
            );
        }
        let v = ::plist::Value::Dictionary(d);
        let mut buf = Vec::new();
        if binary {
            v.to_writer_binary(&mut buf).unwrap();
        } else {
            v.to_writer_xml(&mut buf).unwrap();
        }
        buf
    }

    #[test]
    fn synthetic_pair_record() {
        for binary in [true, false] {
            let pr = PairRecord::parse(&record(binary, true)).unwrap();
            assert_eq!(pr.host_id, "HOST-ID");
            assert_eq!(pr.system_buid, "BUID");
            assert!(pr.host_key_pem.starts_with(b"-----BEGIN RSA"));
            assert_eq!(PairRecord::parse(&record(binary, false)).err(), Some(PairRecordError::Incomplete));
        }
        assert_eq!(PairRecord::parse(b"nonsense").err(), Some(PairRecordError::Malformed));
    }

    #[test]
    fn framing_round_trip() {
        let mut buf = Vec::new();
        assert!(send(&mut buf, "<plist version=\"1.0\"><dict><key>Value</key><string>X</string></dict></plist>"));
        assert_eq!(recv(&mut &buf[..], 1 << 20).unwrap().get_string("Value"), Some("X"));
        assert!(recv(&mut &buf[..], 8).is_err());
    }
}
