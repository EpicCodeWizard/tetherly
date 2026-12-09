//! Camera: self test, bench, guided phone test, the shared-memory and DirectShow probes, the
//! contention test and the loopback fake phone.

macro_rules! println {
    () => { $crate::camera::out::emit(false, String::new()) };
    ($($a:tt)*) => { $crate::camera::out::emit(false, format!($($a)*)) };
}
macro_rules! eprintln {
    ($($a:tt)*) => { $crate::camera::out::emit(true, format!($($a)*)) };
}
macro_rules! print {
    ($($a:tt)*) => { $crate::camera::out::emit_part(format!($($a)*)) };
}

use windows_mic as windows;

pub mod api;
pub mod bench;
pub mod fake;
pub mod out;
pub mod phone_test;
pub mod selftest;
pub mod tools;

/// The camera talks only through the data link, and this process has its own: bring the cable
/// transport up, as the app's onboarding does, unless a transport is up already (the loopback
/// fake phone in the host-only tests). Call from a plain thread.
pub fn link_up() -> Result<(), String> {
    let link = datalink::Link::global();
    if link.active().is_some() {
        return Ok(());
    }
    link.runtime().block_on(datalink::setup::connect_wired()).map(|_| ())
}
