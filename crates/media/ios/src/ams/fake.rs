//! In-memory scripted `AmsTransport` for tests.

use super::client::{AmsChar, AmsTransport, Characteristics, GattError, WriteMode};
use super::model::ConnParams;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Enable(AmsChar),
    Write(AmsChar, Vec<u8>, WriteMode),
    Read(AmsChar),
    LowLatency(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Enable(AmsChar),
    Write(AmsChar),
    Read(AmsChar),
}

type Hook = Box<dyn Fn() + Send + Sync>;
type WriteHook = Box<dyn Fn(AmsChar, &[u8]) + Send + Sync>;

pub struct FakeTransport {
    pub chars: Characteristics,
    pub mtu: u16,
    pub ops: Mutex<Vec<Op>>,
    /// Scripted failures: the next op of a matching kind fails with the error.
    pub fail: Mutex<VecDeque<(OpKind, GattError)>>,
    /// Full values served by Entity Attribute reads, keyed by (entity, attr).
    pub values: Mutex<HashMap<(u8, u8), Vec<u8>>>,
    selected: Mutex<Option<(u8, u8)>>,
    /// Runs inside `read`, before the value is returned (to race notifications).
    pub on_read: Mutex<Option<Hook>>,
    /// Runs after a successful write (to simulate the phone reacting).
    pub on_write: Mutex<Option<WriteHook>>,
    pub conn: Mutex<Option<ConnParams>>,
}

impl FakeTransport {
    pub fn new(chars: Characteristics) -> Self {
        FakeTransport {
            chars,
            mtu: 23,
            ops: Mutex::new(Vec::new()),
            fail: Mutex::new(VecDeque::new()),
            values: Mutex::new(HashMap::new()),
            selected: Mutex::new(None),
            on_read: Mutex::new(None),
            on_write: Mutex::new(None),
            conn: Mutex::new(Some(ConnParams {
                interval_ms: 60.0,
                latency: 0,
                timeout_ms: 4000,
            })),
        }
    }

    pub fn with_mtu(mut self, mtu: u16) -> Self {
        self.mtu = mtu;
        self
    }

    pub fn fail_next(&self, kind: OpKind, e: GattError) {
        self.fail.lock().unwrap().push_back((kind, e));
    }

    pub fn ops(&self) -> Vec<Op> {
        self.ops.lock().unwrap().clone()
    }

    pub fn clear_ops(&self) {
        self.ops.lock().unwrap().clear();
    }

    fn take_failure(&self, kind: OpKind) -> Option<GattError> {
        let mut f = self.fail.lock().unwrap();
        let i = f.iter().position(|(k, _)| *k == kind)?;
        f.remove(i).map(|(_, e)| e)
    }
}

impl AmsTransport for FakeTransport {
    fn characteristics(&self) -> Characteristics {
        self.chars
    }

    fn enable_notifications(&self, ch: AmsChar) -> Result<(), GattError> {
        self.ops.lock().unwrap().push(Op::Enable(ch));
        match self.take_failure(OpKind::Enable(ch)) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn write(&self, ch: AmsChar, data: &[u8], mode: WriteMode) -> Result<Instant, GattError> {
        self.ops
            .lock()
            .unwrap()
            .push(Op::Write(ch, data.to_vec(), mode));
        if let Some(e) = self.take_failure(OpKind::Write(ch)) {
            return Err(e);
        }
        if ch == AmsChar::EntityAttribute && data.len() == 2 {
            *self.selected.lock().unwrap() = Some((data[0], data[1]));
        }
        let submitted = Instant::now();
        if let Some(h) = self.on_write.lock().unwrap().as_ref() {
            h(ch, data);
        }
        Ok(submitted)
    }

    fn read(&self, ch: AmsChar) -> Result<Vec<u8>, GattError> {
        self.ops.lock().unwrap().push(Op::Read(ch));
        if let Some(h) = self.on_read.lock().unwrap().as_ref() {
            h();
        }
        if let Some(e) = self.take_failure(OpKind::Read(ch)) {
            return Err(e);
        }
        let sel = *self.selected.lock().unwrap();
        Ok(sel
            .and_then(|k| self.values.lock().unwrap().get(&k).cloned())
            .unwrap_or_default())
    }

    fn set_low_latency(&self, on: bool) -> Result<Option<ConnParams>, GattError> {
        self.ops.lock().unwrap().push(Op::LowLatency(on));
        let c = ConnParams {
            interval_ms: if on { 15.0 } else { 60.0 },
            latency: 0,
            timeout_ms: 4000,
        };
        *self.conn.lock().unwrap() = Some(c);
        Ok(Some(c))
    }

    fn connection_parameters(&self) -> Option<ConnParams> {
        *self.conn.lock().unwrap()
    }

    fn mtu(&self) -> u16 {
        self.mtu
    }
}
