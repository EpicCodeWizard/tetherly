//! The screen mirror's console (`logging::console::MIRROR`, or `MUXD` on csmuxd threads) and its
//! hot-path events (`logging::frame`).

use logging::console::{self, Console};

pub use logging::console::capture;
pub use logging::frame::{EVENTS, Ev, EvSrc, hot_event};
pub use logging::hr::short as hr_text;

/// The feature a thread logs for; csmuxd threads enter `Muxd` first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chan {
    Mirror = 0,
    Muxd = 1,
}

fn of(c: Chan) -> &'static Console {
    match c {
        Chan::Mirror => &console::MIRROR,
        Chan::Muxd => &console::MUXD,
    }
}

pub fn enter(c: Chan) {
    of(c).enter();
}

pub fn verbose() -> bool {
    console::mirror().verbose()
}

pub fn quit() -> bool {
    console::mirror().quit()
}

pub fn request_quit() {
    console::mirror().request_quit();
}

pub fn begin(c: Chan, ctx: &tetherly_windows::Ctx, verbose: bool) -> u64 {
    of(c).attach(ctx, verbose)
}

pub fn end(c: Chan) {
    of(c).end();
}

pub fn ready(detail: &str) {
    console::mirror().ready(detail);
}

pub fn event(kind: &str, json: &str) {
    console::mirror().event(kind, json);
}

pub fn write_line(err: bool, prefix: &str, msg: &str) {
    console::mirror().write_line(err, prefix, msg);
}
