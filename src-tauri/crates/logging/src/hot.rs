//! Hot-path event log: one SPSC ring per producing thread, filled without formatting, allocation
//! or syscalls (a QPC read and a ring push) and drained by the telemetry thread. `E` is the
//! feature's event code enum.

use crate::spsc::SpscRing;
use tetherly_windows::qpc::qpc;

#[derive(Clone, Copy, Debug)]
pub struct HotEvent<E: Copy> {
    pub qpc: u64,
    pub code: E,
    /// The ring (producing thread) it came from.
    pub src: u16,
    pub a: u32,
    pub b: u64,
}

pub type EventRing<E> = SpscRing<HotEvent<E>, 1024>;

/// `S` rings, one per producing thread; index them with the feature's source enum.
pub struct HotEvents<E: Copy, const S: usize> {
    rings: [EventRing<E>; S],
}

impl<E: Copy, const S: usize> HotEvents<E, S> {
    pub const fn new() -> Self {
        HotEvents {
            rings: [const { EventRing::new() }; S],
        }
    }

    /// Records an event from source `src`; a full ring drops it. Only one thread may push to a
    /// given `src`.
    #[inline]
    pub fn push(&self, src: usize, code: E, a: u32, b: u64) {
        let _ = self.rings[src].push(HotEvent {
            qpc: qpc(),
            code,
            src: src as u16,
            a,
            b,
        });
    }

    /// The rings, for the one draining thread.
    pub fn iter(&self) -> std::slice::Iter<'_, EventRing<E>> {
        self.rings.iter()
    }
}

impl<E: Copy, const S: usize> Default for HotEvents<E, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a, E: Copy, const S: usize> IntoIterator for &'a HotEvents<E, S> {
    type Item = &'a EventRing<E>;
    type IntoIter = std::slice::Iter<'a, EventRing<E>>;
    fn into_iter(self) -> Self::IntoIter {
        self.rings.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Ev {
        A,
        B,
    }

    #[test]
    fn per_source_rings() {
        static EV: HotEvents<Ev, 2> = HotEvents::new();
        EV.push(1, Ev::B, 7, 9);
        EV.push(0, Ev::A, 1, 2);
        let got: Vec<_> = EV
            .iter()
            .flat_map(|r| std::iter::from_fn(|| r.pop()))
            .map(|e| (e.src, e.code, e.a, e.b))
            .collect();
        assert_eq!(got, vec![(0, Ev::A, 1, 2), (1, Ev::B, 7, 9)]);
    }
}
