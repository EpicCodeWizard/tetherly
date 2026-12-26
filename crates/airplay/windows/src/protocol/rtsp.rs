//! RTSP/HTTP style framing on the control connection (plaintext: no pairing, no ChaCha20).

use std::io::{self, Read, Write};

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub proto: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// `rtsp://host/1234` gives `/1234`; `/info?x` gives `/info`.
    pub fn path(&self) -> &str {
        let u = self.uri.as_str();
        let p = match u.find("://") {
            Some(i) => u[i + 3..].find('/').map_or("/", |j| &u[i + 3 + j..]),
            None => u,
        };
        p.split('?').next().unwrap_or(p)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut s = format!("{} {} {}\r\n", self.method, self.uri, self.proto);
        for (k, v) in &self.headers {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        if !self.body.is_empty() {
            s.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        s.push_str("\r\n");
        let mut out = s.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Close the connection after sending.
    pub close: bool,
}

impl Response {
    pub fn ok() -> Response {
        Response { status: 200, reason: "OK", headers: Vec::new(), body: Vec::new(), close: false }
    }
    pub fn error(status: u16, reason: &'static str) -> Response {
        Response { status, reason, ..Response::ok() }
    }
    pub fn with_body(mut self, content_type: &str, body: Vec<u8>) -> Response {
        self.headers.push(("Content-Type".into(), content_type.into()));
        self.body = body;
        self
    }
    pub fn header(mut self, k: &str, v: &str) -> Response {
        self.headers.push((k.into(), v.into()));
        self
    }
    pub fn closing(mut self) -> Response {
        self.headers.push(("Connection".into(), "close".into()));
        self.close = true;
        self
    }

    pub fn encode(&self, proto: &str, cseq: Option<&str>, server: &str) -> Vec<u8> {
        let proto = if proto.starts_with("RTSP/") || proto.starts_with("HTTP/") { proto } else { "RTSP/1.0" };
        let mut s = format!("{proto} {} {}\r\n", self.status, self.reason);
        if let Some(c) = cseq {
            s.push_str(&format!("CSeq: {c}\r\n"));
        }
        s.push_str(&format!("Server: AirTunes/{server}\r\n"));
        for (k, v) in &self.headers {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        s.push_str(&format!("Content-Length: {}\r\n\r\n", self.body.len()));
        let mut out = s.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

/// A parsed response, for test clients.
#[derive(Clone, Debug)]
pub struct ParsedResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ParsedResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

type RawMessage = (String, Vec<(String, String)>, Vec<u8>);

const MAX_HEAD: usize = 16 << 10;
pub const MAX_BODY: usize = 1 << 20;

fn head_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Splits one message off `buf` if complete.
pub fn take_message(buf: &mut Vec<u8>) -> Result<Option<RawMessage>, String> {
    let Some(end) = head_end(buf) else {
        if buf.len() > MAX_HEAD {
            return Err("request head too large".into());
        }
        return Ok(None);
    };
    if end > MAX_HEAD {
        return Err("request head too large".into());
    }
    let head = String::from_utf8_lossy(&buf[..end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))).take(64).collect();
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse::<usize>().map_err(|_| "bad Content-Length".to_string()))
        .transpose()?
        .unwrap_or(0);
    if len > MAX_BODY {
        return Err("body too large".into());
    }
    if buf.len() < end + len {
        return Ok(None);
    }
    let body = buf[end..end + len].to_vec();
    buf.drain(..end + len);
    Ok(Some((first, headers, body)))
}

/// Reads one message. Ok(None) on clean close, or when `idle` says stop while waiting.
fn read_message(r: &mut impl Read, buf: &mut Vec<u8>, idle: &mut dyn FnMut() -> bool) -> io::Result<Option<RawMessage>> {
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(m) = take_message(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))? {
            return Ok(Some(m));
        }
        match r.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                if idle() {
                    return Ok(None);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn parse_request(first: &str, headers: Vec<(String, String)>, body: Vec<u8>) -> Request {
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let uri = parts.next().unwrap_or_default().to_string();
    let proto = parts.next().unwrap_or("RTSP/1.0").to_string();
    Request { method, uri, proto, headers, body }
}

/// `idle` runs on every read timeout; true ends the wait.
pub fn read_request(r: &mut impl Read, buf: &mut Vec<u8>, idle: &mut dyn FnMut() -> bool) -> io::Result<Option<Request>> {
    let Some((first, headers, body)) = read_message(r, buf, idle)? else { return Ok(None) };
    Ok(Some(parse_request(&first, headers, body)))
}

pub fn read_response(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<Option<ParsedResponse>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let Some((first, headers, body)) = read_message(r, buf, &mut || std::time::Instant::now() > deadline)? else { return Ok(None) };
    let status = first.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Ok(Some(ParsedResponse { status, headers, body }))
}

pub fn write_response(w: &mut impl Write, req: &Request, resp: &Response, server: &str) -> io::Result<()> {
    w.write_all(&resp.encode(&req.proto, req.header("CSeq"), server))?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pipelined_requests() {
        let a = Request { method: "POST".into(), uri: "/fp-setup".into(), proto: "RTSP/1.0".into(), headers: vec![("CSeq".into(), "1".into())], body: vec![1, 2, 3] };
        let b = Request { method: "SETUP".into(), uri: "rtsp://192.168.1.2/123456".into(), proto: "RTSP/1.0".into(), headers: vec![("CSeq".into(), "2".into())], body: vec![] };
        let mut wire = a.encode();
        wire.extend(b.encode());
        let mut cur = std::io::Cursor::new(wire);
        let mut buf = Vec::new();
        let r1 = read_request(&mut cur, &mut buf, &mut || false).unwrap().unwrap();
        assert_eq!((r1.method.as_str(), r1.path(), &r1.body[..]), ("POST", "/fp-setup", &[1u8, 2, 3][..]));
        let r2 = read_request(&mut cur, &mut buf, &mut || false).unwrap().unwrap();
        assert_eq!((r2.method.as_str(), r2.path(), r2.header("cseq")), ("SETUP", "/123456", Some("2")));
        assert!(read_request(&mut cur, &mut buf, &mut || false).unwrap().is_none());
    }

    #[test]
    fn response_echoes_cseq() {
        let s = String::from_utf8(Response::ok().with_body("text/parameters", b"volume: 0.0\r\n".to_vec()).encode("RTSP/1.0", Some("9"), "220.68")).unwrap();
        assert!(s.starts_with("RTSP/1.0 200 OK\r\nCSeq: 9\r\nServer: AirTunes/220.68\r\n"));
        assert!(s.ends_with("Content-Length: 13\r\n\r\nvolume: 0.0\r\n"));
    }

    #[test]
    fn limits() {
        let mut b = b"GET / RTSP/1.0\r\nContent-Length: 99999999\r\n\r\n".to_vec();
        assert!(take_message(&mut b).is_err());
        let mut b = vec![b'a'; MAX_HEAD + 10];
        assert!(take_message(&mut b).is_err());
        let mut b = b"GET / RTSP/1.0\r\nContent-Length: x\r\n\r\n".to_vec();
        assert!(take_message(&mut b).is_err());
    }
}
