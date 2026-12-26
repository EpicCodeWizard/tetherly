//! A bounded multi-producer, multi-consumer ring that never blocks a producer (Dmitry Vyukov's
//! bounded queue). A full ring rejects the push.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[repr(align(64))]
struct Padded<T>(T);

struct Cell<T> {
    seq: AtomicUsize,
    val: UnsafeCell<MaybeUninit<T>>,
}

pub struct Ring<T> {
    cells: Box<[Cell<T>]>,
    mask: usize,
    head: Padded<AtomicUsize>,
    tail: Padded<AtomicUsize>,
    dropped: Padded<AtomicU64>,
}

// a cell is only touched by the thread that won its sequence number
unsafe impl<T: Send> Send for Ring<T> {}
unsafe impl<T: Send> Sync for Ring<T> {}

impl<T> Ring<T> {
    /// `capacity` is rounded up to a power of two (at least 2).
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(2).next_power_of_two();
        let cells = (0..cap)
            .map(|i| Cell {
                seq: AtomicUsize::new(i),
                val: UnsafeCell::new(MaybeUninit::uninit()),
            })
            .collect();
        Ring {
            cells,
            mask: cap - 1,
            head: Padded(AtomicUsize::new(0)),
            tail: Padded(AtomicUsize::new(0)),
            dropped: Padded(AtomicU64::new(0)),
        }
    }

    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    /// Adds `v`, or hands it back when the ring is full. Never blocks, never allocates.
    pub fn try_push(&self, v: T) -> Result<(), T> {
        let mut pos = self.tail.0.load(Ordering::Relaxed);
        loop {
            let cell = &self.cells[pos & self.mask];
            let seq = cell.seq.load(Ordering::Acquire);
            let dif = seq as isize - pos as isize;
            if dif == 0 {
                match self.tail.0.compare_exchange_weak(
                    pos,
                    pos + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        unsafe { (*cell.val.get()).write(v) };
                        cell.seq.store(pos + 1, Ordering::Release);
                        return Ok(());
                    }
                    Err(p) => pos = p,
                }
            } else if dif < 0 {
                return Err(v);
            } else {
                pos = self.tail.0.load(Ordering::Relaxed);
            }
        }
    }

    /// Adds `v`, or drops and counts it when full. False when it was dropped.
    pub fn push_or_count(&self, v: T) -> bool {
        match self.try_push(v) {
            Ok(()) => true,
            Err(v) => {
                self.dropped.0.fetch_add(1, Ordering::Relaxed);
                drop(v);
                false
            }
        }
    }

    pub fn pop(&self) -> Option<T> {
        let mut pos = self.head.0.load(Ordering::Relaxed);
        loop {
            let cell = &self.cells[pos & self.mask];
            let seq = cell.seq.load(Ordering::Acquire);
            let dif = seq as isize - (pos + 1) as isize;
            if dif == 0 {
                match self.head.0.compare_exchange_weak(
                    pos,
                    pos + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        let v = unsafe { (*cell.val.get()).assume_init_read() };
                        cell.seq.store(pos + self.mask + 1, Ordering::Release);
                        return Some(v);
                    }
                    Err(p) => pos = p,
                }
            } else if dif < 0 {
                return None;
            } else {
                pos = self.head.0.load(Ordering::Relaxed);
            }
        }
    }

    /// Items waiting, approximately (exact when nobody pushes or pops at the same time).
    pub fn len(&self) -> usize {
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Relaxed);
        t.saturating_sub(h).min(self.capacity())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pushes dropped by [`Ring::push_or_count`] since the ring was made.
    pub fn dropped(&self) -> u64 {
        self.dropped.0.load(Ordering::Relaxed)
    }
}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        while self.pop().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn fifo_full_and_drop_count() {
        let r = Ring::new(3);
        assert_eq!(r.capacity(), 4);
        for i in 0..4 {
            assert!(r.try_push(i).is_ok());
        }
        assert_eq!(r.try_push(9), Err(9));
        assert!(!r.push_or_count(9));
        assert_eq!(r.dropped(), 1);
        assert_eq!(r.len(), 4);
        assert_eq!(
            (0..4).map(|_| r.pop().unwrap()).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert_eq!(r.pop(), None);
        for i in 10..14 {
            r.try_push(i).unwrap();
        }
        assert_eq!(r.pop(), Some(10));
        r.try_push(14).unwrap();
        assert_eq!(
            std::iter::from_fn(|| r.pop()).collect::<Vec<_>>(),
            vec![11, 12, 13, 14]
        );
    }

    #[test]
    fn drops_what_is_left() {
        let item = Arc::new(());
        {
            let r = Ring::new(8);
            r.try_push(item.clone()).unwrap();
            r.try_push(item.clone()).unwrap();
            assert_eq!(Arc::strong_count(&item), 3);
        }
        assert_eq!(Arc::strong_count(&item), 1);
    }

    #[test]
    fn many_producers_one_consumer_lose_nothing_but_counted_drops() {
        let r = Arc::new(Ring::<(usize, usize)>::new(256));
        let producers: Vec<_> = (0..4)
            .map(|p| {
                let r = r.clone();
                std::thread::spawn(move || {
                    for i in 0..20_000 {
                        r.push_or_count((p, i));
                    }
                })
            })
            .collect();
        let mut got = 0u64;
        let mut last = [None::<usize>; 4];
        let mut done = false;
        while !done {
            done = producers.iter().all(|p| p.is_finished());
            while let Some((p, i)) = r.pop() {
                assert!(last[p].is_none_or(|l| i > l), "per-producer order holds");
                last[p] = Some(i);
                got += 1;
            }
        }
        for p in producers {
            p.join().unwrap();
        }
        while r.pop().is_some() {
            got += 1;
        }
        assert_eq!(got + r.dropped(), 80_000);
    }
}
