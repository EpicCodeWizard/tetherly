//! QUIC for quic, quicdg (same network) and quic-punch (cross network). The server socket is
//! shared: STUN replies and plain `P2P1`/`P2PM` datagrams on it are taken out before quinn
//! sees them (the script's DemuxServer), so the PC can punch and learn its STUN mapping from
//! the very socket the phone's QUIC connection will reach.

use crate::engine::{spawn_lines, Engine, Link, LinkTx};
use crate::methods::Set;
use crate::tls::Cert;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Runtime, UdpPoller};
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

pub type OtherFn = Arc<dyn Fn(&[u8], SocketAddr) + Send + Sync>;

pub fn is_stun(d: &[u8]) -> bool {
    d.len() >= 20 && d[0] & 0xc0 == 0 && d[4..8] == [0x21, 0x12, 0xa4, 0x42]
}

/// Not QUIC: STUN or our own text datagrams.
pub fn is_other(d: &[u8]) -> bool {
    is_stun(d) || d.starts_with(b"P2P1|") || d.starts_with(b"P2PM|")
}

struct Demux {
    inner: Arc<dyn AsyncUdpSocket>,
    other: OtherFn,
}

impl fmt::Debug for Demux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Demux")
    }
}

impl AsyncUdpSocket for Demux {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        self.inner.try_send(t)
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        loop {
            let n = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            let mut kept = 0;
            for i in 0..n {
                let first = meta[i].stride.min(meta[i].len);
                let d = &bufs[i][..meta[i].len];
                if is_other(&d[..first]) {
                    for seg in d.chunks(meta[i].stride.max(1)) {
                        (self.other)(seg, meta[i].addr);
                    }
                    // quinn skips an entry of length 0
                    meta[i].len = 0;
                } else {
                    kept += 1;
                }
            }
            if kept > 0 {
                return Poll::Ready(Ok(n));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

pub struct QuicServer {
    pub endpoint: quinn::Endpoint,
    /// The same OS socket, for punching and STUN.
    pub raw: Arc<std::net::UdpSocket>,
    pub local: SocketAddr,
}

/// QUIC server on `sock`. `on_stun` gets STUN replies; P2P1/P2PM datagrams go to the engine
/// and are answered from the same socket.
pub fn serve(eng: Arc<Engine>, set: Set, sock: std::net::UdpSocket, cert: &Cert, on_stun: OtherFn) -> io::Result<QuicServer> {
    let raw = Arc::new(sock.try_clone()?);
    let local = sock.local_addr()?;
    let inner = quinn::TokioRuntime.wrap_udp_socket(sock)?;
    let e2 = eng.clone();
    let r2 = raw.clone();
    let other: OtherFn = Arc::new(move |d: &[u8], from: SocketAddr| {
        if is_stun(d) {
            on_stun(d, from);
            return;
        }
        let text = String::from_utf8_lossy(d);
        let r3 = r2.clone();
        e2.dispatch(set, &text, &format!("quicsock {from}"), &move |s| {
            let _ = r3.send_to(s.as_bytes(), from);
        });
    });
    let sc = cert.quic_server().map_err(io::Error::other)?;
    let endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(sc),
        Arc::new(Demux { inner, other }),
        Arc::new(quinn::TokioRuntime),
    )?;
    let ep = endpoint.clone();
    tokio::spawn(async move {
        loop {
            let inc = tokio::select! {
                i = ep.accept() => i,
                _ = eng.cancel.cancelled() => None,
            };
            let Some(inc) = inc else { break };
            let eng = eng.clone();
            tokio::spawn(async move {
                if let Ok(conn) = inc.await {
                    serve_conn(eng, set, conn).await;
                }
            });
        }
    });
    Ok(QuicServer { endpoint, raw, local })
}

/// Streams and datagrams of one connection into the engine.
async fn serve_conn(eng: Arc<Engine>, set: Set, conn: quinn::Connection) {
    let peer = conn.remote_address();
    let e2 = eng.clone();
    let c2 = conn.clone();
    tokio::spawn(async move {
        while let Ok(d) = c2.read_datagram().await {
            let text = String::from_utf8_lossy(&d).into_owned();
            let c3 = c2.clone();
            e2.dispatch(set, &text, &format!("quic-datagram {peer}"), &move |s| {
                let _ = c3.send_datagram(bytes::Bytes::from(s));
            });
        }
    });
    loop {
        let bi = tokio::select! {
            b = conn.accept_bi() => b,
            _ = eng.cancel.cancelled() => break,
        };
        let Ok((send, recv)) = bi else { break };
        spawn_lines(eng.clone(), set, tokio::io::join(recv, send), format!("quic-stream {peer}"));
    }
}

/// Client side (the phone's role): one connection, a stream link and a datagram link.
pub async fn connect(eng: Arc<Engine>, set: Set, endpoint: &quinn::Endpoint, to: SocketAddr, pin: &str) -> Result<(Link, Link), String> {
    let cc = crate::tls::quic_client(pin)?;
    let conn = endpoint
        .connect_with(cc, to, crate::methods::consts::SNI)
        .map_err(|e| e.to_string())?
        .await
        .map_err(|e| e.to_string())?;
    let (send, recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    let tx = spawn_lines(eng.clone(), set, tokio::io::join(recv, send), format!("quic-stream {to}"));
    let e2 = eng.clone();
    let c2 = conn.clone();
    tokio::spawn(async move {
        while let Ok(d) = c2.read_datagram().await {
            let text = String::from_utf8_lossy(&d).into_owned();
            let c3 = c2.clone();
            e2.dispatch(set, &text, &format!("quic-datagram {to}"), &move |s| {
                let _ = c3.send_datagram(bytes::Bytes::from(s));
            });
        }
    });
    let addr = to.to_string();
    Ok((
        Link { tx: LinkTx::Chan(tx), addr: addr.clone(), iface: None },
        Link { tx: LinkTx::QuicDg(conn), addr, iface: None },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Role;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn demux_classifies() {
        let mut stun = vec![0x01, 0x01, 0, 0, 0x21, 0x12, 0xa4, 0x42];
        stun.extend([0u8; 12]);
        assert!(is_stun(&stun) && is_other(&stun));
        assert!(is_other(b"P2P1|punch"));
        assert!(!is_other(&[0xc0, 0, 0, 0, 1]));
    }

    #[tokio::test]
    async fn quic_stream_datagram_and_demux() {
        let (t1, _r1) = tokio::sync::mpsc::unbounded_channel();
        let (t2, _r2) = tokio::sync::mpsc::unbounded_channel();
        let pc = Engine::new(Role::Pc, None, t1, CancellationToken::new());
        let ph = Engine::new(Role::Phone, None, t2, CancellationToken::new());
        pc.set_peer_token(Set::Same, &ph.token);
        ph.set_peer_token(Set::Same, &pc.token);
        let cert = Cert::generate("win").unwrap();
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let stun_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sh = stun_hits.clone();
        let srv = serve(pc.clone(), Set::Same, sock, &cert, Arc::new(move |_, _| { sh.fetch_add(1, std::sync::atomic::Ordering::SeqCst); })).unwrap();
        let cl = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let (sl, dl) = connect(ph.clone(), Set::Same, &cl, srv.local, &cert.pin).await.unwrap();
        let d = Duration::from_secs(3);
        let i = Duration::from_millis(200);
        assert!(ph.ping(Set::Same, "quic", &sl.tx, d, i).await.is_some());
        assert!(ph.ping(Set::Same, "quicdg", &dl.tx, d, i).await.is_some());
        // plain P2P1 on the QUIC socket is answered from the same socket
        let u = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let ue = ph.clone();
        let u2 = u.clone();
        tokio::spawn(async move {
            let mut b = vec![0u8; 2048];
            while let Ok((n, a)) = u2.recv_from(&mut b).await {
                ue.dispatch(Set::Same, &String::from_utf8_lossy(&b[..n]), &a.to_string(), &|_| {});
            }
        });
        assert!(ph.ping(Set::Same, "quic-plain", &LinkTx::Udp(u.clone(), srv.local), d, i).await.is_some());
        let mut stun = vec![0x01, 0x01, 0, 0, 0x21, 0x12, 0xa4, 0x42];
        stun.extend([7u8; 12]);
        u.send_to(&stun, srv.local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(stun_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
