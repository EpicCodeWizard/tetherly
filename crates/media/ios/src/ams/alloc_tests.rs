//! Allocation accounting for the notification hot path.
//! Counts allocations on the current thread only, so parallel tests don't interfere.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    if ENABLED.try_with(|e| e.get()).unwrap_or(false) {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: forwards to the system allocator; only adds a thread-local counter.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations performed by `f` on this thread.
pub fn count_allocs(f: impl FnOnce()) -> u64 {
    COUNT.with(|c| c.set(0));
    ENABLED.with(|e| e.set(true));
    f();
    ENABLED.with(|e| e.set(false));
    COUNT.with(|c| c.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ams::client::{AmsChar, AmsHub, Characteristics, HubConfig};
    use crate::ams::fake::FakeTransport;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn counter_works() {
        assert!(count_allocs(|| drop(std::hint::black_box(vec![1u8; 64]))) >= 1);
        assert_eq!(count_allocs(|| {}), 0);
    }

    #[test]
    fn unchanged_notifications_allocate_nothing() {
        let hub = AmsHub::new_manual(HubConfig::default());
        let epoch = hub.begin_connection();
        hub.attach(
            Arc::new(FakeTransport::new(Characteristics::all())),
            None,
            epoch,
        )
        .unwrap();
        // Subscribers present, as in production.
        let _deltas = hub.subscribe_deltas();
        hub.add_waker(|| {});
        let pdus: Vec<(AmsChar, Vec<u8>)> = vec![
            (AmsChar::EntityUpdate, b"\x02\x02\x00Same Title".to_vec()),
            (AmsChar::EntityUpdate, b"\x02\x00\x00Same Artist".to_vec()),
            (AmsChar::EntityUpdate, b"\x00\x01\x000,0.0,12.5".to_vec()),
            (AmsChar::EntityUpdate, b"\x00\x02\x000.5".to_vec()),
            (AmsChar::EntityUpdate, b"\x01\x02\x001".to_vec()),
            (AmsChar::EntityUpdate, b"\x02\x03\x00245.0".to_vec()),
            (AmsChar::RemoteCommand, vec![0, 1, 2, 3]),
        ];
        // Warm up: first sighting publishes (and allocates).
        for (ch, p) in &pdus {
            hub.on_notify(*ch, p, Instant::now());
        }
        for (ch, p) in &pdus {
            let t = Instant::now();
            let n = count_allocs(|| hub.on_notify(*ch, p, t));
            assert_eq!(n, 0, "{ch:?} {p:?} allocated {n} times");
        }
    }

    #[test]
    fn changed_string_reuses_buffer_in_model() {
        use crate::ams::model::MediaState;
        use crate::ams::parser::parse_entity_update;
        let mut st = MediaState::default();
        let t = Instant::now();
        st.apply(
            &parse_entity_update(b"\x02\x02\x00A longer title here").unwrap(),
            t,
        );
        let n = count_allocs(|| {
            st.apply(&parse_entity_update(b"\x02\x02\x00Shorter").unwrap(), t);
        });
        assert_eq!(n, 0);
    }
}
