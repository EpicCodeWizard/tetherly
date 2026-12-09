//! Decode surface ownership per picture index, `gen << 2 | state`: a decoder must not decode
//! into a surface the consumer (the camera's mapper, the mirror's presenter) still maps.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

pub const SURF_FREE: u32 = 0;
pub const SURF_QUEUED: u32 = 1;
pub const SURF_MAPPING: u32 = 2;
pub const SURF_GEN_MASK: u32 = u32::MAX >> 2;

/// Most decode surfaces tracked (picture indices are 7 bits in DXVA; hardware decoders use fewer).
pub const MAX_SURFACES: usize = 64;

/// How long the decode side yields before it sleeps: a map plus copy holds a surface well
/// under this, and a 100-200 us sleep really lasts 0.5-1.2 ms on Windows.
const YIELD_FOR: Duration = Duration::from_millis(2);

/// Per-feature tuning of the decode side's wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceGuard {
    /// Sleep per retry once 256 spins and 2 ms of yields did not free a surface being mapped.
    pub wait_sleep: Duration,
    /// Generations skip 0 (the mirror's pictures use 0 for "unguarded").
    pub nonzero_gen: bool,
}

/// What the decode side reports while taking a surface back.
pub trait SurfaceEvents {
    /// A queued picture was taken back (`generation` is its generation).
    fn taken_back(&self, generation: u32);
    /// The consumer is mapping the surface: the decode side waits (once per reclaim).
    fn waiting(&self);
}

pub struct Surfaces {
    words: [AtomicU32; MAX_SURFACES],
    /// The consumer loop is running (a surface it holds will be released).
    pub consumer_alive: AtomicBool,
}

impl Default for Surfaces {
    fn default() -> Self {
        Surfaces {
            words: [const { AtomicU32::new(SURF_FREE) }; MAX_SURFACES],
            consumer_alive: AtomicBool::new(false),
        }
    }
}

impl Surfaces {
    /// The owner word of decode surface `idx`; None out of range.
    #[inline]
    pub fn get(&self, idx: i32) -> Option<&AtomicU32> {
        self.words.get(usize::try_from(idx).ok()?)
    }

    /// Before the decoder decodes into `s`: takes back a queued picture, waits for one being mapped.
    #[inline]
    pub fn reclaim<E: SurfaceEvents + ?Sized>(&self, s: &AtomicU32, g: &SurfaceGuard, ev: &E) {
        let v = s.load(Ordering::Acquire);
        if v & 3 != SURF_FREE {
            self.reclaim_slow(s, g, ev);
        }
    }

    #[cold]
    fn reclaim_slow<E: SurfaceEvents + ?Sized>(&self, s: &AtomicU32, g: &SurfaceGuard, ev: &E) {
        let mut spins = 0u32;
        let mut since: Option<std::time::Instant> = None;
        loop {
            let v = s.load(Ordering::Acquire);
            match v & 3 {
                SURF_FREE => return,
                SURF_QUEUED => {
                    if s.compare_exchange(
                        v,
                        (v & !3) | SURF_FREE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                    {
                        ev.taken_back(v >> 2);
                        return;
                    }
                }
                _ => {
                    if !self.consumer_alive.load(Ordering::Acquire) {
                        return; // the consumer is gone and will not touch the surface again
                    }
                    if spins == 0 {
                        ev.waiting();
                    }
                    spins += 1;
                    if spins < 256 {
                        std::hint::spin_loop();
                    } else if since.get_or_insert_with(std::time::Instant::now).elapsed() < YIELD_FOR {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(g.wait_sleep);
                    }
                }
            }
        }
    }

    /// After a successful decode into `s`: the picture is queued under a new generation,
    /// returned for the consumer's claim.
    #[inline]
    pub fn mark_queued(s: &AtomicU32, g: &SurfaceGuard) -> u32 {
        let mut generation = (s.load(Ordering::Relaxed) >> 2).wrapping_add(1) & SURF_GEN_MASK;
        if g.nonzero_gen {
            generation = generation.max(1);
        }
        s.store(generation << 2 | SURF_QUEUED, Ordering::Release);
        generation
    }
}
