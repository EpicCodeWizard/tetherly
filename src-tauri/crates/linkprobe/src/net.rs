//! Socket helpers shared by the methods: bound and pinned sockets, accept loops, UDP readers,
//! line, HTTP and WebSocket sessions.

use crate::engine::Engine;
use crate::methods::Set;
use futures_util::{SinkExt, StreamExt};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use std::io;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Where a socket is pinned: interface index for IP_UNICAST_IF / IPV6_UNICAST_IF.
pub type Pin = Option<u32>;

fn domain(a: &SocketAddr) -> Domain {
    if a.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    }
}

fn pin_sock(s: &Socket, v6: bool, pin: Pin) {
    if let Some(i) = pin {
        let _ = crate::netinfo::pin_iface(s, v6, i);
    }
}

pub fn udp_socket(addr: SocketAddr, broadcast: bool, pin: Pin) -> io::Result<std::net::UdpSocket> {
    let s = Socket::new(domain(&addr), Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    if addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    if broadcast {
        s.set_broadcast(true)?;
    }
    s.bind(&addr.into())?;
    pin_sock(&s, addr.is_ipv6(), pin);
    s.set_nonblocking(true)?;
    crate::netinfo::no_connreset(&s);
    Ok(s.into())
}

pub fn tokio_udp(addr: SocketAddr, broadcast: bool, pin: Pin) -> io::Result<Arc<UdpSocket>> {
    Ok(Arc::new(UdpSocket::from_std(udp_socket(addr, broadcast, pin)?)?))
}

pub fn tcp_listener(addr: SocketAddr, pin: Pin, fastopen: bool) -> io::Result<(TcpListener, Option<String>)> {
    let s = Socket::new(domain(&addr), Type::STREAM, Some(Protocol::TCP))?;
    s.set_reuse_address(true)?;
    if addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    let mut note = None;
    if fastopen {
        // must be set before listen
        note = Some(match crate::netinfo::set_fastopen(&s) {
            Ok(()) => "fast open on".to_string(),
            Err(e) => format!("fast open refused by Windows ({e}); plain TCP handshake still works"),
        });
    }
    s.bind(&addr.into())?;
    pin_sock(&s, addr.is_ipv6(), pin);
    s.listen(64)?;
    s.set_nonblocking(true)?;
    Ok((TcpListener::from_std(s.into())?, note))
}

/// A TCP connection that leaves through `bind` (address, port 0 or fixed) and the pinned
/// interface only.
pub async fn connect_bound(to: SocketAddr, bind: Option<IpAddr>, pin: Pin, timeout: Duration) -> io::Result<TcpStream> {
    let s = Socket::new(domain(&to), Type::STREAM, Some(Protocol::TCP))?;
    if let Some(b) = bind {
        if b.is_ipv6() == to.is_ipv6() {
            s.bind(&SocketAddr::new(b, 0).into())?;
        }
    }
    pin_sock(&s, to.is_ipv6(), pin);
    s.set_nonblocking(true)?;
    let sock = tokio::net::TcpSocket::from_std_stream(s.into());
    let st = tokio::time::timeout(timeout, sock.connect(to))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))??;
    let _ = st.set_nodelay(true);
    Ok(st)
}

pub fn v6_scoped(ip: std::net::Ipv6Addr, port: u16, scope: u32) -> SocketAddr {
    SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope))
}

/// Accepts forever (until the engine is cancelled) and hands each connection to `h`.
pub fn spawn_accept<F, Fut>(eng: Arc<Engine>, l: TcpListener, h: F)
where
    F: Fn(TcpStream, SocketAddr, SocketAddr) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let r = tokio::select! {
                r = l.accept() => r,
                _ = eng.cancel.cancelled() => break,
            };
            if let Ok((s, peer)) = r {
                let _ = s.set_nodelay(true);
                let local = s.local_addr().unwrap_or(peer);
                tokio::spawn(h(s, peer, local));
            }
        }
    });
}

/// Extra datagram handling before the engine sees it; true = consumed.
pub type Extra = Arc<dyn Fn(&[u8], SocketAddr, &Arc<UdpSocket>) -> bool + Send + Sync>;

/// Reads datagrams into the engine; replies go back from the same socket.
pub fn spawn_udp(eng: Arc<Engine>, set: Set, sock: Arc<UdpSocket>, label: String, extra: Option<Extra>) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        loop {
            let r = tokio::select! {
                r = sock.recv_from(&mut buf) => r,
                _ = eng.cancel.cancelled() => break,
            };
            let Ok((n, from)) = r else {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            };
            let d = &buf[..n];
            if let Some(x) = &extra {
                if x(d, from, &sock) {
                    continue;
                }
            }
            let text = String::from_utf8_lossy(d);
            let s2 = sock.clone();
            eng.dispatch(set, &text, &format!("{label} {from}"), &move |r| {
                let _ = s2.try_send_to(r.as_bytes(), from);
            });
        }
    });
}

pub fn pct_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                o.push(v);
                i += 3;
                continue;
            }
        }
        o.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&o).into_owned()
}

/// The `m=` value of a request line, decoded.
pub fn query_m(first_line: &str) -> Option<String> {
    let target = first_line.split_whitespace().nth(1)?;
    let q = target.split_once('?')?.1;
    q.split('&').find_map(|kv| kv.strip_prefix("m=")).map(pct_decode)
}

/// One HTTP request on a server connection: the script's `GET /p2p?m=<msg>` exchange.
pub async fn http_serve<S>(eng: Arc<Engine>, set: Set, s: S, via: String)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let mut r = BufReader::new(s);
    let mut head = Vec::new();
    let read = async {
        loop {
            let n = r.read_until(b'\n', &mut head).await?;
            if n == 0 || head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") || head.len() > 16 * 1024 {
                return Ok::<_, io::Error>(());
            }
        }
    };
    if !matches!(tokio::time::timeout(Duration::from_secs(10), read).await, Ok(Ok(()))) {
        return;
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let first = text.lines().next().unwrap_or("");
    let out = std::sync::Mutex::new(Vec::<String>::new());
    if let Some(m) = query_m(first) {
        eng.dispatch(set, &m, &via, &|x| out.lock().unwrap().push(x));
    }
    let body = out.into_inner().unwrap().into_iter().next().unwrap_or_else(|| "no".into());
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut s = r.into_inner();
    let _ = s.write_all(resp.as_bytes()).await;
    let _ = s.shutdown().await;
}

/// The script's client request: returns the response body.
pub async fn http_get<S>(mut s: S, host: &str, msg: &str) -> io::Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio::io::AsyncReadExt;
    let req = format!("GET /p2p?m={} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n", pct_encode(msg));
    s.write_all(req.as_bytes()).await?;
    let mut data = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut data))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no response"))??;
    let t = String::from_utf8_lossy(&data).into_owned();
    Ok(t.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default())
}

/// Text frames in and out of a WebSocket; returns the sender.
pub fn spawn_ws<S>(eng: Arc<Engine>, set: Set, ws: tokio_tungstenite::WebSocketStream<S>, via: String) -> mpsc::Sender<String>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::channel::<String>(256);
    let c = eng.cancel.clone();
    tokio::spawn(async move {
        loop {
            let s = tokio::select! {
                s = rx.recv() => s,
                _ = c.cancelled() => None,
            };
            let Some(s) = s else { break };
            if sink.send(Message::Text(s)).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let reply = tx.clone();
    let c = eng.cancel.clone();
    tokio::spawn(async move {
        loop {
            let m = tokio::select! {
                m = stream.next() => m,
                _ = c.cancelled() => None,
            };
            let text = match m {
                Some(Ok(Message::Text(t))) => t,
                Some(Ok(Message::Binary(b))) => String::from_utf8_lossy(&b).into_owned(),
                Some(Ok(_)) => continue,
                _ => break,
            };
            let r = reply.clone();
            eng.dispatch(set, &text, &via, &move |x| {
                let _ = r.try_send(x);
            });
        }
    });
    tx
}

pub fn set_multicast_if_v4(s: &UdpSocket, ip: std::net::Ipv4Addr) -> io::Result<()> {
    SockRef::from(s).set_multicast_if_v4(&ip)
}

pub fn set_multicast_if_v6(s: &UdpSocket, index: u32) -> io::Result<()> {
    SockRef::from(s).set_multicast_if_v6(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent() {
        let m = "P2P1|tcp|ios|PING|ab|cd";
        assert_eq!(pct_decode(&pct_encode(m)), m);
        assert_eq!(query_m("GET /p2p?m=P2P1%7Cx HTTP/1.0").as_deref(), Some("P2P1|x"));
        assert_eq!(pct_decode("a%7"), "a%7");
    }
}
