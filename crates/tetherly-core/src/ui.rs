//! The seam between the app logic and a UI shell (the GPUI app, `crates/tetherly-gpui`).
//!
//! A shell implements [`Shell`]: an [`EventSink`] (every event core sends, by name, with a JSON
//! payload; the names the views listen to), [`WindowIntents`] (open, show, hide, close
//! a window by its label, `crate::uiwin::MAIN` and the rest) and a UI thread. Core holds it in an
//! [`App`], a cheap clonable handle that also carries the feature [`Host`] once it exists.
//! Commands are plain Rust functions in each module (`crate::features::photos::photos_list` and
//! so on) returning serde types; a shell maps its own commands onto them by the same names.

use std::sync::{Arc, OnceLock};

use serde::Serialize;

use crate::host::Host;

/// Where core's events go. `payload` is JSON text (`null` for none).
pub trait EventSink: Send + Sync + 'static {
    fn emit_json(&self, event: &str, payload: String);
}

/// What core asks of the windows, by label. The shell owns the real windows: the GPUI
/// app builds its own views per label. Native windows core draws
/// itself (`crate::mirrorwin`) never come through here.
pub trait WindowIntents: Send + Sync + 'static {
    /// A window with this label exists (shown or hidden).
    fn exists(&self, label: &str) -> bool;
    fn is_visible(&self, label: &str) -> bool;
    /// Creates the window hidden; it shows once its first frame is ready, if
    /// `crate::uiwin::may_show` allows. UI thread.
    fn build(&self, label: &str) -> Result<(), String>;
    /// Rendering on, restore, show and focus. UI thread.
    fn show(&self, label: &str);
    /// Hides a kept window (Phone, Photos) and stops its rendering; the window stays built.
    fn hide(&self, label: &str);
    /// Rendering on or off for a window that stays as it is (prebuilt, held or minimized).
    fn set_rendering(&self, label: &str, on: bool);
    /// The window is hidden for good: rendering off, and its page frozen a little later.
    fn hide_rendering(&self, label: &str);
    /// A close as if the user closed it (window events follow).
    fn close(&self, label: &str);
    /// Gone at once, without a close request.
    fn destroy(&self, label: &str);
    /// The window's HWND, for dialogs owned by it.
    fn hwnd(&self, label: &str) -> Option<isize>;
}

/// A UI shell: events, windows and its UI thread.
pub trait Shell: EventSink + WindowIntents {
    /// Runs `f` on the UI thread.
    fn run_on_main(&self, f: Box<dyn FnOnce() + Send + 'static>) -> Result<(), String>;
    /// Ends the UI loop and the process with `code`.
    fn exit(&self, code: i32);
}

struct Inner {
    shell: Arc<dyn Shell>,
    host: OnceLock<Host>,
}

/// Core's handle on the running app: the shell plus the feature host.
#[derive(Clone)]
pub struct App(Arc<Inner>);

impl App {
    pub fn new(shell: Arc<dyn Shell>) -> Self {
        App(Arc::new(Inner { shell, host: OnceLock::new() }))
    }

    /// Sends one event to every window.
    pub fn emit<S: Serialize>(&self, event: &str, payload: S) -> Result<(), String> {
        let text = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        self.0.shell.emit_json(event, text);
        Ok(())
    }

    /// Set once, by [`crate::app::start`].
    pub fn set_host(&self, host: Host) {
        let _ = self.0.host.set(host);
    }

    /// None before the host is built (the shell's setup is still running).
    pub fn host(&self) -> Option<Host> {
        self.0.host.get().cloned()
    }

    pub fn run_on_main_thread(&self, f: impl FnOnce() + Send + 'static) -> Result<(), String> {
        self.0.shell.run_on_main(Box::new(f))
    }

    pub fn exit(&self, code: i32) {
        self.0.shell.exit(code);
    }

    pub fn windows(&self) -> &dyn WindowIntents {
        &*self.0.shell
    }

    pub fn shell(&self) -> &Arc<dyn Shell> {
        &self.0.shell
    }
}
