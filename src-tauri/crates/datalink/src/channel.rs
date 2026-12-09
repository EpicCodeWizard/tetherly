//! What a feature holds: a duplex byte stream to its service on the phone. Async through
//! `AsyncRead + AsyncWrite` on any tokio runtime, blocking through `Read + Write` on any thread
//! that is not an async task.

use crate::transport::{Class, TransportId};
use crate::wire::Priority;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelStatus {
    Open,
    /// The active transport changed: open the channel again through the link.
    Moved,
    Closed,
}

/// The speed of the transport a channel rides: the speed test's slower direction once measured,
/// before that the saved figure for this profile, else a class default.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkSpeed {
    pub bytes_per_sec: u64,
    pub class: Class,
    pub measured: bool,
}

impl LinkSpeed {
    /// Seconds `bytes` take at this speed.
    pub fn secs_for(&self, bytes: u64) -> f64 {
        bytes as f64 / self.bytes_per_sec.max(1) as f64
    }
}

/// What a channel's bytes go through: the session's mux or own stream directly (no task in
/// between), or a duplex to a bridge (`--tool` children).
pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Io for T {}

pub struct Channel {
    io: Box<dyn Io>,
    status: watch::Receiver<ChannelStatus>,
    link: watch::Receiver<LinkSpeed>,
    pub service: String,
    pub priority: Priority,
    pub transport: TransportId,
    pub id: u32,
}

impl Channel {
    pub(crate) fn new(io: impl Io + 'static, status: watch::Receiver<ChannelStatus>, link: watch::Receiver<LinkSpeed>, service: String, priority: Priority, transport: TransportId, id: u32) -> Channel {
        Channel { io: Box::new(io), status, link, service, priority, transport, id }
    }

    /// The speed and class of the transport under this channel, current at the call.
    pub fn link(&self) -> LinkSpeed {
        *self.link.borrow()
    }

    pub fn bytes_per_sec(&self) -> u64 {
        self.link().bytes_per_sec
    }

    pub fn class(&self) -> Class {
        self.link().class
    }

    /// Changes when the transport's speed is re-measured. A move ends the channel instead (see
    /// `status_watch`); the reopened channel carries the new transport's figure.
    pub fn link_watch(&self) -> watch::Receiver<LinkSpeed> {
        self.link.clone()
    }

    pub fn status(&self) -> ChannelStatus {
        *self.status.borrow()
    }

    /// A receiver that changes to `Moved` or `Closed`; reads also end then.
    pub fn status_watch(&self) -> watch::Receiver<ChannelStatus> {
        self.status.clone()
    }

    /// Resolves when the channel was moved to another transport (true) or closed (false).
    pub async fn ended(&mut self) -> bool {
        let _ = self.status.wait_for(|s| *s != ChannelStatus::Open).await;
        *self.status.borrow() == ChannelStatus::Moved
    }
}

impl AsyncRead for Channel {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Channel {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

impl io::Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        block_on(self.io.read(buf))
    }
}

impl io::Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        block_on(self.io.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        block_on(self.io.flush())
    }
}

/// Parks the calling thread until `f` is ready. Works on plain threads without entering a
/// runtime: the link's own runtime drives the carriers and wakes this thread directly.
pub(crate) fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    thread_local! {
        // one per thread: a blocking read or write per call would otherwise allocate a waker
        static WAKER: Waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    }
    let waker = WAKER.try_with(Waker::clone).unwrap_or_else(|_| Waker::from(Arc::new(Unpark(std::thread::current()))));
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}
