//! A data link channel as the blocking reader and writer the sideband and the receive thread
//! were written against (they used a TcpStream and its clones). The protocol bytes are unchanged.

use std::future::Future;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use datalink::{Channel, ChannelStatus};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::watch;

/// Ends blocked reads (they return 0) and writes (BrokenPipe) on both halves, as a socket
/// shutdown did. Permanent.
#[derive(Clone)]
pub struct Closer(Arc<watch::Sender<bool>>);

impl Closer {
    pub fn close(&self) {
        self.0.send_replace(true);
    }
}

pub struct Reader {
    half: ReadHalf<Channel>,
    stop: Arc<watch::Sender<bool>>,
}

pub struct Writer {
    half: WriteHalf<Channel>,
    stop: Arc<watch::Sender<bool>>,
}

/// The status watch is taken before the split: it reports `moved`, which the reader only sees as
/// the end of the stream.
pub fn split(ch: Channel) -> (Reader, Writer, Closer, watch::Receiver<ChannelStatus>) {
    let status = ch.status_watch();
    let stop = Arc::new(watch::channel(false).0);
    let (r, w) = tokio::io::split(ch);
    (
        Reader { half: r, stop: stop.clone() },
        Writer { half: w, stop: stop.clone() },
        Closer(stop),
        status,
    )
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut stop = self.stop.subscribe();
        let half = &mut self.half;
        block_on(async move {
            tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => Ok(0),
                r = half.read(buf) => r,
            }
        })
    }
}

impl Reader {
    /// A read that gives up at `deadline` (None): ingest conceals a late Opus frame then. A
    /// dropped read loses no bytes (the duplex read is cancel safe).
    pub fn read_until(&mut self, buf: &mut [u8], deadline: std::time::Instant) -> io::Result<Option<usize>> {
        let mut stop = self.stop.subscribe();
        let half = &mut self.half;
        block_on_until(
            async move {
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|s| *s) => Ok(0),
                    r = half.read(buf) => r,
                }
            },
            Some(deadline),
        )
        .transpose()
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut stop = self.stop.subscribe();
        let half = &mut self.half;
        block_on(async move {
            tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => Err(io::ErrorKind::BrokenPipe.into()),
                r = half.write(buf) => r,
            }
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The channel's halves are in-memory duplex ends that need no reactor, so a parked thread is
/// enough (the receive thread is not a tokio task).
fn block_on<F: Future>(f: F) -> F::Output {
    block_on_until(f, None).expect("no deadline")
}

fn block_on_until<F: Future>(f: F, deadline: Option<std::time::Instant>) -> Option<F::Output> {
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
            return Some(v);
        }
        match deadline {
            None => std::thread::park(),
            Some(d) => {
                let now = std::time::Instant::now();
                if now >= d {
                    return None;
                }
                std::thread::park_timeout(d - now);
            }
        }
    }
}
