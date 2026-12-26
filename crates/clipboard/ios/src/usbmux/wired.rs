//! The clipboard service on the data link: opens the phone's "clipboard" channel through
//! `datalink::Link` and runs clipboard sessions on it, one after another, as on a held link.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use datalink::{Channel, ChannelStatus, Event as LinkEvent, Link as DataLink, OpenError, Priority};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::session::*;
use crate::core::*;

const SOURCE: &str = "wired";
/// The phone registers this service with `DataLink.shared`.
pub const SERVICE: &str = "clipboard";

pub type TraceDirFn = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;
pub type LatencyFn = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Clone)]
pub struct WiredOptions {
    pub trace_directory: Option<TraceDirFn>,
    pub idle_timeout: Duration,
    pub session_budget: Duration,
    pub clipboard_timeout: Duration,
    pub spill_directory: Option<PathBuf>,
    pub limits: Option<ReaderLimits>,
    pub hold: bool,
    pub latency: Option<LatencyFn>,
}

impl Default for WiredOptions {
    fn default() -> Self {
        Self {
            trace_directory: None,
            idle_timeout: Duration::from_secs(2),
            session_budget: Duration::from_secs(5),
            clipboard_timeout: Duration::from_secs(30),
            spill_directory: None,
            limits: None,
            hold: true,
            latency: None,
        }
    }
}

struct Running {
    ct: CancellationToken,
    task: JoinHandle<()>,
}

struct Inner {
    clipboard: Arc<dyn ClipboardAdapter>,
    context: Arc<dyn BridgeContext>,
    log: Option<Arc<dyn EventLog>>,
    opt: WiredOptions,
    spill_dir: PathBuf,
    live_spill: Mutex<Vec<PathBuf>>,
    handler: Mutex<Option<SessionHandler>>,
    open: AtomicBool,
    channels: AtomicU64,
    /// The last open failure shown, so each one is reported once.
    last_error: Mutex<Option<String>>,
}

pub struct WiredService {
    inner: Arc<Inner>,
    running: tokio::sync::Mutex<Option<Running>>,
    is_running: AtomicBool,
}

impl WiredService {
    pub fn new(clipboard: Arc<dyn ClipboardAdapter>, context: Arc<dyn BridgeContext>, log: Option<Arc<dyn EventLog>>, opt: WiredOptions) -> Self {
        let spill_dir = opt.spill_directory.clone().unwrap_or_else(|| std::env::temp_dir().join(tetherly_windows::instance::file_name("Tetherly")).join("clipboard").join("wired"));
        Self {
            inner: Arc::new(Inner {
                clipboard,
                context,
                log,
                opt,
                spill_dir,
                live_spill: Mutex::new(Vec::new()),
                handler: Mutex::new(None),
                open: AtomicBool::new(false),
                channels: AtomicU64::new(0),
                last_error: Mutex::new(None),
            }),
            running: tokio::sync::Mutex::new(None),
            is_running: false.into(),
        }
    }

    /// Channels opened since start.
    pub fn held_links(&self) -> u64 {
        self.inner.channels.load(Ordering::SeqCst)
    }

    /// A channel to the phone is open now.
    pub fn is_held(&self) -> bool {
        self.inner.open.load(Ordering::SeqCst)
    }

    pub async fn dispose(&self) {
        TransportService::stop(self).await;
        let files = std::mem::take(&mut *self.inner.live_spill.lock().unwrap());
        delete_files(&files);
    }
}

impl TransportService for WiredService {
    fn mode(&self) -> BridgeMode {
        BridgeMode::Wired
    }

    fn is_running(&self) -> bool {
        self.is_running.load(Ordering::SeqCst)
    }

    fn set_session_handler(&self, h: Option<SessionHandler>) {
        *self.inner.handler.lock().unwrap() = h;
    }

    fn failed(&self) -> bool {
        match self.running.try_lock() {
            Ok(g) => g.as_ref().is_some_and(|r| !r.ct.is_cancelled() && r.task.is_finished()),
            Err(_) => false,
        }
    }

    fn start(&self) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            let mut g = self.running.lock().await;
            if g.is_some() {
                return Ok(());
            }
            let ct = CancellationToken::new();
            let task = tokio::spawn(self.inner.clone().serve(ct.clone()));
            *g = Some(Running { ct, task });
            self.is_running.store(true, Ordering::SeqCst);
            self.inner.log(ClipEvent::new(SOURCE, "clipboard service started on the data link"));
            Ok(())
        })
    }

    fn stop(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut g = self.running.lock().await;
            let Some(r) = g.take() else { return };
            r.ct.cancel();
            let _ = r.task.await;
            self.is_running.store(false, Ordering::SeqCst);
            self.inner.log(ClipEvent::new(SOURCE, "clipboard service stopped"));
        })
    }
}

fn delete_files(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

enum Fail {
    Codec(CbError),
}

impl From<CbError> for Fail {
    fn from(e: CbError) -> Self {
        Fail::Codec(e)
    }
}

struct Link {
    reader: FrameReader<TimedRead>,
    writer: FrameWriter<TimedWrite>,
    budget: Arc<SessionBudget>,
    trace: Option<SessionTrace>,
}

impl Link {
    fn new(ch: Channel, trace: Option<SessionTrace>, budget: Arc<SessionBudget>, limits: Option<ReaderLimits>) -> Self {
        let (r, w) = tokio::io::split(ch);
        let (r, w): (BoxRead, BoxWrite) = (Box::new(r), Box::new(w));
        let (r, w) = match &trace {
            Some(t) => t.wrap(r, w),
            None => (r, w),
        };
        // one channel write per flush instead of one per frame; every session ends with a flush
        let w: BoxWrite = Box::new(BufWriter::with_capacity(64 * 1024, w));
        Self {
            reader: FrameReader::new(TimedRead::new(r, budget.clone()), limits),
            writer: FrameWriter::new(TimedWrite::new(w, budget.clone())),
            budget,
            trace,
        }
    }

    fn rebudget(&mut self, b: Arc<SessionBudget>) {
        self.reader.get_mut().set_budget(b.clone());
        self.writer.get_mut().set_budget(b.clone());
        self.budget = b;
    }
}

enum End {
    Closed(&'static str),
    Done,
}

enum Step {
    Next,
    Done(&'static str, String),
}

struct Stages {
    start: Instant,
    last: Instant,
    held: bool,
    list: Vec<(&'static str, Duration)>,
    followup: Option<Followup>,
}

const FOLLOWUP_WAIT: Duration = Duration::from_secs(60);

impl Stages {
    fn new(start: Instant, held: bool) -> Self {
        Self { start, last: start, held, list: Vec::new(), followup: None }
    }
    fn mark(&mut self, name: &'static str) {
        let now = Instant::now();
        self.list.push((name, now - self.last));
        self.last = now;
    }
}

pub fn latency_json(direction: &str, held: bool, bytes: u64, items: Option<usize>, total: Duration, stages: &[(&str, Duration)]) -> String {
    let mut o = String::with_capacity(256);
    let _ = write!(
        o,
        "{{\"feature\":\"clipboard\",\"direction\":\"{direction}\",\"link\":\"{}\",\"bytes\":{bytes}",
        if held { "held" } else { "session" }
    );
    if let Some(n) = items {
        let _ = write!(o, ",\"items\":{n}");
    }
    o.push_str(",\"stages\":[");
    let all = std::iter::once(("total", total)).chain(stages.iter().copied());
    for (i, (name, d)) in all.enumerate() {
        let us = d.as_micros() as u64;
        if i > 0 {
            o.push(',');
        }
        let _ = write!(o, "{{\"name\":\"{name}\",\"p50_us\":{us},\"p99_us\":{us},\"max_us\":{us},\"n\":1}}");
    }
    o.push_str("]}");
    o
}

impl Inner {
    fn log(&self, e: ClipEvent) {
        if let Some(l) = &self.log {
            l.write(e);
        }
    }

    /// `session_budget` is the slack on top of twice the bytes' time at the channel's link speed.
    fn session_budget(&self, rate: &tokio::sync::watch::Receiver<datalink::LinkSpeed>) -> Arc<SessionBudget> {
        SessionBudget::with_rate(self.opt.idle_timeout, self.opt.session_budget, rate.clone())
    }

    /// Opens the channel, serves it until it ends, and opens it again: at once after a move or
    /// after a channel that carried sessions, else per [`Wait`]: on the next link event, or also
    /// after [`RETRY`] when the transport may still be up and nothing would wake us.
    async fn serve(self: Arc<Self>, ct: CancellationToken) {
        let link = DataLink::global();
        let mut events = link.events();
        let mut wait: Option<Wait> = None;
        while !ct.is_cancelled() {
            if let Some(w) = wait
                && !next_link_event(&mut events, &ct, w.retry()).await
            {
                break;
            }
            // events before this attempt are covered by it; only later ones should wake the next wait
            drain(&mut events);
            let r = tokio::select! {
                _ = ct.cancelled() => break,
                r = link.open_async(SERVICE, Priority::Interactive) => r,
            };
            let ch = match r {
                Ok(ch) => ch,
                Err(e) => {
                    self.open_failed(&e);
                    wait = Some(Wait::after_open_error(&e));
                    continue;
                }
            };
            *self.last_error.lock().unwrap() = None;
            self.channels.fetch_add(1, Ordering::SeqCst);
            self.open.store(true, Ordering::SeqCst);
            let status = ch.status_watch();
            let via = ch.transport.to_string();
            let used = self.held_loop(ch, &via, &ct).await;
            self.open.store(false, Ordering::SeqCst);
            let st = *status.borrow();
            wait = Wait::after_channel(used, st);
        }
    }

    fn open_failed(&self, e: &OpenError) {
        let msg = match e {
            OpenError::NoTransport => "clipboard: the phone is not connected".to_string(),
            OpenError::Bandwidth => "clipboard: unavailable on this connection".to_string(),
            OpenError::UnknownService(_) => "clipboard: the phone app does not offer the clipboard".to_string(),
            other => format!("clipboard: {other}"),
        };
        {
            let mut last = self.last_error.lock().unwrap();
            if last.as_deref() == Some(msg.as_str()) {
                return;
            }
            *last = Some(msg.clone());
        }
        let mut ev = ClipEvent::new(SOURCE, msg);
        ev.is_error = true;
        self.log(ev.clone());
        let h = self.handler.lock().unwrap().clone();
        if let Some(h) = h {
            h(BridgeMode::Wired, &ev);
        }
    }

    /// Runs sessions until the channel ends; true when at least one HELLO arrived.
    async fn held_loop(&self, ch: Channel, via: &str, ct: &CancellationToken) -> bool {
        let trace = self.opt.trace_directory.as_ref().and_then(|f| f()).and_then(|root| SessionTrace::start(&root).ok());
        let rate = ch.link_watch();
        let mut link = Link::new(ch, trace, SessionBudget::unlimited(), self.opt.limits);
        self.log(ClipEvent::new(SOURCE, format!("clipboard channel open ({via})")));
        let mut used = false;
        let (kind, why): (&'static str, String) = loop {
            link.rebudget(SessionBudget::unlimited());
            // dropping a half-read header is fine: the channel is closing anyway
            let h = tokio::select! {
                _ = ct.cancelled() => break ("hold", "stopped".into()),
                h = link.reader.read_header() => h,
            };
            match h {
                Ok(None) => break ("hold", "closed".into()),
                Err(e) => break ("hold", classify(&e).1),
                Ok(Some(h)) => {
                    used = true;
                    let started = Instant::now();
                    link.rebudget(self.session_budget(&rate));
                    match self.run_one(&mut link, Some(h), started, ct, true).await {
                        Step::Next => continue,
                        Step::Done(k, o) => break (k, o),
                    }
                }
            }
        };
        self.log(ClipEvent::new(SOURCE, format!("clipboard channel closed ({why})")));
        if let Some(t) = link.trace.as_mut() {
            t.finish(kind, &why).await;
        }
        used
    }

    async fn run_one(&self, link: &mut Link, first: Option<FrameHeader>, started: Instant, stop: &CancellationToken, held: bool) -> Step {
        let mut kind: &'static str = "session";
        let mut items: Option<usize> = None;
        let mut st = Stages::new(started, held);
        let res = tokio::select! {
            _ = stop.cancelled() => None,
            r = self.session_body(link, first, &mut kind, &mut items, &mut st) => Some(r),
        };
        let budget = link.budget.clone();
        match res {
            None => {
                self.emit(&format!("wired {kind} cancelled"), &budget, items, started, true);
                Step::Done(kind, "cancelled".into())
            }
            Some(Ok(End::Closed(closed))) => {
                self.emit(closed, &budget, None, started, true);
                Step::Done(kind, "closed before hello".into())
            }
            Some(Ok(End::Done)) => {
                self.emit(&format!("wired {kind} ok"), &budget, items, started, false);
                self.latency(kind, &mut st, budget.moved(), items);
                if held { Step::Next } else { Step::Done(kind, "ok".into()) }
            }
            Some(Err(Fail::Codec(e))) => {
                let (code, what) = classify(&e);
                if let Some(c) = code
                    && !link.writer.in_frame()
                {
                    let _ = tokio::time::timeout(Duration::from_millis(500), async {
                        let _ = link.writer.write_error(c, error_text(c)).await;
                        let _ = link.writer.flush().await;
                        linger(&mut link.writer, &mut link.reader).await;
                    })
                    .await;
                }
                let why = match &e {
                    CbError::Protocol { message, .. } => format!(" ({message})"),
                    CbError::Truncated(m) => format!(" ({m})"),
                    _ => String::new(),
                };
                self.emit(&format!("wired {kind} failed: {what}{why}"), &budget, items, started, true);
                Step::Done(kind, format!("failed {what}{why}"))
            }
        }
    }

    fn latency(&self, kind: &str, st: &mut Stages, bytes: u64, items: Option<usize>) {
        let Some(f) = &self.opt.latency else { return };
        let direction = match kind {
            "send" => "phone to pc",
            "receive" => "pc to phone",
            _ => "status",
        };
        let (held, total) = (st.held, st.last - st.start);
        let Some(followup) = st.followup.take() else {
            f(latency_json(direction, held, bytes, items, total, &st.list));
            return;
        };
        // the conversion runs after the ACK; wait for it here, off the link
        let (f, mut list) = (f.clone(), st.list.clone());
        tokio::spawn(async move {
            if let Ok(Ok(extra)) = tokio::time::timeout(FOLLOWUP_WAIT, followup).await {
                list.extend(extra);
            }
            f(latency_json(direction, held, bytes, items, total, &list));
        });
    }

    async fn session_body(
        &self,
        link: &mut Link,
        first: Option<FrameHeader>,
        kind: &mut &'static str,
        items: &mut Option<usize>,
        st: &mut Stages,
    ) -> Result<End, Fail> {
        let h = match first {
            Some(h) => h,
            None => {
                let Some(h) = link.reader.read_header().await? else { return Ok(End::Closed("wired session closed before hello")) };
                h
            }
        };
        if h.ty == FrameType::Error {
            return Err(peer_error(&mut link.reader).await.into());
        }
        if h.ty != FrameType::Hello {
            return Err(CbError::protocol(ErrorCode::Sequence, "expected HELLO").into());
        }
        let hello = link.reader.read_hello().await?;
        if hello.role != Hello::ROLE_PHONE {
            return Err(CbError::protocol(ErrorCode::BadFrame, "expected the phone role").into());
        }
        if !st.held {
            st.mark("wait for hello");
        }
        let token = self.context.token();
        let matched = !hello.is_unpaired()
            && token.as_deref().is_some_and(|t| !t.is_empty())
            && fixed_eq(&hello.token_hash, &Hello::hash_token(token.as_deref()));
        match hello.intent {
            Hello::INTENT_STATUS => {
                // the channel is already the held link; the grant tells the phone to keep using it.
                // It carries no data: each later session sends its own HELLO and is authorized again
                let hold = self.opt.hold && hello.features & Hello::FEATURE_HOLD != 0;
                *kind = "status";
                self.status(link, matched, hold).await?;
                st.mark("status");
            }
            Hello::INTENT_SEND => {
                *kind = "send";
                self.authorize(&hello, matched)?;
                *items = Some(self.receive_from_phone(link, st).await?);
            }
            _ => {
                *kind = "receive";
                self.authorize(&hello, matched)?;
                *items = Some(self.send_to_phone(link, st).await?);
            }
        }
        Ok(End::Done)
    }

    fn authorize(&self, hello: &Hello, matched: bool) -> CbResult<()> {
        let ok = if hello.is_unpaired() { !self.context.require_pairing_on_wired() } else { matched };
        if !ok {
            return Err(CbError::protocol(ErrorCode::Auth, "token hash mismatch"));
        }
        Ok(())
    }

    async fn status(&self, link: &mut Link, paired: bool, hold: bool) -> CbResult<()> {
        let h = link.reader.read_header().await?.ok_or_else(|| CbError::truncated("before STATUS_REQUEST"))?;
        if h.ty == FrameType::Error {
            return Err(peer_error(&mut link.reader).await);
        }
        if h.ty != FrameType::StatusRequest {
            return Err(CbError::protocol(ErrorCode::Sequence, "expected STATUS_REQUEST"));
        }
        let mut capabilities: Vec<String> = DEFAULT_CAPABILITIES.iter().map(|s| s.to_string()).collect();
        if hold {
            capabilities.push(CAPABILITY_HOLD.into());
        }
        let json = status_json_serialize(&BridgeStatus {
            mode: "wired".into(),
            pc_name: self.context.pc_name(),
            protocol: 2,
            capabilities,
            formats: true,
            paired,
        });
        if json.len() > limits::MAX_STATUS_REPLY {
            return Err(CbError::Other("status reply too large".into()));
        }
        link.writer.write_frame(&FrameHeader::control(FrameType::StatusReply, json.len() as u64, 0), &json).await?;
        link.writer.flush().await
    }

    // SEND: MANIFEST, ITEM*, END from the phone, then our ACK
    async fn receive_from_phone(&self, link: &mut Link, st: &mut Stages) -> CbResult<usize> {
        let content = read_bundle(&mut link.reader, &self.spill_dir).await?;
        st.mark("receive");
        let spilled = spilled_paths(&content, &self.spill_dir);
        link.budget.pause();
        let w = tokio::time::timeout(self.opt.clipboard_timeout, self.clipboard.write(content.clone())).await;
        let w = match w {
            Err(_) => Err(CbError::Timeout("clipboard write timed out".into())),
            Ok(r) => r,
        };
        if let Err(e) = w {
            delete_files(&spilled);
            return Err(e);
        }
        link.budget.resume();
        st.mark("clipboard write");
        st.followup = self.clipboard.take_followup();
        {
            // the clipboard holds the new content, so files backing the previous one can go
            let mut live = self.live_spill.lock().unwrap();
            delete_files(&live);
            *live = spilled;
        }
        link.writer.write_control(FrameType::Ack, 0).await?;
        link.writer.flush().await?;
        st.mark("ack");
        Ok(content.items.len())
    }

    // RECEIVE: our HELLO (role 2), MANIFEST, ITEM*, END, then the phone's ACK
    async fn send_to_phone(&self, link: &mut Link, st: &mut Stages) -> CbResult<usize> {
        link.budget.pause();
        let content = match tokio::time::timeout(self.opt.clipboard_timeout, self.clipboard.read()).await {
            Err(_) => return Err(CbError::Timeout("clipboard read timed out".into())),
            Ok(r) => r?,
        };
        link.budget.resume();
        st.mark("clipboard read");
        BundleManifest::from_content(&content)?;
        link.writer
            .write_hello(&Hello {
                intent: Hello::INTENT_RECEIVE,
                role: Hello::ROLE_PC,
                features: Hello::FEATURE_FULL_FIDELITY | Hello::FEATURE_WIN_FORMATS,
                token_hash: [0; 32],
            })
            .await?;
        write_bundle(&mut link.writer, &content).await?;
        st.mark("send");
        let h = link.reader.read_header().await?.ok_or_else(|| CbError::truncated("closed before ACK"))?;
        if h.ty == FrameType::Error {
            return Err(peer_error(&mut link.reader).await);
        }
        if h.ty != FrameType::Ack {
            return Err(CbError::protocol(ErrorCode::Sequence, "expected ACK"));
        }
        st.mark("ack");
        Ok(content.items.len())
    }

    fn emit(&self, message: &str, budget: &SessionBudget, items: Option<usize>, sw: Instant, is_error: bool) {
        let mut e = ClipEvent::new(SOURCE, message);
        e.bytes = Some(budget.moved());
        e.items = items;
        e.elapsed = Some(sw.elapsed());
        e.is_error = is_error;
        self.log(e.clone());
        let h = self.handler.lock().unwrap().clone();
        if let Some(h) = h {
            h(BridgeMode::Wired, &e);
        }
    }
}

fn fixed_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    d == 0
}

async fn peer_error(reader: &mut FrameReader<TimedRead>) -> CbError {
    match reader.read_error().await {
        Ok(e) => CbError::Peer { code: e.code, message: e.message },
        Err(e) => e,
    }
}

// closing with unread input sends a reset that can kill the ERROR in flight: half-close, then drain
async fn linger(writer: &mut FrameWriter<TimedWrite>, reader: &mut FrameReader<TimedRead>) {
    let _ = writer.get_mut().shutdown().await;
    let mut buf = vec![0u8; 64 * 1024];
    let mut drained = 0usize;
    while drained < 8 * 1024 * 1024 {
        match reader.get_mut().read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

fn spilled_paths(content: &ClipContent, root: &Path) -> Vec<PathBuf> {
    backing_paths(content).into_iter().filter(|p| p.starts_with(root)).collect()
}

fn classify(e: &CbError) -> (Option<ErrorCode>, String) {
    match e {
        CbError::Protocol { code, .. } => (Some(*code), code.name().into()),
        CbError::Truncated(_) => (None, "truncated".into()),
        CbError::Peer { code, .. } => (None, format!("peer error {}", code.name())),
        CbError::Timeout(_) => (Some(ErrorCode::Timeout), "Timeout".into()),
        CbError::Io(_) => (None, "connection lost".into()),
        _ => (Some(ErrorCode::Internal), "Internal".into()),
    }
}

fn error_text(c: ErrorCode) -> &'static str {
    match c {
        ErrorCode::BadMagic | ErrorCode::BadVersion | ErrorCode::BadFrame => "Bad frame",
        ErrorCode::TooLarge => "Too large",
        ErrorCode::Timeout => "Timed out",
        ErrorCode::Auth => "Not paired",
        ErrorCode::Unsupported => "Not supported",
        ErrorCode::Sequence => "Frame out of order",
        ErrorCode::Busy => "Busy",
        ErrorCode::Empty => "Clipboard is empty",
        _ => "PC error",
    }
}

/// Background retry when a failure would not be followed by a link event.
pub const RETRY: Duration = Duration::from_secs(5);

/// How to wait before the next open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// Only a link event can change the outcome (nothing up, service not offered).
    Event,
    /// A link event or [`RETRY`]: the transport is likely still up, so no event may come.
    EventOrRetry,
}

impl Wait {
    fn after_open_error(e: &OpenError) -> Wait {
        match e {
            OpenError::NoTransport | OpenError::Bandwidth | OpenError::UnknownService(_) => Wait::Event,
            OpenError::Busy(_) | OpenError::Refused(_) | OpenError::Timeout | OpenError::Io(_) => Wait::EventOrRetry,
        }
    }

    /// None: open again at once (moved, or the channel carried sessions and may have ended mid-transfer).
    fn after_channel(used: bool, status: ChannelStatus) -> Option<Wait> {
        if used || status == ChannelStatus::Moved { None } else { Some(Wait::EventOrRetry) }
    }

    fn retry(self) -> Option<Duration> {
        (self == Wait::EventOrRetry).then_some(RETRY)
    }
}

/// Events after which an open may succeed where it just failed.
fn wakes(e: &LinkEvent) -> bool {
    matches!(e, LinkEvent::Active { .. } | LinkEvent::Up { .. } | LinkEvent::Availability { .. } | LinkEvent::Services { .. })
}

fn drain(events: &mut broadcast::Receiver<LinkEvent>) {
    use broadcast::error::TryRecvError;
    loop {
        match events.try_recv() {
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => return,
        }
    }
}

/// True on a waking event or after `retry`; false once stopped or the link is gone.
async fn next_link_event(events: &mut broadcast::Receiver<LinkEvent>, ct: &CancellationToken, retry: Option<Duration>) -> bool {
    let timer = async {
        match retry {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(timer);
    loop {
        let e = tokio::select! {
            _ = ct.cancelled() => return false,
            _ = &mut timer => return true,
            e = events.recv() => e,
        };
        match e {
            Ok(e) if wakes(&e) => return true,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => return true,
            Err(broadcast::error::RecvError::Closed) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_json_shape() {
        let j = latency_json("pc to phone", true, 120, Some(1), Duration::from_micros(900), &[("clipboard read", Duration::from_micros(400))]);
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["feature"], "clipboard");
        assert_eq!(v["link"], "held");
        assert_eq!(v["stages"][0]["name"], "total");
        assert_eq!(v["stages"][0]["p50_us"], 900);
        assert_eq!(v["stages"][1]["name"], "clipboard read");
        assert_eq!(v["stages"][1]["n"], 1);
    }

    fn up() -> LinkEvent {
        LinkEvent::Up { transport: datalink::TransportId::of(datalink::Kind::Wifi), class: datalink::Class::High }
    }

    #[test]
    fn wait_after_open_error() {
        assert_eq!(Wait::after_open_error(&OpenError::NoTransport), Wait::Event);
        assert_eq!(Wait::after_open_error(&OpenError::Bandwidth), Wait::Event);
        assert_eq!(Wait::after_open_error(&OpenError::UnknownService("clipboard".into())), Wait::Event);
        for e in [OpenError::Busy("x".into()), OpenError::Refused("x".into()), OpenError::Timeout, OpenError::Io("x".into())] {
            assert_eq!(Wait::after_open_error(&e), Wait::EventOrRetry, "{e:?}");
        }
        assert_eq!(Wait::Event.retry(), None);
        assert_eq!(Wait::EventOrRetry.retry(), Some(RETRY));
    }

    #[test]
    fn wait_after_channel() {
        assert_eq!(Wait::after_channel(false, ChannelStatus::Moved), None);
        assert_eq!(Wait::after_channel(true, ChannelStatus::Moved), None);
        // mid-transfer end: reopen at once whatever the status
        assert_eq!(Wait::after_channel(true, ChannelStatus::Closed), None);
        assert_eq!(Wait::after_channel(true, ChannelStatus::Open), None);
        // closed by the phone with the transport up: no event may follow
        assert_eq!(Wait::after_channel(false, ChannelStatus::Closed), Some(Wait::EventOrRetry));
        assert_eq!(Wait::after_channel(false, ChannelStatus::Open), Some(Wait::EventOrRetry));
    }

    #[tokio::test]
    async fn wakes_on_services_not_on_speed() {
        let (tx, mut rx) = broadcast::channel(16);
        let ct = CancellationToken::new();
        let t = datalink::TransportId::of(datalink::Kind::Wired);
        tx.send(LinkEvent::Speed { transport: t.clone(), mbps: 1.0, up_mbps: 1.0, down_mbps: 1.0 }).unwrap();
        tx.send(LinkEvent::Services { transport: t, services: vec![SERVICE.into()] }).unwrap();
        assert!(next_link_event(&mut rx, &ct, None).await);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn drained_events_do_not_wake() {
        let (tx, mut rx) = broadcast::channel(16);
        let ct = CancellationToken::new();
        tx.send(up()).unwrap();
        tx.send(up()).unwrap();
        drain(&mut rx);
        let w = tokio::time::timeout(Duration::from_millis(100), next_link_event(&mut rx, &ct, None)).await;
        assert!(w.is_err(), "a stale event woke the wait");
        tx.send(up()).unwrap();
        assert!(next_link_event(&mut rx, &ct, None).await);
    }

    #[tokio::test]
    async fn retry_wakes_without_events_and_stop_ends() {
        let (tx, mut rx) = broadcast::channel::<LinkEvent>(16);
        let ct = CancellationToken::new();
        let t0 = Instant::now();
        assert!(next_link_event(&mut rx, &ct, Some(Duration::from_millis(50))).await);
        assert!(t0.elapsed() >= Duration::from_millis(50));
        ct.cancel();
        assert!(!next_link_event(&mut rx, &ct, None).await);
        drop(tx);
        assert!(!next_link_event(&mut rx, &CancellationToken::new(), None).await);
    }

    #[tokio::test]
    async fn lag_wakes() {
        let (tx, mut rx) = broadcast::channel(2);
        let t = datalink::TransportId::of(datalink::Kind::Wired);
        for _ in 0..5 {
            tx.send(LinkEvent::Speed { transport: t.clone(), mbps: 1.0, up_mbps: 1.0, down_mbps: 1.0 }).unwrap();
        }
        assert!(next_link_event(&mut rx, &CancellationToken::new(), None).await);
    }
}
