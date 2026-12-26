//! The Screen card's window: core's native mirror window (`mirrorwin`, the `mirror-window` crate
//! on its own thread), reached through core's window rules like every other window.
//! The GPUI app draws nothing of it; it only opens and closes it, off the UI thread, and the
//! store's `ui://windows` list says when it is open (the main window's card badge reads that).

use gpui_kit::App;
use tetherly_core::uiwin::{self, MIRROR};

use crate::core::{self, store};

/// Opens the mirror window, or focuses it (the Screen card's press).
pub fn open(cx: &mut App) {
    cx.spawn(async move |_| {
        if let Err(e) = core::call_async(|app, _| uiwin::window_open(app, MIRROR.to_string())).await {
            eprintln!("mirror window: {e}");
        }
    })
    .detach();
}

/// Closes it (as its own close button does: rows it started stop).
pub fn close() {
    core::send(|_| uiwin::close(core::app(), MIRROR));
}

/// Whether it is open now, from the store.
pub fn is_open(cx: &App) -> bool {
    store::get(cx).read(cx).window_open(MIRROR)
}
