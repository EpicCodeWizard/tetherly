//! Minimal mDNS / DNS-SD responder for `_airplay._tcp` and `_raop._tcp`, the fallback when
//! Windows' DnsServiceRegister fails.
//!
//! Only what discovery needs: answer PTR/SRV/TXT/A/ANY questions for our names, announce
//! twice on start and send a goodbye (TTL 0) on stop. Names are written uncompressed;
//! the parser follows compression pointers because queries use them.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;
pub const T_A: u16 = 1;
pub const T_PTR: u16 = 12;
pub const T_TXT: u16 = 16;
pub const T_SRV: u16 = 33;
pub const T_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CACHE_FLUSH: u16 = 0x8000;
pub const AIRPLAY: &str = "_airplay._tcp.local";
pub const RAOP: &str = "_raop._tcp.local";
const META: &str = "_services._dns-sd._udp.local";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RData {
    A(Ipv4Addr),
    Ptr(String),
    Txt(Vec<Vec<u8>>),
    Srv { priority: u16, weight: u16, port: u16, target: String },
    Other(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub name: String,
    pub rtype: u16,
    /// Class including the cache flush bit.
    pub class: u16,
    pub ttl: u32,
    pub data: RData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub name: String,
    pub qtype: u16,
    /// Class including the unicast response (QU) bit.
    pub qclass: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authority: Vec<Record>,
    pub additional: Vec<Record>,
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    for label in name.split('.').filter(|l| !l.is_empty()) {
        let b = label.as_bytes();
        let n = b.len().min(63);
        out.push(n as u8);
        out.extend_from_slice(&b[..n]);
    }
    out.push(0);
}

fn put_record(out: &mut Vec<u8>, r: &Record) {
    put_name(out, &r.name);
    out.extend_from_slice(&r.rtype.to_be_bytes());
    out.extend_from_slice(&r.class.to_be_bytes());
    out.extend_from_slice(&r.ttl.to_be_bytes());
    let mut d = Vec::new();
    match &r.data {
        RData::A(ip) => d.extend_from_slice(&ip.octets()),
        RData::Ptr(n) => put_name(&mut d, n),
        RData::Txt(items) => {
            for i in items {
                let n = i.len().min(255);
                d.push(n as u8);
                d.extend_from_slice(&i[..n]);
            }
            if items.is_empty() {
                d.push(0);
            }
        }
        RData::Srv { priority, weight, port, target } => {
            d.extend_from_slice(&priority.to_be_bytes());
            d.extend_from_slice(&weight.to_be_bytes());
            d.extend_from_slice(&port.to_be_bytes());
            put_name(&mut d, target);
        }
        RData::Other(b) => d.extend_from_slice(b),
    }
    out.extend_from_slice(&(d.len() as u16).to_be_bytes());
    out.extend_from_slice(&d);
}

impl Message {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.flags.to_be_bytes());
        for n in [self.questions.len(), self.answers.len(), self.authority.len(), self.additional.len()] {
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        for q in &self.questions {
            put_name(&mut out, &q.name);
            out.extend_from_slice(&q.qtype.to_be_bytes());
            out.extend_from_slice(&q.qclass.to_be_bytes());
        }
        for r in self.answers.iter().chain(&self.authority).chain(&self.additional) {
            put_record(&mut out, r);
        }
        out
    }

    pub fn decode(b: &[u8]) -> Result<Message, String> {
        let mut p = Parser { b, pos: 0 };
        let id = p.u16()?;
        let flags = p.u16()?;
        let counts = [p.u16()?, p.u16()?, p.u16()?, p.u16()?];
        let mut m = Message { id, flags, ..Default::default() };
        for _ in 0..counts[0] {
            let name = p.name()?;
            m.questions.push(Question { name, qtype: p.u16()?, qclass: p.u16()? });
        }
        for (i, list) in [&mut m.answers, &mut m.authority, &mut m.additional].into_iter().enumerate() {
            for _ in 0..counts[i + 1] {
                list.push(p.record()?);
            }
        }
        Ok(m)
    }

    pub fn is_response(&self) -> bool {
        self.flags & 0x8000 != 0
    }
}

struct Parser<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let s = self.b.get(self.pos..self.pos + n).ok_or("dns: truncated")?;
        self.pos += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, String> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes(s.try_into().unwrap()))
    }
    fn name(&mut self) -> Result<String, String> {
        let (n, end) = read_name(self.b, self.pos)?;
        self.pos = end;
        Ok(n)
    }
    fn record(&mut self) -> Result<Record, String> {
        let name = self.name()?;
        let rtype = self.u16()?;
        let class = self.u16()?;
        let ttl = self.u32()?;
        let len = self.u16()? as usize;
        let start = self.pos;
        let raw = self.take(len)?.to_vec();
        let data = match rtype {
            T_A if len == 4 => RData::A(Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3])),
            T_PTR => RData::Ptr(read_name(self.b, start)?.0),
            T_TXT => {
                let mut items = Vec::new();
                let mut i = 0;
                while i < raw.len() {
                    let n = raw[i] as usize;
                    items.push(raw.get(i + 1..i + 1 + n).ok_or("dns: bad txt")?.to_vec());
                    i += 1 + n;
                }
                RData::Txt(items)
            }
            T_SRV if len >= 7 => RData::Srv {
                priority: u16::from_be_bytes([raw[0], raw[1]]),
                weight: u16::from_be_bytes([raw[2], raw[3]]),
                port: u16::from_be_bytes([raw[4], raw[5]]),
                target: read_name(self.b, start + 6)?.0,
            },
            _ => RData::Other(raw),
        };
        Ok(Record { name, rtype, class, ttl, data })
    }
}

/// Reads a possibly compressed name; returns it and the offset after it in place.
fn read_name(b: &[u8], mut pos: usize) -> Result<(String, usize), String> {
    let mut labels: Vec<String> = Vec::new();
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *b.get(pos).ok_or("dns: truncated name")? as usize;
        if len == 0 {
            pos += 1;
            break;
        }
        if len & 0xc0 == 0xc0 {
            let lo = *b.get(pos + 1).ok_or("dns: truncated pointer")? as usize;
            if end.is_none() {
                end = Some(pos + 2);
            }
            jumps += 1;
            if jumps > 32 {
                return Err("dns: pointer loop".into());
            }
            pos = ((len & 0x3f) << 8) | lo;
            continue;
        }
        let l = b.get(pos + 1..pos + 1 + len).ok_or("dns: truncated label")?;
        labels.push(String::from_utf8_lossy(l).into_owned());
        pos += 1 + len;
    }
    Ok((labels.join("."), end.unwrap_or(pos)))
}

/// One advertised service instance.
#[derive(Clone, Debug)]
pub struct Service {
    /// Instance label, without dots.
    pub instance: String,
    /// For example [`AIRPLAY`].
    pub service_type: String,
    pub port: u16,
    pub txt: Vec<String>,
}

impl Service {
    pub fn full_name(&self) -> String {
        format!("{}.{}", self.instance, self.service_type)
    }
}

/// Everything we announce.
#[derive(Clone, Debug)]
pub struct Advert {
    /// Host name ending in `.local`.
    pub host: String,
    pub ip: Ipv4Addr,
    pub services: Vec<Service>,
}

pub fn txt_items(txt: &[String]) -> Vec<Vec<u8>> {
    txt.iter().map(|s| s.as_bytes().to_vec()).collect()
}

/// TTLs per RFC 6762: 120 s for host bound records, 4500 s for the rest.
impl Advert {
    fn service_records(&self, s: &Service, goodbye: bool) -> Vec<Record> {
        let t = |ttl: u32| if goodbye { 0 } else { ttl };
        vec![
            Record { name: s.service_type.clone(), rtype: T_PTR, class: CLASS_IN, ttl: t(4500), data: RData::Ptr(s.full_name()) },
            Record {
                name: s.full_name(),
                rtype: T_SRV,
                class: CLASS_IN | CACHE_FLUSH,
                ttl: t(120),
                data: RData::Srv { priority: 0, weight: 0, port: s.port, target: self.host.clone() },
            },
            Record { name: s.full_name(), rtype: T_TXT, class: CLASS_IN | CACHE_FLUSH, ttl: t(4500), data: RData::Txt(txt_items(&s.txt)) },
        ]
    }

    fn host_record(&self, goodbye: bool) -> Record {
        Record { name: self.host.clone(), rtype: T_A, class: CLASS_IN | CACHE_FLUSH, ttl: if goodbye { 0 } else { 120 }, data: RData::A(self.ip) }
    }

    fn response(&self, answers: Vec<Record>) -> Message {
        Message { id: 0, flags: 0x8400, answers, ..Default::default() }
    }

    /// Unsolicited announcement (or goodbye) of all records.
    pub fn announcement(&self, goodbye: bool) -> Message {
        let mut a = Vec::new();
        for s in &self.services {
            a.extend(self.service_records(s, goodbye));
        }
        a.push(self.host_record(goodbye));
        self.response(a)
    }

    /// Our answer to a query, if any question is about us. The bool asks for a unicast reply.
    pub fn answer(&self, q: &Message) -> Option<(Message, bool)> {
        if q.is_response() {
            return None;
        }
        let eq = |a: &str, b: &str| a.trim_end_matches('.').eq_ignore_ascii_case(b);
        let mut out: Vec<Record> = Vec::new();
        let mut unicast = false;
        let push = |out: &mut Vec<Record>, r: Record| {
            if !out.contains(&r) {
                out.push(r);
            }
        };
        for qu in &q.questions {
            let any = qu.qtype == T_ANY;
            let mut hit = false;
            if eq(&qu.name, META) && (any || qu.qtype == T_PTR) {
                for s in &self.services {
                    push(&mut out, Record { name: META.into(), rtype: T_PTR, class: CLASS_IN, ttl: 4500, data: RData::Ptr(s.service_type.clone()) });
                }
                hit = true;
            }
            for s in &self.services {
                let by_type = eq(&qu.name, &s.service_type) && (any || qu.qtype == T_PTR);
                let by_name = eq(&qu.name, &s.full_name()) && (any || qu.qtype == T_SRV || qu.qtype == T_TXT);
                if by_type || by_name {
                    for r in self.service_records(s, false) {
                        push(&mut out, r);
                    }
                    push(&mut out, self.host_record(false));
                    hit = true;
                }
            }
            if eq(&qu.name, &self.host) && (any || qu.qtype == T_A) {
                push(&mut out, self.host_record(false));
                hit = true;
            }
            if hit && qu.qclass & 0x8000 != 0 {
                unicast = true;
            }
        }
        if out.is_empty() {
            None
        } else {
            let mut m = self.response(out);
            // a legacy (one-shot) querier wants its id echoed
            m.id = q.id;
            Some((m, unicast))
        }
    }
}

/// Runs the responder on the advert's interface address, port 5353, until `stop`. Never called
/// from tests (it would bind 5353).
pub fn respond(advert: &Advert, stop: &AtomicBool) -> Result<(), String> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|e| e.to_string())?;
    // Windows' own mDNS and Bonjour also hold 5353
    sock.set_reuse_address(true).map_err(|e| e.to_string())?;
    // bound to the interface address, Windows delivers only that interface's multicast
    sock.bind(&SocketAddr::from((advert.ip, MDNS_PORT)).into())
        .map_err(|e| format!("mDNS bind on port 5353 failed: {e}"))?;
    sock.join_multicast_v4(&MDNS_ADDR, &advert.ip).map_err(|e| format!("mDNS join failed: {e}"))?;
    let _ = sock.set_multicast_if_v4(&advert.ip);
    let _ = sock.set_multicast_ttl_v4(255);
    let _ = sock.set_multicast_loop_v4(true);
    let sock: std::net::UdpSocket = sock.into();
    sock.set_read_timeout(Some(Duration::from_millis(200))).map_err(|e| e.to_string())?;
    let group = SocketAddr::V4(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));

    let hello = advert.announcement(false).encode();
    let _ = sock.send_to(&hello, group);
    let mut second = Some(Instant::now() + Duration::from_secs(1));
    let mut buf = [0u8; 9000];
    while !stop.load(Ordering::Relaxed) {
        if second.is_some_and(|t| Instant::now() >= t) {
            let _ = sock.send_to(&hello, group);
            second = None;
        }
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        let Ok(q) = Message::decode(&buf[..n]) else { continue };
        if let Some((r, unicast)) = advert.answer(&q) {
            let bytes = r.encode();
            // one-shot queriers (source port not 5353) only hear unicast
            if unicast || from.port() != MDNS_PORT {
                let _ = sock.send_to(&bytes, from);
            }
            if from.port() == MDNS_PORT {
                let _ = sock.send_to(&bytes, group);
            }
        }
    }
    let _ = sock.send_to(&advert.announcement(true).encode(), group);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advert() -> Advert {
        Advert {
            host: "tetherly-pc.local".into(),
            ip: Ipv4Addr::new(192, 168, 1, 20),
            services: vec![
                Service { instance: "Tetherly".into(), service_type: AIRPLAY.into(), port: 7000, txt: vec!["deviceid=02:11:22:33:44:55".into(), "features=0x5A7FFEE6".into()] },
                Service { instance: "021122334455@Tetherly".into(), service_type: RAOP.into(), port: 7000, txt: vec!["ch=2".into()] },
            ],
        }
    }

    #[test]
    fn announcement_round_trip() {
        let a = advert();
        let m = a.announcement(false);
        let back = Message::decode(&m.encode()).unwrap();
        assert_eq!(back, m);
        assert!(back.is_response());
        assert_eq!(back.answers.len(), 7);
        let srv = back.answers.iter().find(|r| r.rtype == T_SRV).unwrap();
        assert_eq!(srv.name, "Tetherly._airplay._tcp.local");
        assert_eq!(srv.data, RData::Srv { priority: 0, weight: 0, port: 7000, target: "tetherly-pc.local".into() });
        let txt = back.answers.iter().find(|r| r.rtype == T_TXT).unwrap();
        assert_eq!(txt.data, RData::Txt(vec![b"deviceid=02:11:22:33:44:55".to_vec(), b"features=0x5A7FFEE6".to_vec()]));
        assert!(back.answers.iter().any(|r| r.data == RData::A(Ipv4Addr::new(192, 168, 1, 20))));
        assert!(a.announcement(true).answers.iter().all(|r| r.ttl == 0));
    }

    #[test]
    fn answers_ptr_query_with_compression() {
        // hand built query: "_airplay._tcp.local" PTR, QU, plus a second question that
        // points back at "_tcp.local" via compression
        let mut q = vec![0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0];
        put_name(&mut q, AIRPLAY);
        q.extend_from_slice(&[0, 12, 0x80, 1]);
        q.extend_from_slice(&[5]);
        q.extend_from_slice(b"_raop");
        q.extend_from_slice(&[0xc0, 12 + 9]);
        q.extend_from_slice(&[0, 12, 0, 1]);
        let m = Message::decode(&q).unwrap();
        assert_eq!(m.questions[1].name, "_raop._tcp.local");
        let (r, unicast) = advert().answer(&m).unwrap();
        assert!(unicast);
        let back = Message::decode(&r.encode()).unwrap();
        assert!(back.answers.iter().any(|r| r.data == RData::Ptr("Tetherly._airplay._tcp.local".into())));
        assert!(back.answers.iter().any(|r| r.data == RData::Ptr("021122334455@Tetherly._raop._tcp.local".into())));
        assert!(advert().answer(&Message { questions: vec![Question { name: "_ipp._tcp.local".into(), qtype: T_PTR, qclass: 1 }], ..Default::default() }).is_none());
    }

    #[test]
    fn rejects_garbage() {
        assert!(Message::decode(&[0, 0, 0]).is_err());
        assert!(Message::decode(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 12]).is_err());
    }

}
