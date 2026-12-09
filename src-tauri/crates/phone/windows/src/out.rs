//! Where backend lines go (`logging::console::PHONE`): the api run's `Ctx` while one is active,
//! else stdout.

use logging::console::{PHONE, Scope, Sink};
use tetherly_windows::Ctx;

#[cfg_attr(not(all(windows, feature = "builtin")), allow(dead_code))]
pub(crate) fn line(s: &str) {
    PHONE.out(s);
}

#[cfg_attr(not(all(windows, feature = "builtin")), allow(dead_code))]
pub(crate) fn line_after_blank(s: &str) {
    line("");
    line(s);
}

/// Dropped when no run is active.
#[cfg_attr(not(all(windows, feature = "builtin")), allow(dead_code))]
pub(crate) fn event(kind: &str, json: &str) {
    PHONE.event(kind, json);
}

/// Routes [`line`] to `ctx` until dropped.
pub(crate) type SinkGuard = Scope;

pub(crate) fn set(ctx: Ctx) -> SinkGuard {
    PHONE.route(Sink::Host(ctx))
}
