//! The drive's pipe: a channel to the phone's `files` service through the data link
//! (`datalink`, app/docs/datalink.md). The link alone picks cable, Wi-Fi or Bluetooth. A channel
//! the link moves ends here; the backend then opens a new one through the link, once per move.
//!
//! Blocking calls run on the link's runtime with `block_on`, so call them from plain threads
//! (WinFsp's and the mount's), never from an async task.

use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use datalink::{Channel, ChannelStatus, Event, Kind, Link, OpenError, Reach};
pub use datalink::Priority;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use super::{AbortSlot, DEFAULT_RECV_TIMEOUT_MS, IoResult, Transport};
use crate::error::FsError;
use crate::logf;

pub const SERVICE: &str = "files";

pub struct LinkTransport {
    priority: Priority,
    ch: Option<Channel>,
    timeout: Duration,
    abort: Option<AbortSlot>,
    /// true fails every blocked and later call at once
    kill: Arc<watch::Sender<bool>>,
    failure: &'static str,
    /// The last open found no transport up.
    no_transport: bool,
}

/// The link's search gave up (`Reach::Unreachable`); cleared by any other reach.
static UNREACHABLE: AtomicBool = AtomicBool::new(false);

impl LinkTransport {
    /// `Interactive` for requests and metadata, `Bulk` for lanes that move file data.
    pub fn new(priority: Priority) -> Self {
        watch_link();
        Self {
            priority,
            ch: None,
            timeout: Duration::from_millis(DEFAULT_RECV_TIMEOUT_MS as u64),
            abort: None,
            kill: Arc::new(watch::channel(false).0),
            failure: "",
            no_transport: false,
        }
    }

    fn killed(&self) -> bool {
        *self.kill.borrow() || self.abort.as_ref().is_some_and(AbortSlot::aborted)
    }

    fn fail(&mut self, f: Fail) -> FsError {
        self.failure = f.text();
        // a half-read reply leaves the stream out of step: never reuse it
        self.ch = None;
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
                self.no_transport = false;
                Ok(())
            }
            Err(f) => {
                self.no_transport = matches!(f, Fail::Open(OpenError::NoTransport));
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
        let Some(ch) = self.ch.as_mut() else { return Err(FsError::NotConnected) };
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
        let t = self.timeout;
        let Some(ch) = self.ch.as_mut() else { return Err(FsError::NotConnected) };
        let r = block(&self.kill, async move {
            match tokio::time::timeout(t, ch.read(out)).await {
                Err(_) => Err(Fail::Timeout),
                Ok(Ok(0)) => Err(ended(ch)),
                Ok(Ok(n)) => Ok(n),
                Ok(Err(e)) => Err(if ch.status() == ChannelStatus::Open { Fail::Io(e) } else { ended(ch) }),
            }
        });
        r.map_err(|f| self.fail(f))
    }

    fn close(&mut self) {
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
    fn wants_switch(&self) -> bool {
        self.ch.as_ref().is_some_and(|c| c.status() == ChannelStatus::Moved)
    }

    fn link_name(&self) -> &'static str {
        match self.ch.as_ref().map(|c| c.transport.kind) {
            Some(Kind::Wired) => "cable",
            Some(Kind::Wifi) => "Wi-Fi",
            Some(Kind::Bluetooth) => "Bluetooth",
            None => "",
        }
    }

    fn set_abort(&mut self, slot: AbortSlot) {
        self.abort = Some(slot);
    }

    fn abort_hook(&mut self) -> Option<Box<dyn Fn() + Send + Sync>> {
        let kill = self.kill.clone();
        Some(Box::new(move || {
            kill.send_replace(true);
        }))
    }

    fn event_driven(&self) -> bool {
        true
    }

    fn failure(&self) -> &'static str {
        self.failure
    }

    fn hopeless(&self) -> bool {
        self.no_transport && UNREACHABLE.load(Ordering::SeqCst)
    }
}

impl Drop for LinkTransport {
    fn drop(&mut self) {
        self.close();
    }
}

fn open_failure(e: &OpenError) -> &'static str {
    match e {
        OpenError::NoTransport => "the phone is not connected (no cable, Wi-Fi or Bluetooth link is up)",
        OpenError::Bandwidth => "the link is too slow for the drive",
        OpenError::UnknownService(_) => "Files is not running on the phone",
        OpenError::Busy(_) => "the phone is busy",
        OpenError::Refused(_) => "the phone refused the drive",
        OpenError::Timeout => "the phone did not answer",
        OpenError::Io(_) => "the link failed",
    }
}

/// One status line per change, not one per lane and request.
fn note_open(e: Option<&OpenError>) {
    static LAST: Mutex<Option<&'static str>> = Mutex::new(None);
    let now = e.map(open_failure);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == now {
        return;
    }
    *last = now;
    match (now, e) {
        (Some(why), Some(e)) => logf!("link: cannot open the drive's channel: {why} ({e})"),
        _ => logf!("link: the drive's channel is open"),
    }
}

/// Turns the link's path events into link epochs, so a resend that waits for a path wakes on
/// the event instead of polling.
fn watch_link() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut rx = Link::global().events();
        let _ = std::thread::Builder::new().name("files-link".into()).spawn(move || {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match rx.blocking_recv() {
                    Ok(Event::Active { transport }) => {
                        match &transport {
                            Some(t) => logf!("link: the drive now runs over {t}"),
                            None => logf!("link: no link to the phone is up"),
                        }
                        super::link_changed();
                    }
                    Ok(Event::Reach { reach }) => {
                        UNREACHABLE.store(reach == Reach::Unreachable, Ordering::SeqCst);
                        super::link_changed();
                    }
                    // services: the phone's Files may have just registered
                    Ok(Event::Availability { .. } | Event::Up { .. } | Event::Down { .. } | Event::Services { .. }) => super::link_changed(),
                    Err(RecvError::Lagged(_)) => {
                        // a missed reach event must not leave the flag stale
                        UNREACHABLE.store(Link::global().status().reach == Reach::Unreachable, Ordering::SeqCst);
                        super::link_changed();
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => break,
                }
            }
        });
    });
}
