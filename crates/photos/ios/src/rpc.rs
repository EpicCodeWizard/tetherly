//! Requests and replies over one channel, many in flight at once, paired by `rid`. Messages
//! without a waiting rid (change notices) go to the push callback.

use crate::wire::{self, Frame};
use datalink::{ChannelStatus, Class, Link, OpenError, Priority};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Debug, PartialEq)]
pub enum RpcError {
    /// The link changed transport: open again through it.
    Moved,
    Closed,
    /// The phone answered `error`.
    Phone { code: String, msg: String },
    Open(OpenError),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Moved => f.write_str("the connection to the phone changed"),
            RpcError::Closed => f.write_str("the phone closed the photos channel"),
            RpcError::Phone { msg, .. } => f.write_str(msg),
            RpcError::Open(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RpcError {}

impl From<OpenError> for RpcError {
    fn from(e: OpenError) -> Self {
        RpcError::Open(e)
    }
}

impl RpcError {
    /// An `error` reply from the phone.
    pub fn from_reply(v: &Value) -> RpcError {
        RpcError::Phone {
            code: v["code"].as_str().unwrap_or("failed").to_string(),
            msg: v["msg"].as_str().unwrap_or("the phone reported an error").to_string(),
        }
    }
}

#[derive(Debug)]
pub struct Reply {
    pub msg: Value,
    /// The data frame of a `data: true` reply (a thumbnail).
    pub data: Option<Vec<u8>>,
}

type Waiter = oneshot::Sender<Result<Reply, RpcError>>;
type Pending = Arc<Mutex<HashMap<u64, Waiter>>>;
pub type Push = Arc<dyn Fn(Value) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Request ids, unique in the process (so a log line names one request).
pub fn next_rid() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

pub struct Rpc {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: Pending,
    /// Some(moved) once the channel ended.
    ended: watch::Receiver<Option<bool>>,
    /// The channel rides Bluetooth.
    pub low: bool,
}

impl Rpc {
    pub async fn open(priority: Priority, push: Option<Push>) -> Result<Rpc, OpenError> {
        let ch = Link::global().open_async(crate::SERVICE, priority).await?;
        let low = ch.transport.kind.class() == Class::Low;
        let mut status = ch.status_watch();
        let (mut rd, mut wr) = tokio::io::split(ch);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending: Pending = Arc::default();
        let (end_tx, ended) = watch::channel(None);
        let rt = crate::rt();
        rt.spawn(async move {
            while let Some(b) = rx.recv().await {
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
            // every Rpc handle dropped: closes the channel
            let _ = wr.shutdown().await;
        });
        let p = pending.clone();
        rt.spawn(async move {
            loop {
                let v = match wire::read(&mut rd).await {
                    Ok(Some(Frame::Json(v))) => v,
                    Ok(Some(Frame::Data(_))) => continue,
                    Ok(None) | Err(_) => break,
                };
                let data = if v["data"].as_bool() == Some(true) {
                    match wire::read(&mut rd).await {
                        Ok(Some(Frame::Data(d))) => Some(d),
                        _ => break,
                    }
                } else {
                    None
                };
                let waiter = v["rid"].as_u64().and_then(|rid| lock(&p).remove(&rid));
                match waiter {
                    Some(w) => {
                        let r = if v["t"] == "error" { Err(RpcError::from_reply(&v)) } else { Ok(Reply { msg: v, data }) };
                        let _ = w.send(r);
                    }
                    None => {
                        if let Some(f) = &push {
                            if v.get("rid").is_none() {
                                f(v);
                            }
                        }
                    }
                }
            }
            // the read can end a moment before the status says why
            let _ = tokio::time::timeout(Duration::from_millis(200), status.wait_for(|s| *s != ChannelStatus::Open)).await;
            let moved = *status.borrow() == ChannelStatus::Moved;
            let e = if moved { RpcError::Moved } else { RpcError::Closed };
            for (_, w) in lock(&p).drain() {
                let _ = w.send(Err(e.clone()));
            }
            let _ = end_tx.send(Some(moved));
        });
        Ok(Rpc { tx, pending, ended, low })
    }

    pub fn alive(&self) -> bool {
        self.ended.borrow().is_none() && !self.tx.is_closed()
    }

    /// Resolves when the channel ends: true when it moved.
    pub async fn ended(&self) -> bool {
        let mut e = self.ended.clone();
        let r = e.wait_for(|v| v.is_some()).await.map(|v| v.unwrap_or(false));
        r.unwrap_or(false)
    }

    /// Fire and forget.
    pub fn send(&self, op: Value) {
        let _ = self.tx.send(wire::json(&op));
    }

    /// Sends `op` with a fresh rid and waits for its reply. Dropping the future cancels the
    /// request on the phone (a thumbnail scrolled away).
    pub async fn call(&self, mut op: Value) -> Result<Reply, RpcError> {
        if !self.alive() {
            return Err(self.end_error());
        }
        let rid = next_rid();
        op["rid"] = json!(rid);
        let (w, r) = oneshot::channel();
        lock(&self.pending).insert(rid, w);
        let mut guard = Guard { rid, pending: &self.pending, tx: &self.tx, done: false };
        if self.tx.send(wire::json(&op)).is_err() {
            guard.done = true;
            lock(&self.pending).remove(&rid);
            return Err(RpcError::Closed);
        }
        let out = r.await.unwrap_or_else(|_| Err(self.end_error()));
        guard.done = true;
        out
    }

    fn end_error(&self) -> RpcError {
        if *self.ended.borrow() == Some(true) {
            RpcError::Moved
        } else {
            RpcError::Closed
        }
    }
}

struct Guard<'a> {
    rid: u64,
    pending: &'a Pending,
    tx: &'a mpsc::UnboundedSender<Vec<u8>>,
    done: bool,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if !self.done && lock(self.pending).remove(&self.rid).is_some() {
            let _ = self.tx.send(wire::json(&json!({"op": "cancel", "rid": self.rid})));
        }
    }
}
