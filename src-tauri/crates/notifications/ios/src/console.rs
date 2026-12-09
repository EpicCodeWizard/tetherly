//! Where the notifications' console text goes (`logging::console::NOTIFICATIONS`). `api::run`
//! installs its `Ctx` for the length of the run; with none installed, output is dropped.

use logging::console::{NOTIFICATIONS, Scope, Sink};
use tetherly_windows::Ctx;

/// Installs `ctx` until the returned guard drops.
pub fn install(ctx: Ctx) -> Scope {
    NOTIFICATIONS.route(Sink::Host(ctx))
}

pub fn out(line: &str) {
    NOTIFICATIONS.out(line);
}

pub fn err(line: &str) {
    NOTIFICATIONS.err(line);
}

/// Stderr text that may span lines.
pub fn err_text(text: &str) {
    NOTIFICATIONS.err_text(text);
}

pub fn event(kind: &str, json: &str) {
    NOTIFICATIONS.event(kind, json);
}

pub fn ready(detail: &str) {
    NOTIFICATIONS.ready(detail);
}
