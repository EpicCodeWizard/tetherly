//! Session budget for clipboard channels, and the debug session trace.

use std::fmt::Write as _;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

use crate::core::*;

const FREE_BYTES: u64 = 1024 * 1024;
const BYTES_PER_EXTRA_SECOND: f64 = 8.0 * 1024.0 * 1024.0;
/// Bytes moved may take this many times their time at the link's measured speed.
const SPEED_FACTOR: f64 = 2.0;
const WRITE_PIECE: usize = 256 * 1024;

/// No progress within the idle timeout, and in total base (the slack) + twice the bytes moved at
/// the channel's link speed. Without a link figure: base + 1 s per 8 MiB above 1 MiB.
pub struct SessionBudget {
    pub idle: Duration,
    base: Duration,
    /// The channel's link speed, current at each check (a re-measure mid-session counts).
    rate: Option<tokio::sync::watch::Receiver<datalink::LinkSpeed>>,
    clock: Mutex<(Option<Instant>, Duration)>,
    pub read: AtomicU64,
    pub written: AtomicU64,
}

impl SessionBudget {
    /// No deadline: a held link waiting for the phone's next HELLO.
    pub fn unlimited() -> Arc<Self> {
        Self::new(Duration::from_secs(30 * 86400), Duration::from_secs(30 * 86400))
    }
    pub fn new(idle: Duration, base: Duration) -> Arc<Self> {
        Arc::new(Self { idle, base, rate: None, clock: Mutex::new((Some(Instant::now()), Duration::ZERO)), read: AtomicU64::new(0), written: AtomicU64::new(0) })
    }
    /// The total deadline scales with the link speed `rate` reports.
    pub fn with_rate(idle: Duration, base: Duration, rate: tokio::sync::watch::Receiver<datalink::LinkSpeed>) -> Arc<Self> {
        Arc::new(Self { idle, base, rate: Some(rate), clock: Mutex::new((Some(Instant::now()), Duration::ZERO)), read: AtomicU64::new(0), written: AtomicU64::new(0) })
    }
    /// The total allowed after moving `moved` bytes.
    pub fn total(&self, moved: u64) -> Duration {
        let extra = match &self.rate {
            Some(r) => r.borrow().secs_for(moved) * SPEED_FACTOR,
            None => moved.saturating_sub(FREE_BYTES) as f64 / BYTES_PER_EXTRA_SECOND,
        };
        self.base + Duration::from_secs_f64(extra)
    }
    /// Local work such as clipboard access does not count.
    pub fn pause(&self) {
        let mut c = self.clock.lock().unwrap();
        if let Some(s) = c.0.take() {
            c.1 += s.elapsed();
        }
    }
    pub fn resume(&self) {
        let mut c = self.clock.lock().unwrap();
        if c.0.is_none() {
            c.0 = Some(Instant::now());
        }
    }
    fn elapsed(&self) -> Duration {
        let c = self.clock.lock().unwrap();
        c.1 + c.0.map(|s| s.elapsed()).unwrap_or_default()
    }
    pub fn moved(&self) -> u64 {
        self.read.load(Ordering::Relaxed) + self.written.load(Ordering::Relaxed)
    }
    fn check(&self) -> std::io::Result<()> {
        if self.elapsed() > self.total(self.moved()) {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "session deadline exceeded"));
        }
        Ok(())
    }
}

pub type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
pub type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

pub struct TimedRead {
    inner: BoxRead,
    budget: Arc<SessionBudget>,
    timer: Option<Pin<Box<Sleep>>>,
}

impl TimedRead {
    pub fn new(inner: BoxRead, budget: Arc<SessionBudget>) -> Self {
        Self { inner, budget, timer: None }
    }
    pub fn set_budget(&mut self, budget: Arc<SessionBudget>) {
        self.budget = budget;
        self.timer = None;
    }
}

impl AsyncRead for TimedRead {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let me = &mut *self;
        if me.timer.is_none() {
            me.budget.check()?;
        }
        let before = buf.filled().len();
        match Pin::new(&mut me.inner).poll_read(cx, buf) {
            Poll::Ready(r) => {
                me.timer = None;
                me.budget.read.fetch_add((buf.filled().len() - before) as u64, Ordering::Relaxed);
                Poll::Ready(r)
            }
            Poll::Pending => {
                // armed only when the read has to wait: most reads are served from what arrived
                let idle = me.budget.idle;
                let t = me.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
                if t.as_mut().poll(cx).is_ready() {
                    me.timer = None;
                    return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "no progress reading")));
                }
                Poll::Pending
            }
        }
    }
}

pub struct TimedWrite {
    inner: BoxWrite,
    budget: Arc<SessionBudget>,
    timer: Option<Pin<Box<Sleep>>>,
}

impl TimedWrite {
    pub fn new(inner: BoxWrite, budget: Arc<SessionBudget>) -> Self {
        Self { inner, budget, timer: None }
    }
    pub fn set_budget(&mut self, budget: Arc<SessionBudget>) {
        self.budget = budget;
        self.timer = None;
    }
}

impl AsyncWrite for TimedWrite {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let me = &mut *self;
        if me.timer.is_none() {
            me.budget.check()?;
        }
        // each piece gets its own progress window; the data link schedules realtime channels first
        let part = &buf[..buf.len().min(WRITE_PIECE)];
        match Pin::new(&mut me.inner).poll_write(cx, part) {
            Poll::Ready(r) => {
                me.timer = None;
                if let Ok(n) = &r {
                    me.budget.written.fetch_add(*n as u64, Ordering::Relaxed);
                }
                Poll::Ready(r)
            }
            Poll::Pending => {
                let idle = me.budget.idle;
                let t = me.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
                if t.as_mut().poll(cx).is_ready() {
                    me.timer = None;
                    return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "no progress writing")));
                }
                Poll::Pending
            }
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub struct TeeRead {
    inner: BoxRead,
    copy: Arc<Mutex<Option<std::fs::File>>>,
}

impl AsyncRead for TeeRead {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &r
            && let Some(f) = self.copy.lock().unwrap().as_mut()
        {
            let _ = f.write_all(&buf.filled()[before..]);
        }
        r
    }
}

pub struct TeeWrite {
    inner: BoxWrite,
    copy: Arc<Mutex<Option<std::fs::File>>>,
}

impl AsyncWrite for TeeWrite {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r
            && let Some(f) = self.copy.lock().unwrap().as_mut()
        {
            let _ = f.write_all(&buf[..*n]);
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub const MAX_SESSIONS: usize = 300;

/// Debug trace of one wired session. Holds clipboard content; only written while tracing is on.
pub struct SessionTrace {
    root: PathBuf,
    dir: PathBuf,
    received: Arc<Mutex<Option<std::fs::File>>>,
    sent: Arc<Mutex<Option<std::fs::File>>>,
    finished: bool,
}

impl SessionTrace {
    pub fn start(root: &Path) -> std::io::Result<Self> {
        let stamp = chrono::Local::now().format("%Y-%m-%d %H.%M.%S%.3f").to_string();
        let mut dir = root.join(format!("{stamp} in progress"));
        let mut i = 2;
        while dir.exists() {
            dir = root.join(format!("{stamp}-{i} in progress"));
            i += 1;
        }
        std::fs::create_dir_all(&dir)?;
        let received = std::fs::File::create(dir.join("received.bin"))?;
        let sent = std::fs::File::create(dir.join("sent.bin"))?;
        Ok(Self {
            root: root.to_path_buf(),
            dir,
            received: Arc::new(Mutex::new(Some(received))),
            sent: Arc::new(Mutex::new(Some(sent))),
            finished: false,
        })
    }

    pub fn wrap(&self, r: BoxRead, w: BoxWrite) -> (BoxRead, BoxWrite) {
        (Box::new(TeeRead { inner: r, copy: self.received.clone() }), Box::new(TeeWrite { inner: w, copy: self.sent.clone() }))
    }

    pub async fn finish(&mut self, kind: &str, outcome: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.received.lock().unwrap().take();
        self.sent.lock().unwrap().take();
        let name = self.dir.file_name().unwrap().to_string_lossy().replace(" in progress", &format!(" {kind} {}", sanitize(outcome)));
        let mut fin = self.dir.with_file_name(name);
        if std::fs::rename(&self.dir, &fin).is_err() {
            fin = self.dir.clone();
        }
        let mut sb = String::new();
        let _ = writeln!(sb, "ClipBridge wired session trace, {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"));
        let _ = writeln!(sb, "kind: {kind}, outcome: {outcome}");
        decode(&fin.join("received.bin"), "received (phone to PC)", &fin.join("received"), &mut sb).await;
        decode(&fin.join("sent.bin"), "sent (PC to phone)", &fin.join("sent"), &mut sb).await;
        let _ = std::fs::write(fin.join("frames.txt"), sb);
        prune(&self.root);
    }
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 32 { '_' } else { c }).collect::<String>().trim().to_string()
}

pub fn rep_file_name(h: &FrameHeader, rep: usize) -> String {
    let base = h.name.clone().unwrap_or_else(|| h.uti.clone());
    let ext = if h.name.is_some() {
        ""
    } else {
        match h.uti.as_str() {
            uti::HTML => ".html",
            uti::RTF => ".rtf",
            uti::PNG => ".png",
            uti::JPEG => ".jpg",
            uti::PLAIN_TEXT | "public.plain-text" | uti::URL => ".txt",
            "com.adobe.pdf" => ".pdf",
            _ => ".bin",
        }
    };
    let name = sanitize(&format!("item{}-{} {}", h.index, rep, base)) + ext;
    if name.chars().count() > 180 { name.chars().take(180).collect::<String>() + ext } else { name }
}

async fn decode(bin: &Path, label: &str, rep_dir: &Path, sb: &mut String) {
    let len = std::fs::metadata(bin).map(|m| m.len()).unwrap_or(0);
    let _ = writeln!(sb);
    let _ = writeln!(sb, "===== {label}: {len} bytes =====");
    if len == 0 {
        let _ = writeln!(sb, "(nothing)");
        return;
    }
    let Ok(f) = tokio::fs::File::open(bin).await else { return };
    let mut r = FrameReader::new(f, None);
    let mut n = 0;
    let mut rep_in_item: std::collections::HashMap<u16, usize> = Default::default();
    loop {
        let h = match r.read_header().await {
            Ok(Some(h)) => h,
            Ok(None) => break,
            Err(e) => {
                let _ = writeln!(sb, "\ndecode stopped at byte {}: {e}", r.position);
                return;
            }
        };
        let payload = match r.read_payload().await {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(sb, "\ndecode stopped at byte {}: {e}", r.position);
                return;
            }
        };
        let _ = write!(sb, "#{n} {}", h.ty.name());
        n += 1;
        match h.ty {
            FrameType::Item => {
                let k = rep_in_item.entry(h.index).or_default();
                *k += 1;
                let _ = write!(sb, " index {} count {} flags {} uti {}", h.index, h.count, h.flags, h.uti);
                if let Some(name) = &h.name {
                    let _ = write!(sb, " name \"{name}\"");
                }
                if let Ok(d) = WinFormatDescriptor::decode(&h.desc) {
                    let _ = write!(
                        sb,
                        " windows[{:?} {:?} id {} \"{}\" tymed {} aspect {} lindex {} status {} flags {}]",
                        d.kind,
                        d.source,
                        d.format_id,
                        d.name,
                        d.tymed,
                        d.aspect,
                        d.lindex,
                        d.status.name(),
                        d.flags
                    );
                }
                let _ = write!(sb, " payload {} bytes", payload.len());
                let _ = std::fs::create_dir_all(rep_dir);
                let file = rep_dir.join(rep_file_name(&h, *k));
                let _ = std::fs::write(&file, &payload);
                let _ = write!(sb, " -> {}\\{}", rep_dir.file_name().unwrap().to_string_lossy(), file.file_name().unwrap().to_string_lossy());
            }
            FrameType::Hello => {
                if let Ok(hello) = Hello::decode(&payload) {
                    let _ = write!(
                        sb,
                        " intent {} role {} features {} token hash {}",
                        hello.intent,
                        hello.role,
                        hello.features,
                        if hello.is_unpaired() { "none" } else { "set" }
                    );
                }
            }
            FrameType::BundleManifest => {
                if let Ok(m) = BundleManifest::decode(&payload, &ReaderLimits::default()) {
                    let _ = write!(sb, " items {} reps {} flags {} total {} bytes", m.item_count, m.entries.len(), m.flags, m.total_bytes);
                    for e in &m.entries {
                        let _ = write!(
                            sb,
                            "\n      index {} {}{} {} bytes status {}",
                            e.index,
                            e.uti,
                            e.name.as_ref().map(|n| format!(" \"{n}\"")).unwrap_or_default(),
                            e.payload_len,
                            e.status.name()
                        );
                    }
                }
            }
            FrameType::Error => {
                if let Ok(e) = ErrorFrame::decode(&payload) {
                    let _ = write!(sb, " code {} message \"{}\"", e.code.name(), e.message);
                }
            }
            FrameType::StatusReply => {
                let _ = write!(sb, " {}", String::from_utf8_lossy(&payload));
            }
            FrameType::End => {
                let _ = write!(sb, " count {}", h.count);
            }
            _ => {}
        }
        let _ = writeln!(sb);
    }
}

fn prune(root: &Path) {
    let Ok(rd) = std::fs::read_dir(root) else { return };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let extra = dirs.len().saturating_sub(MAX_SESSIONS);
    for d in dirs.into_iter().take(extra) {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use datalink::{Class, LinkSpeed};

    #[test]
    fn total_scales_with_link_speed() {
        let (tx, rx) = tokio::sync::watch::channel(LinkSpeed { bytes_per_sec: 1_000_000, class: Class::High, measured: true });
        let b = SessionBudget::with_rate(Duration::from_secs(2), Duration::from_secs(5), rx);
        // 10 MB at 1 MB/s, twice over, plus 5 s of slack
        assert_eq!(b.total(10_000_000), Duration::from_secs(25));
        tx.send_replace(LinkSpeed { bytes_per_sec: 20_000, class: Class::Low, measured: false });
        assert_eq!(b.total(100_000), Duration::from_secs(15));
        let fixed = SessionBudget::new(Duration::from_secs(2), Duration::from_secs(5));
        assert_eq!(fixed.total(1024 * 1024 + 8 * 1024 * 1024), Duration::from_secs(6));
    }
}
