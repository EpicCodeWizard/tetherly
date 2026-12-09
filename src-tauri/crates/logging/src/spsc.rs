//! Fixed-capacity SPSC ring that drops on overflow. Each side caches the other's index on its
//! own cache line; the consumer can park on the head index (WaitOnAddress, same process only).

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::Win32::System::Threading::{WaitOnAddress, WakeByAddressSingle};

#[repr(C, align(64))]
struct ProducerSide {
    head: AtomicU32,
    tail_cache: UnsafeCell<u32>,
}

#[repr(C, align(64))]
struct ConsumerSide {
    tail: AtomicU32,
    head_cache: UnsafeCell<u32>,
}

#[repr(C, align(64))]
struct Slots<T, const N: usize>(UnsafeCell<[MaybeUninit<T>; N]>);

#[repr(C)]
pub struct SpscRing<T: Copy, const N: usize> {
    p: ProducerSide,
    c: ConsumerSide,
    slots: Slots<T, N>,
}

// The ring hands T values between exactly one producer thread and one consumer thread.
unsafe impl<T: Copy + Send, const N: usize> Sync for SpscRing<T, N> {}
unsafe impl<T: Copy + Send, const N: usize> Send for SpscRing<T, N> {}

impl<T: Copy, const N: usize> SpscRing<T, N> {
    const MASK: u32 = {
        assert!(N.is_power_of_two(), "capacity must be a power of two");
        (N - 1) as u32
    };

    pub const fn new() -> Self {
        SpscRing {
            p: ProducerSide {
                head: AtomicU32::new(0),
                tail_cache: UnsafeCell::new(0),
            },
            c: ConsumerSide {
                tail: AtomicU32::new(0),
                head_cache: UnsafeCell::new(0),
            },
            slots: Slots(UnsafeCell::new([const { MaybeUninit::uninit() }; N])),
        }
    }

    /// On the heap without building it on the stack first (large rings).
    pub fn boxed() -> Box<Self> {
        let mut b = Box::<Self>::new_uninit();
        let p = b.as_mut_ptr();
        unsafe {
            std::ptr::addr_of_mut!((*p).p).write(ProducerSide {
                head: AtomicU32::new(0),
                tail_cache: UnsafeCell::new(0),
            });
            std::ptr::addr_of_mut!((*p).c).write(ConsumerSide {
                tail: AtomicU32::new(0),
                head_cache: UnsafeCell::new(0),
            });
            // slots stay uninitialized: every read is preceded by a write.
            b.assume_init()
        }
    }

    /// False (and `v` dropped) when the ring is full. Producer thread only.
    #[inline]
    pub fn push(&self, v: T) -> bool {
        let h = self.p.head.load(Ordering::Relaxed);
        unsafe {
            let tc = &mut *self.p.tail_cache.get();
            if h.wrapping_sub(*tc) > Self::MASK {
                *tc = self.c.tail.load(Ordering::Acquire);
                if h.wrapping_sub(*tc) > Self::MASK {
                    return false;
                }
            }
            (*self.slots.0.get())[(h & Self::MASK) as usize].write(v);
        }
        self.p.head.store(h.wrapping_add(1), Ordering::Release);
        true
    }

    /// Consumer thread only.
    #[inline]
    pub fn pop(&self) -> Option<T> {
        let t = self.c.tail.load(Ordering::Relaxed);
        unsafe {
            let hc = &mut *self.c.head_cache.get();
            if t == *hc {
                *hc = self.p.head.load(Ordering::Acquire);
                if t == *hc {
                    return None;
                }
            }
            let v = (*self.slots.0.get())[(t & Self::MASK) as usize].assume_init();
            self.c.tail.store(t.wrapping_add(1), Ordering::Release);
            Some(v)
        }
    }

    pub fn pop_spin(&self, stop: &AtomicBool) -> Option<T> {
        loop {
            if let Some(v) = self.pop() {
                return Some(v);
            }
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            std::hint::spin_loop();
        }
    }

    /// A short spin, then park on the head index in 10 ms slices until an item or `stop`.
    pub fn pop_blocking(&self, stop: &AtomicBool) -> Option<T> {
        for _ in 0..2000 {
            if let Some(v) = self.pop() {
                return Some(v);
            }
            std::hint::spin_loop();
        }
        loop {
            if let Some(v) = self.pop() {
                return Some(v);
            }
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let seen = unsafe { *self.c.head_cache.get() };
            unsafe {
                let _ = WaitOnAddress(
                    self.p.head.as_ptr() as *const _,
                    &seen as *const u32 as *const _,
                    4,
                    Some(10),
                );
            }
        }
    }

    /// Wakes a consumer parked in [`SpscRing::pop_blocking`] or [`SpscRing::wait_briefly`].
    #[inline]
    pub fn notify(&self) {
        unsafe { WakeByAddressSingle(self.p.head.as_ptr() as *const _) };
    }

    /// Parks up to `ms` while the ring is empty.
    pub fn wait_briefly(&self, ms: u32) {
        let seen = self.p.head.load(Ordering::Acquire);
        if seen != self.c.tail.load(Ordering::Relaxed) {
            return;
        }
        unsafe {
            let _ = WaitOnAddress(
                self.p.head.as_ptr() as *const _,
                &seen as *const u32 as *const _,
                4,
                Some(ms),
            );
        }
    }

    #[inline]
    pub fn empty_approx(&self) -> bool {
        self.p.head.load(Ordering::Acquire) == self.c.tail.load(Ordering::Acquire)
    }
}

impl<T: Copy, const N: usize> Default for SpscRing<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_and_overflow() {
        let r = SpscRing::<u64, 4>::new();
        assert!(r.pop().is_none());
        for i in 0..4 {
            assert!(r.push(i));
        }
        assert!(!r.push(99));
        for i in 0..4 {
            assert_eq!(r.pop(), Some(i));
        }
        assert!(r.empty_approx());
        for i in 0..1000u64 {
            assert!(r.push(i));
            assert_eq!(r.pop(), Some(i));
        }
    }

    #[test]
    fn cross_thread() {
        let r = std::sync::Arc::new(SpscRing::<u64, 64>::new());
        let p = r.clone();
        let t = std::thread::spawn(move || {
            let mut i = 0;
            while i < 100_000 {
                if p.push(i) {
                    i += 1;
                    p.notify();
                }
            }
        });
        let mut want = 0;
        while want < 100_000 {
            if let Some(v) = r.pop() {
                assert_eq!(v, want);
                want += 1;
            } else {
                r.wait_briefly(1);
            }
        }
        t.join().unwrap();
    }

    #[test]
    fn boxed_and_blocking_pop() {
        let r: std::sync::Arc<SpscRing<u64, 4096>> = std::sync::Arc::from(SpscRing::boxed());
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (p, s) = (r.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            for i in 0..10_000u64 {
                while !p.push(i) {
                    std::hint::spin_loop();
                }
                p.notify();
            }
            s.store(true, Ordering::Relaxed);
        });
        for want in 0..10_000u64 {
            assert_eq!(r.pop_blocking(&AtomicBool::new(false)), Some(want));
        }
        t.join().unwrap();
        assert_eq!(r.pop_blocking(&stop), None);
    }
}
