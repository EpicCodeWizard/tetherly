//! The camera's channels through the data link, service "camera": the sideband on an interactive
//! channel, the video on a realtime one. [`LinkStream`] is a thin blocking shim over
//! `datalink::Channel` so the sideband and the receive thread keep their socket-shaped code and
//! the frame protocol stays byte for byte the same.

use crate::sideband::Stream;
use datalink::{Channel, ChannelStatus, Link, OpenError, Priority};
use std::future::{Future, poll_fn};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::watch;

pub const SERVICE: &str = "camera";

struct Reader {
    half: ReadHalf<Channel>,
    /// The byte `wait_readable` took to learn the channel is readable; the next read returns it.
    carry: Option<u8>,
    /// `wait_readable` saw the end; reads return 0 from now on.
    eof: bool,
}

struct Inner {
    rd: Mutex<Reader>,
    wr: Mutex<WriteHalf<Channel>>,
    timeout: Mutex<Option<Duration>>,
    cancel: watch::Sender<bool>,
    status: watch::Receiver<ChannelStatus>,
}

/// Cloning gives another handle on the same channel; the channel closes when the last one drops.
#[derive(Clone)]
pub struct LinkStream(Arc<Inner>);

/// Blocking open; call from a plain thread.
pub fn open(priority: Priority) -> Result<LinkStream, OpenError> {
    Link::global().open(SERVICE, priority).map(LinkStream::new)
}

/// The sideband channel. The phone answers with Hello once its camera is on.
pub fn open_sideband() -> Result<LinkStream, OpenError> {
    open(Priority::Interactive)
}

/// What a failed open means for the user.
pub fn open_error_text(e: &OpenError) -> String {
    match e {
        OpenError::NoTransport => "the phone is not connected (cable, Wi-Fi or Bluetooth); the camera starts when it is".into(),
        OpenError::Bandwidth => "the camera needs the cable or Wi-Fi: only Bluetooth is connected now".into(),
        OpenError::UnknownService(_) => "the Tetherly app on the phone does not offer the camera (update the app on the phone)".into(),
        e => format!("could not open the camera channel: {e}"),
    }
}

impl LinkStream {
    fn new(ch: Channel) -> LinkStream {
        let status = ch.status_watch();
        let (rd, wr) = tokio::io::split(ch);
        LinkStream(Arc::new(Inner {
            rd: Mutex::new(Reader { half: rd, carry: None, eof: false }),
            wr: Mutex::new(wr),
            timeout: Mutex::new(None),
            cancel: watch::channel(false).0,
            status,
        }))
    }

    /// Changes to `Moved` or `Closed` when the channel ends.
    pub fn status_watch(&self) -> watch::Receiver<ChannelStatus> {
        self.0.status.clone()
    }

    /// True once bytes (or the end, or a stop) can be read; false after `t` with nothing. The
    /// first byte is kept for the next read, so a wait can be repeated without breaking the
    /// framing. (A zero-length read is no test: the duplex answers it at once, data or not.)
    pub fn wait_readable(&self, t: Duration) -> io::Result<bool> {
        let mut rd = self.0.rd.lock().unwrap_or_else(|e| e.into_inner());
        if rd.carry.is_some() || rd.eof {
            return Ok(true);
        }
        let mut cancel = self.0.cancel.subscribe();
        let mut b = [0u8; 1];
        let got = {
            let half = &mut rd.half;
            let b = &mut b;
            let ready = async {
                if *cancel.borrow() {
                    return None;
                }
                // the duplex read is cancel safe: a timeout takes no byte
                let mut r = std::pin::pin!(half.read(b));
                let mut c = std::pin::pin!(cancel.wait_for(|v| *v));
                poll_fn(|cx| {
                    if let Poll::Ready(r) = r.as_mut().poll(cx) {
                        return Poll::Ready(Some(r));
                    }
                    c.as_mut().poll(cx).map(|_| None)
                })
                .await
            };
            Link::global().runtime().block_on(async { tokio::time::timeout(t, ready).await })
        };
        match got {
            Err(_) => Ok(false),
            // stopped: the next read returns 0
            Ok(None) => Ok(true),
            Ok(Some(Ok(0))) => {
                rd.eof = true;
                Ok(true)
            }
            Ok(Some(Ok(_))) => {
                rd.carry = Some(b[0]);
                Ok(true)
            }
            Ok(Some(Err(e))) => Err(e),
        }
    }

    fn cancelled(&self) -> bool {
        *self.0.cancel.borrow()
    }
}

impl Read for LinkStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancelled() {
            return Ok(0);
        }
        let timeout = *self.0.timeout.lock().unwrap_or_else(|e| e.into_inner());
        let mut rd = self.0.rd.lock().unwrap_or_else(|e| e.into_inner());
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(b) = rd.carry.take() {
            buf[0] = b;
            return Ok(1);
        }
        if rd.eof {
            return Ok(0);
        }
        let mut cancel = self.0.cancel.subscribe();
        let fut = async {
            let mut r = std::pin::pin!(rd.half.read(buf));
            let mut c = std::pin::pin!(cancel.wait_for(|v| *v));
            poll_fn(|cx| {
                if let Poll::Ready(r) = r.as_mut().poll(cx) {
                    return Poll::Ready(r);
                }
                c.as_mut().poll(cx).map(|_| Ok(0))
            })
            .await
        };
        match timeout {
            // the hot path: no runtime, the duplex wakes this thread directly
            None => block_on(fut),
            Some(t) => Link::global()
                .runtime()
                .block_on(async { tokio::time::timeout(t, fut).await })
                .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into())),
        }
    }
}

impl Write for LinkStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.cancelled() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut wr = self.0.wr.lock().unwrap_or_else(|e| e.into_inner());
        let mut cancel = self.0.cancel.subscribe();
        block_on(async {
            let mut w = std::pin::pin!(wr.write(buf));
            let mut c = std::pin::pin!(cancel.wait_for(|v| *v));
            poll_fn(|cx| {
                if let Poll::Ready(r) = w.as_mut().poll(cx) {
                    return Poll::Ready(r);
                }
                c.as_mut().poll(cx).map(|_| Err(io::ErrorKind::NotConnected.into()))
            })
            .await
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream for LinkStream {
    fn try_clone(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(self.clone()))
    }

    fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        *self.0.timeout.lock().unwrap_or_else(|e| e.into_inner()) = t;
        Ok(())
    }

    fn shutdown(&self) {
        self.0.cancel.send_replace(true);
    }
}

/// Parks the calling thread until `f` is ready; the duplex and watch need no reactor.
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}
