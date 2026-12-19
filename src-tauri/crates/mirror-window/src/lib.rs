//! The mirror and remote control window: no title bar, just the phone's outline (from
//! [`outline`]) with a small side bar of four buttons (remote control, audio,
//! Windows shortcuts on the iPhone, close). The picture is the screen mirror's own
//! presenter drawing into this window ([`screen_mirror_windows::presenter::EmbedHost`]): a
//! child window's flip-model swap chain under the window's topmost DirectComposition chrome (or
//! a composition swap chain in that tree), so the video takes no extra copy and no webview.

pub mod outline;
#[cfg(windows)]
pub mod window;

#[cfg(windows)]
pub use window::{Events, Handle, Options, Remote, Route, open};
