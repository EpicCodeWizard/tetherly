//! A usbmux daemon on 127.0.0.1 with one iPhone on USB: `ListDevices`, `Listen` (with
//! `Attached`/`Detached` as the cable goes in and out), `ReadPairRecord`, `ReadBUID` and
//! `Connect`. `Connect` to the app's port (47140) is the data link, to 62078 lockdownd; both go
//! through the shaped cable. Every Tetherly usbmux client lands here once
//! `usb::usbmux::set_port_override` (or `TETHERLY_USBMUX_PORT`) names this port.

use crate::lockdownd;
use crate::MockPhone;
use plist::{Dictionary, Value};
use rand::Rng;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const LOCKDOWN_PORT: u16 = 62078;
/// The phone app's probe host (coordination): the PC holds a connection to it while the app is
/// open on the cable, and hears `{"t":"phone_net","up":bool}` on it.
pub const COORD_PORT: u16 = 47130;

/// What a `Listen` session hears.
#[derive(Clone, Copy, Debug)]
pub enum UsbEvent {
    Attached(i64),
    Detached(i64),
}

pub async fn run(m: Arc<MockPhone>, l: TcpListener) {
    loop {
        let Ok((c, _)) = l.accept().await else { return };
        let _ = c.set_nodelay(true);
        tokio::spawn(serve(m.clone(), c));
    }
}

async fn read_msg(c: &mut TcpStream) -> Option<(u32, Dictionary)> {
    let mut h = [0u8; 16];
    c.read_exact(&mut h).await.ok()?;
    let len = (u32::from_le_bytes(h[0..4].try_into().ok()?) as usize).checked_sub(16)?;
    if len > 1 << 20 {
        return None;
    }
    let tag = u32::from_le_bytes(h[12..16].try_into().ok()?);
    let mut b = vec![0u8; len];
    c.read_exact(&mut b).await.ok()?;
    Some((tag, Value::from_reader(std::io::Cursor::new(b)).ok()?.into_dictionary()?))
}

pub fn xml(v: Value) -> Vec<u8> {
    let mut b = Vec::new();
    let _ = v.to_writer_xml(&mut b);
    b
}

fn frame(tag: u32, d: Dictionary) -> Vec<u8> {
    let body = xml(Value::Dictionary(d));
    let mut h = Vec::with_capacity(16 + body.len());
    h.extend_from_slice(&((16 + body.len()) as u32).to_le_bytes());
    h.extend_from_slice(&1u32.to_le_bytes());
    h.extend_from_slice(&8u32.to_le_bytes());
    h.extend_from_slice(&tag.to_le_bytes());
    h.extend_from_slice(&body);
    h
}

pub fn dict(items: Vec<(&str, Value)>) -> Dictionary {
    let mut d = Dictionary::new();
    for (k, v) in items {
        d.insert(k.into(), v);
    }
    d
}

fn result(n: i64) -> Dictionary {
    dict(vec![("MessageType", Value::String("Result".into())), ("Number", Value::Integer(n.into()))])
}

fn device(m: &MockPhone, id: i64) -> Dictionary {
    let props = dict(vec![
        ("ConnectionSpeed", Value::Integer(480_000_000i64.into())),
        ("ConnectionType", Value::String("USB".into())),
        ("DeviceID", Value::Integer(id.into())),
        ("LocationID", Value::Integer(0x0110_0000i64.into())),
        ("ProductID", Value::Integer(0x12a8i64.into())),
        ("SerialNumber", Value::String(m.cfg.udid.clone())),
        ("USBSerialNumber", Value::String(m.cfg.udid.replace('-', ""))),
    ]);
    dict(vec![
        ("DeviceID", Value::Integer(id.into())),
        ("MessageType", Value::String("Attached".into())),
        ("Properties", Value::Dictionary(props)),
    ])
}

async fn serve(m: Arc<MockPhone>, mut c: TcpStream) {
    let Some((tag, d)) = read_msg(&mut c).await else { return };
    m.stats.add(&m.stats.usbmux_requests, 1);
    let kind = d.get("MessageType").and_then(Value::as_string).unwrap_or("").to_owned();
    match kind.as_str() {
        "ListDevices" => {
            let list: Vec<Value> = m.attached().map(|id| Value::Dictionary(device(&m, id))).into_iter().collect();
            let _ = c.write_all(&frame(tag, dict(vec![("DeviceList", Value::Array(list))]))).await;
        }
        "Listen" => {
            m.stats.add(&m.stats.listens, 1);
            let mut rx = m.usb_events.subscribe();
            if c.write_all(&frame(tag, result(0))).await.is_err() {
                return;
            }
            if let Some(id) = m.attached() {
                if c.write_all(&frame(0, device(&m, id))).await.is_err() {
                    return;
                }
            }
            let (mut rd, mut wr) = c.into_split();
            let mut sink = [0u8; 256];
            loop {
                tokio::select! {
                    r = rd.read(&mut sink) => if matches!(r, Ok(0) | Err(_)) { return },
                    e = rx.recv() => {
                        let f = match e {
                            Ok(UsbEvent::Attached(id)) => frame(0, device(&m, id)),
                            Ok(UsbEvent::Detached(id)) => frame(0, dict(vec![
                                ("DeviceID", Value::Integer(id.into())),
                                ("MessageType", Value::String("Detached".into())),
                            ])),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => return,
                        };
                        if wr.write_all(&f).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        "ReadPairRecord" => {
            if d.get("PairRecordID").and_then(Value::as_string) != Some(m.cfg.udid.as_str()) {
                let _ = c.write_all(&frame(tag, result(2))).await;
                return;
            }
            let p = lockdownd::pairing();
            let rec = dict(vec![
                ("DeviceCertificate", Value::Data(p.device_cert_pem.as_bytes().to_vec())),
                ("HostCertificate", Value::Data(p.host_cert_pem.as_bytes().to_vec())),
                ("HostID", Value::String(lockdownd::HOST_ID.into())),
                ("HostPrivateKey", Value::Data(p.host_key_pem.as_bytes().to_vec())),
                ("RootCertificate", Value::Data(p.host_cert_pem.as_bytes().to_vec())),
                ("SystemBUID", Value::String(lockdownd::BUID.into())),
                ("WiFiMACAddress", Value::String("02:00:00:4d:4f:43".into())),
            ]);
            let _ = c.write_all(&frame(tag, dict(vec![("PairRecordData", Value::Data(xml(Value::Dictionary(rec))))]))).await;
        }
        "ReadBUID" => {
            let _ = c.write_all(&frame(tag, dict(vec![("BUID", Value::String(lockdownd::BUID.into()))]))).await;
        }
        "Connect" => {
            m.stats.add(&m.stats.connects, 1);
            let port = (d.get("PortNumber").and_then(Value::as_signed_integer).unwrap_or(0) as u16).swap_bytes();
            let id = d.get("DeviceID").and_then(Value::as_signed_integer).unwrap_or(-1);
            *m.stats.connect_ports.lock().unwrap_or_else(|e| e.into_inner()).entry(port).or_default() += 1;
            let shape = m.shaper.get();
            if shape.connect_ms > 0 {
                tokio::time::sleep(Duration::from_millis(shape.connect_ms)).await;
            }
            // BADDEV: unplugged, or the id of an earlier plug-in
            if m.attached() != Some(id) {
                let _ = c.write_all(&frame(tag, result(2))).await;
                return;
            }
            let kill = m.epoch();
            match port {
                datalink::wire::DATA_PORT => {
                    let refuse = !m.app_open.load(Ordering::Relaxed) || (shape.refuse_prob > 0.0 && rand::thread_rng().gen_bool(shape.refuse_prob.min(1.0)));
                    if refuse {
                        m.stats.add(&m.stats.refused, 1);
                        let _ = c.write_all(&frame(tag, result(3))).await;
                        return;
                    }
                    if c.write_all(&frame(tag, result(0))).await.is_err() {
                        return;
                    }
                    let io = m.shaper.wrap(c, kill);
                    m.phone.clone().serve_conn(io).await;
                }
                COORD_PORT => {
                    if !m.app_open.load(Ordering::Relaxed) {
                        m.stats.add(&m.stats.refused, 1);
                        let _ = c.write_all(&frame(tag, result(3))).await;
                        return;
                    }
                    if c.write_all(&frame(tag, result(0))).await.is_err() {
                        return;
                    }
                    let io = m.shaper.wrap(c, kill);
                    coord(m.clone(), io).await;
                }
                LOCKDOWN_PORT => {
                    if c.write_all(&frame(tag, result(0))).await.is_err() {
                        return;
                    }
                    let io = m.shaper.wrap(c, kill);
                    lockdownd::serve(m.clone(), io).await;
                }
                _ => {
                    let _ = c.write_all(&frame(tag, result(3))).await;
                }
            }
        }
        _ => {
            let _ = c.write_all(&frame(tag, result(1))).await;
        }
    }
}

/// One coordination connection at a time, as the phone keeps it: a new one replaces the old.
/// Says the phone's network is up, then holds the connection and logs what the PC sends.
async fn coord<S>(m: Arc<MockPhone>, io: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    use tokio::io::AsyncBufReadExt;
    let mine = tokio_util::sync::CancellationToken::new();
    if let Some(old) = m.coord.lock().unwrap_or_else(|e| e.into_inner()).replace(mine.clone()) {
        old.cancel();
    }
    let (r, mut w) = tokio::io::split(io);
    if w.write_all(b"{\"t\":\"phone_net\",\"up\":true}\n").await.is_err() {
        return;
    }
    let mut lines = tokio::io::BufReader::new(r).lines();
    loop {
        tokio::select! {
            l = lines.next_line() => match l {
                Ok(Some(l)) => m.stats.note(format!("coordination: {l}")),
                _ => return,
            },
            _ = mine.cancelled() => return,
        }
    }
}
