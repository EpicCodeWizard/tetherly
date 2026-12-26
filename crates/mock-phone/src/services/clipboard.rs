//! The `clipboard` service (`Sources/ClipboardFeature`): the PC opens one channel and holds it;
//! the phone says `HELLO status` with the hold feature and reads the PC's status, then starts
//! each session itself: `HELLO send` + bundle (a copy on the phone, the PC ACKs) or
//! `HELLO receive` (a paste on the phone: the PC sends its clipboard, the phone ACKs).
//! [`Clipboard::copy`] and [`Clipboard::paste`] are what the control port and tests call.

use crate::link::{Accepted, BoxStream};
use crate::MockPhone;
use clipboard_ios::core::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::Mutex;

type Reader = FrameReader<ReadHalf<BoxStream>>;
type Writer = FrameWriter<WriteHalf<BoxStream>>;

#[derive(Default)]
pub struct Clipboard {
    held: Mutex<Option<(Reader, Writer)>>,
    /// What the PC said in its status reply.
    pub status: std::sync::Mutex<Option<String>>,
    pub copies: std::sync::atomic::AtomicU64,
    pub pastes: std::sync::atomic::AtomicU64,
}

fn hello(intent: u8, hold: bool) -> Hello {
    let features = Hello::FEATURE_FULL_FIDELITY | Hello::FEATURE_WIN_FORMATS | if hold { Hello::FEATURE_HOLD } else { 0 };
    Hello { intent, role: Hello::ROLE_PHONE, features, token_hash: Hello::hash_token(None) }
}

impl Clipboard {
    /// The held channel is open and past its status exchange.
    pub async fn ready(&self) -> bool {
        self.held.lock().await.is_some()
    }

    /// Waits up to `t` for the held channel.
    pub async fn wait_ready(&self, t: Duration) -> bool {
        let until = tokio::time::Instant::now() + t;
        while tokio::time::Instant::now() < until {
            if self.ready().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    async fn accept(self: Arc<Self>, a: Accepted) {
        let (r, w) = tokio::io::split(a.io);
        let (mut r, mut w) = (FrameReader::new(r, None), FrameWriter::new(w));
        let status = async {
            w.write_hello(&hello(Hello::INTENT_STATUS, true)).await?;
            w.write_control(FrameType::StatusRequest, 0).await?;
            w.flush().await?;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("before STATUS_REPLY"))?;
            if h.ty != FrameType::StatusReply {
                return Err(CbError::protocol(ErrorCode::Sequence, "expected STATUS_REPLY"));
            }
            r.read_payload().await
        };
        match status.await {
            Ok(p) => {
                *self.status.lock().unwrap_or_else(|e| e.into_inner()) = Some(String::from_utf8_lossy(&p).into_owned());
                *self.held.lock().await = Some((r, w));
            }
            Err(_) => {}
        }
    }

    /// The phone copies `content`: a send session on the held channel, done at the PC's ACK.
    pub async fn copy(&self, content: &ClipContent) -> Result<Duration, String> {
        let mut g = self.held.lock().await;
        let (r, w) = g.as_mut().ok_or("the PC has no clipboard channel open")?;
        let t0 = std::time::Instant::now();
        let res = async {
            w.write_hello(&hello(Hello::INTENT_SEND, false)).await?;
            write_bundle(w, content).await?;
            w.flush().await?;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("before ACK"))?;
            if h.ty != FrameType::Ack {
                return Err(CbError::protocol(ErrorCode::Sequence, "expected ACK"));
            }
            Ok(())
        }
        .await;
        match res {
            Ok(()) => {
                self.copies.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(t0.elapsed())
            }
            Err(e) => {
                // the channel is out of step now: drop it, the PC opens a new one
                *g = None;
                Err(e.to_string())
            }
        }
    }

    pub async fn copy_text(&self, text: &str) -> Result<Duration, String> {
        self.copy(&ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text(text, uti::PLAIN_TEXT, false))])).await
    }

    /// The phone pastes: a receive session; the PC's clipboard as it arrived.
    pub async fn paste(&self, spill: &std::path::Path) -> Result<(ClipContent, Duration), String> {
        let mut g = self.held.lock().await;
        let (r, w) = g.as_mut().ok_or("the PC has no clipboard channel open")?;
        let t0 = std::time::Instant::now();
        let res = async {
            w.write_hello(&hello(Hello::INTENT_RECEIVE, false)).await?;
            w.flush().await?;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("before HELLO"))?;
            if h.ty == FrameType::Error {
                let e = r.read_error().await?;
                return Err(CbError::Peer { code: e.code, message: e.message });
            }
            if h.ty != FrameType::Hello {
                return Err(CbError::protocol(ErrorCode::Sequence, "expected HELLO"));
            }
            r.read_hello().await?;
            let content = read_bundle(r, spill).await?;
            let el = t0.elapsed();
            w.write_control(FrameType::Ack, 0).await?;
            w.flush().await?;
            Ok((content, el))
        }
        .await;
        match res {
            Ok(v) => {
                self.pastes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(v)
            }
            Err(e) => {
                *g = None;
                Err(e.to_string())
            }
        }
    }

    /// The text of a pasted bundle, if it has any.
    pub fn text_of(c: &ClipContent) -> Option<String> {
        c.items.iter().flat_map(|i| i.reps.iter()).find(|r| r.uti == uti::PLAIN_TEXT).and_then(|r| r.read_all().ok()).map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}

pub fn handler(m: Arc<MockPhone>) -> impl Fn(Accepted) + Send + Sync {
    move |a: Accepted| {
        tokio::spawn(m.clipboard.clone().accept(a));
    }
}

/// The phone copies a made-up line every `every` (the config's `clip_every_ms`).
pub fn auto_copy(m: Arc<MockPhone>, every: Duration) {
    tokio::spawn(async move {
        let mut n = 0u64;
        loop {
            tokio::time::sleep(every).await;
            n += 1;
            let _ = m.clipboard.copy_text(&format!("Copied on the mock iPhone #{n}")).await;
        }
    });
}
