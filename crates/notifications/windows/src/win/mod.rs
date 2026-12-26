//! Windows layer: toasts, overlay cards and their identities. The Bluetooth
//! side is `bluetooth::ancs`, the media flyout `media-windows`.

pub use bluetooth::ancs::{pairing, peripheral, preflight, ADVERTISED_NAME};
pub use bluetooth::com as util;

pub mod overlay;
pub mod registry;
pub mod toast;
pub mod toast_identity;
pub mod toast_stack;

/// Generic toast identity. Never rename: history, settings and preflight are keyed by it.
pub const AUMID: &str = "AncsBridge.Cli";

/// Header name of the generic identity; preflight rewrites it on every launch.
pub const AUMID_DISPLAY_NAME: &str = "Tetherly";
