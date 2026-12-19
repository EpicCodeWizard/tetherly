//! notifications, Windows side: mirror iPhone notifications to Windows over
//! Bluetooth LE (ANCS) as toasts or overlay cards, and run the media flyout
//! (AMS) on the same link. The typed entry points are in [`api`].

pub mod api;
/// Error types and exit codes.
pub use bluetooth::ancs::error;
pub use notifications_ios::cli;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod driver_link;
mod icons;
mod pairing_screen;
#[cfg(windows)]
mod win;
#[cfg(windows)]
/// The app identity Tetherly's notifications and windows use.
pub use win::AUMID;

pub(crate) use notifications_ios::console;
#[cfg(test)]
pub(crate) use notifications_ios::ancs;
pub(crate) use notifications_ios::{app_names, config, engine, model, output, util_time};

use std::sync::OnceLock;

/// Adjusts the tracing level once the config file is loaded.
pub struct LogControl {
    reload: tracing_subscriber::reload::Handle<
        tracing_subscriber::EnvFilter,
        tracing_subscriber::Registry,
    >,
    /// ANCS_BRIDGE_LOG was set: config and flags must not override it.
    env_pinned: bool,
}

impl LogControl {
    /// `env_pinned`: ANCS_BRIDGE_LOG was set.
    pub fn new(
        reload: tracing_subscriber::reload::Handle<
            tracing_subscriber::EnvFilter,
            tracing_subscriber::Registry,
        >,
        env_pinned: bool,
    ) -> Self {
        LogControl { reload, env_pinned }
    }

    /// Update the level from the resolved settings, unless the env var pinned it.
    pub fn apply_level(&self, directive: &str) {
        if self.env_pinned {
            return;
        }
        if let Ok(filter) = tracing_subscriber::EnvFilter::try_new(directive) {
            let _ = self.reload.reload(filter);
        }
    }
}

static LOG_CONTROL: OnceLock<LogControl> = OnceLock::new();

/// Called by the exe; an embedding host owns tracing and leaves it unset.
pub fn set_log_control(log: LogControl) {
    let _ = LOG_CONTROL.set(log);
}

pub(crate) fn log_control() -> Option<&'static LogControl> {
    LOG_CONTROL.get()
}
