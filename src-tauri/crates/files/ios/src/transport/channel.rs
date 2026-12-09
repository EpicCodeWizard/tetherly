//! The drive's pipe: a channel to the phone's `files` service through the data link
//! (`datalink`, app/docs/datalink.md). The link alone picks cable, Wi-Fi or Bluetooth. A channel
//! the link moves ends here; the backend then opens a new one through the link, once per move.
//!
//! Blocking calls run on the link's runtime with `block_on`, so call them from plain threads
//! (WinFsp's and the mount's), never from an async task.

use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use datalink::{Channel, ChannelStatus, Event, Kind, Link, OpenError};
pub use datalink::Priority;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;

use super::{AbortSlot, DEFAULT_RECV_TIMEOUT_MS, IoResult, Transport};
use crate::error::FsError;
use crate::logf;

pub const SERVICE: &str = "files";

/// Small reads (a reply's header, its status and count) come out of one channel read.
const READ_AHEAD: usize = 64 * 1024;

pub struct LinkTransport {
    priority: Priority,
    ch: Option<Channel>,
    /// Bytes read from the channel and not handed out yet: `rbuf[rpos..rlen]`.
    rbuf: Box<[u8]>,
    rpos: usize,
    rlen: usize,
    timeout: Duration,
    abort: Option<AbortSlot>,
    /// true fails every blocked and later call at once
    kill: Arc<watch::Sender<bool>>,
    failure: &'static str,
}

impl LinkTransport {
    /// `Interactive` for requests and metadata, `Bulk` for lanes that move file data.
    pub fn new(priority: Priority) -> Self {
        watch_link();
        Self {
            priority,
            ch: None,
            rbuf: vec![0u8; READ_AHEAD].into_boxed_slice(),
            rpos: 0,
            rlen: 0,
            timeout: Duration::from_millis(DEFAULT_RECV_TIMEOUT_MS as u64),
            abort: None,
            kill: Arc::new(watch::channel(false).0),
            failure: "",
        }
    }

    fn killed(&self) -> bool {
        *self.kill.borrow() || self.abort.as_ref().is_some_and(AbortSlot::aborted)
    }

    fn fail(&mut self, f: Fail) -> FsError {
        self.failure = f.text();
        // a half-read reply leaves the stream out of step: never reuse it
        self.ch = None;
        self.rpos = 0;
        self.rlen = 0;
        FsError::Io
    }
}

/// Runs `f` on the link's runtime; a kill ends it at once.
fn block<T>(kill: &watch::Sender<bool>, f: impl Future<Output = Result<T, Fail>>) -> Result<T, Fail> {
    let mut kill = kill.subscribe();
    Link::global().runtime().block_on(async move {
        tokio::select! {
            r = f => r,
            _ = kill.wait_for(|k| *k) => Err(Fail::Stopped),
        }
    })
}

enum Fail {
    Open(OpenError),
    Stopped,
    Timeout,
    Moved,
    Closed,
    Io(io::Error),
}

impl Fail {
    fn text(&self) -> &'static str {
        match self {
            Fail::Open(e) => open_failure(e),
            Fail::Stopped => "stopped",
            Fail::Timeout => "timed out",
            Fail::Moved => "moved to another link",
            Fail::Closed => "closed by the phone",
            Fail::Io(e) => super::io_failure(e),
        }
    }
}

/// One poll without parking: what the channel already holds needs no trip through the runtime.
fn try_read(ch: &mut Channel, out: &mut [u8]) -> Option<io::Result<usize>> {
    let mut cx = Context::from_waker(Waker::noop());
    let mut rb = ReadBuf::new(out);
    match Pin::new(ch).poll_read(&mut cx, &mut rb) {
        Poll::Ready(Ok(())) => Some(Ok(rb.filled().len())),
        Poll::Ready(Err(e)) => Some(Err(e)),
        Poll::Pending => None,
    }
}

fn try_write(ch: &mut Channel, data: &[u8]) -> Option<io::Result<usize>> {
    let mut cx = Context::from_waker(Waker::noop());
    match Pin::new(ch).poll_write(&mut cx, data) {
        Poll::Ready(r) => Some(r),
        Poll::Pending => None,
    }
}

/// A read or write ending, in the words of the channel's status.
fn ended(ch: &Channel) -> Fail {
    match ch.status() {
        ChannelStatus::Moved => Fail::Moved,
        _ => Fail::Closed,
    }
}

impl Transport for LinkTransport {
    fn connect(&mut self) -> IoResult {
        self.close();
        if self.killed() {
            self.failure = "stopped";
            return Err(FsError::NotConnected);
        }
        let priority = self.priority;
        match block(&self.kill, async move { Link::global().open_async(SERVICE, priority).await.map_err(Fail::Open) }) {
            Ok(ch) => {
                note_open(None);
                self.ch = Some(ch);
                self.failure = "";
                Ok(())
            }
            Err(f) => {
                if let Fail::Open(e) = &f {
                    note_open(Some(e));
                }
                self.failure = f.text();
                Err(FsError::NotConnected)
            }
        }
    }

    fn send_all(&mut self, data: &[u8]) -> IoResult {
        let t = self.timeout;
        if self.killed() {
            return Err(self.fail(Fail::Stopped));
        }
        let Some(ch) = self.ch.as_mut() else { return Err(FsError::NotConnected) };
        // a request fits the channel's buffer: no park and wake for it
        let mut at = 0;
        while at < data.len() {
            match try_write(ch, &data[at..]) {
                Some(Ok(n)) if n > 0 => at += n,
                _ => break,
            }
        }
        if at == data.len() {
            return Ok(());
        }
        let data = &data[at..];
        let r = block(&self.kill, async move {
            let mut at = 0;
            while at < data.len() {
                match tokio::time::timeout(t, ch.write(&data[at..])).await {
                    Err(_) => return Err(Fail::Timeout),
                    Ok(Ok(0)) => return Err(ended(ch)),
                    Ok(Ok(n)) => at += n,
                    Ok(Err(e)) => return Err(if ch.status() == ChannelStatus::Open { Fail::Io(e) } else { ended(ch) }),
                }
            }
            Ok(())
        });
        r.map_err(|f| self.fail(f))
    }

    fn recv_all(&mut self, out: &mut [u8]) -> IoResult {
        let mut got = 0;
        while got < out.len() {
            got += self.recv_some(&mut out[got..])?;
        }
        Ok(())
    }

    /// The timeout is per arrival, as a socket's receive timeout is.
    fn recv_some(&mut self, out: &mut [u8]) -> Result<usize, FsError> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.rpos < self.rlen {
            let n = out.len().min(self.rlen - self.rpos);
            out[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
            self.rpos += n;
            return Ok(n);
        }
        if self.killed() {
            return Err(self.fail(Fail::Stopped));
        }
        let t = self.timeout;
        let Some(ch) = self.ch.as_mut() else { return Err(FsError::NotConnected) };
        // a small read takes whatever has arrived, so the next one is a copy; a large one goes
        // straight into the caller's buffer
        let ahead = out.len() < READ_AHEAD;
        let dst: &mut [u8] = if ahead { &mut self.rbuf } else { out };
        let r = match try_read(ch, dst) {
            Some(Ok(0)) => Err(ended(ch)),
            Some(Ok(n)) => Ok(n),
            Some(Err(e)) => Err(if ch.status() == ChannelStatus::Open { Fail::Io(e) } else { ended(ch) }),
            None => block(&self.kill, async move {
                match tokio::time::timeout(t, ch.read(dst)).await {
                    Err(_) => Err(Fail::Timeout),
                    Ok(Ok(0)) => Err(ended(ch)),
                    Ok(Ok(n)) => Ok(n),
                    Ok(Err(e)) => Err(if ch.status() == ChannelStatus::Open { Fail::Io(e) } else { ended(ch) }),
                }
            }),
        };
        let n = r.map_err(|f| self.fail(f))?;
        if !ahead {
            return Ok(n);
        }
        let k = n.min(out.len());
        out[..k].copy_from_slice(&self.rbuf[..k]);
        self.rpos = k;
        self.rlen = n;
        Ok(k)
    }

    fn close(&mut self) {
        self.rpos = 0;
        self.rlen = 0;
        if let Some(mut ch) = self.ch.take() {
            // the channel's close; dropping it alone would leave the phone's side waiting
            let _ = Link::global().runtime().block_on(async { tokio::time::timeout(Duration::from_secs(1), ch.shutdown()).await });
        }
    }

    fn connected(&self) -> bool {
        self.ch.as_ref().is_some_and(|c| c.status() == ChannelStatus::Open)
    }

    fn set_recv_timeout_ms(&mut self, ms: u32) {
        self.timeout = Duration::from_millis(ms.max(1) as u64);
    }

    /// The link moved: reopen through it before the next request.
    fn