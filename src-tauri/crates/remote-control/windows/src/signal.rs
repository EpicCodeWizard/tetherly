//! Capture thread to coordinator hand-off: a fixed SPSC ring plus a tokio `Notify`.
//! The producer is the hook callback, so a push never allocates or blocks.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Notify;

use crate::hid::events::InputEvent;

#[derive(Debug, Clone, Copy)]
pub enum CaptureSignal {
    /// A local input event and the moment the hook saw it.
    Input(InputEvent, Instant),
    ToggleCapture,
}

/// 8 s of backlog at a 1000 Hz mouse; it only fills if the loop is stuck.
pub const CAPACITY: usize = 8192;

struct Inner {
    slots: Box<[UnsafeCell<MaybeUninit<CaptureSignal>>]>,
    /// Next slot to read (owned by the consumer).
    head: AtomicUsize,
    /// Next slot to write (owned by the producer).
    tail: AtomicUsize,
    dropped: AtomicU64,
    notify: Notify,
}

// Slots are written only by the single producer before publishing `tail`, and
// read only by the single consumer before publishing `head`.
unsafe impl Sync for Inner {}
unsafe impl Send for Inner {}

/// Producer half. Not `Clone`; `push` takes `&mut self`, so there is one writer.
pub struct SignalTx(Arc<Inner>);
/// Consumer half.
pub struct SignalRx(Arc<Inner>);

pub fn channel() -> (SignalTx, SignalRx) {
    let slots = (0..CAPACITY).map(|_| UnsafeCell::new(MaybeUninit::uninit())).collect();
    let inner = Arc::new(Inner {
        slots,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
        dropped: AtomicU64::new(0),
        notify: Notify::new(),
    });
    (SignalTx(inner.clone()), SignalRx(inner))
}

impl SignalTx {
    /// Returns false (and counts a drop) when the ring is full.
    pub fn push(&mut self, sig: CaptureSignal) -> bool {
        let inner = &*self.0;
        let tail = inner.tail.load(Ordering::Relaxed);
        let head = inner.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= CAPACITY {
            inner.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        unsafe { (*inner.slots[tail % CAPACITY].get()).write(sig) };
        inner.tail.store(tail.wrapping_add(1), Ordering::Release);
        inner.notify.notify_one();
        true
    }
}

impl SignalRx {
    pub fn try_recv(&mut self) -> Option<CaptureSignal> {
        let inner = &*self.0;
        let head = inner.head.load(Ordering::Relaxed);
        let tail = inner.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let sig = unsafe { (*inner.slots[head % CAPACITY].get()).assume_init_read() };
        inner.head.store(head.wrapping_add(1), Ordering::Release);
        Some(sig)
    }

    /// Wait for the next signal. Cancel safe: nothing is taken until it returns.
    pub async fn recv(&mut self) -> CaptureSignal {
        loop {
            if let Some(s) = self.try_recv() {
                return s;
            }
            self.0.notify.notified().await;
        }
    }

    /// Signals lost because the ring was full.
    pub fn dropped(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::events::KeyId;

    fn key(i: u16) -> CaptureSignal {
        CaptureSignal::Input(InputEvent::KeyDown(KeyId::new(i, false)), Instant::now())
    }

    #[test]
    fn fifo_and_wraps() {
        let (mut tx, mut rx) = channel();
        for round in 0..3u16 {
            for i in 0..(CAPACITY as u16 - 1) {
                assert!(tx.push(key(i.wrapping_add(round))));
            }
            for i in 0..(CAPACITY as u16 - 1) {
                match rx.try_recv() {
                    Some(CaptureSignal::Input(InputEvent::KeyDown(k), _)) => {
                        assert_eq!(k.vk, i.wrapping_add(round))
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert!(rx.try_recv().is_none());
        }
    }

    #[test]
    fn full_ring_drops_and_counts() {
        let (mut tx, mut rx) = channel();
        for i in 0..CAPACITY {
            assert!(tx.push(key(i as u16)));
        }
        assert!(!tx.push(key(0)));
        assert_eq!(rx.dropped(), 1);
        assert!(rx.try_recv().is_some());
        assert!(tx.push(key(1)));
    }

    #[test]
    fn recv_wakes_across_threads() {
        let (mut tx, mut rx) = channel();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let producer = std::thread::spawn(move || {
            for i in 0..10_000u16 {
                while !tx.push(key(i)) {
                    std::thread::yield_now();
                }
            }
        });
        rt.block_on(async {
            for i in 0..10_000u16 {
                match rx.recv().await {
                    CaptureSignal::Input(InputEvent::KeyDown(k), _) => assert_eq!(k.vk, i),
                    other => panic!("unexpected {other:?}"),
                }
            }
        });
        producer.join().unwrap();
    }
}
