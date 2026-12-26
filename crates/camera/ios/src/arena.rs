//! The received-stream arena: a mirrored ring (`tetherly_windows::arena`) plus the producer and
//! consumer positions.

use std::sync::atomic::AtomicU64;

#[repr(align(64))]
pub struct Padded(pub AtomicU64);

pub struct Arena {
    ring: tetherly_windows::arena::Arena,
    /// Producer (recv) position: bytes [0, write) have been received.
    pub write: Padded,
    /// Consumer (decode) position: bytes [0, release) may be overwritten.
    pub release: Padded,
}

impl Arena {
    pub fn new(cap: usize) -> Result<(Arena, String), String> {
        let (ring, info) = tetherly_windows::arena::Arena::new(cap)?;
        Ok((
            Arena {
                ring,
                write: Padded(AtomicU64::new(0)),
                release: Padded(AtomicU64::new(0)),
            },
            info,
        ))
    }

    #[inline]
    pub fn at(&self, pos: u64) -> *mut u8 {
        self.ring.at(pos)
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.ring.capacity()
    }
}
