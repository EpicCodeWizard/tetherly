//! The binding to tetherly-core: its handle, its commands and its events.
//!
//! - [`app`] and [`host`]: core's handle and the feature host (set once at startup).
//! - [`call`] / [`call_async`]: run a core command off the UI thread and await its result from a
//!   view (`cx.spawn`). Core's commands are plain Rust functions (see RESTRUCTURE.md's table and
//!   `tetherly_core::api` for every argument and result type), so a view calls them directly; no
//!   string names, no JSON.
//! - [`bus`]: core's events, typed, delivered on the UI thread.
//! - [`store`]: the state several windows share (features, gates, cards, open windows, the phone's
//!   name, the data link's status), kept current from the events.
//! - [`types`]: the event payload mirrors.
//!
//! ```ignore
//! // a sync core command (takes &Host)
//! cx.spawn(async move |this, cx| {
//!     let cards = core::call(|_| tetherly_core::uiwin::cards_get()).await?;
//!     this.update(cx, |this, cx| { this.cards = Some(cards); cx.notify() })
//! }).detach();
//! // an async one (takes App and Host)
//! let r = core::call_async(|app, host| tetherly_core::uiwin::cards_set(app, host, "camera".into(), true)).await;
//! ```

pub mod bus;
pub mod store;
pub mod types;

use std::future::Future;
use std::sync::OnceLock;

use futures::channel::oneshot;
use tetherly_core::App;
use tetherly_core::host::Host;

static CORE: OnceLock<App> = OnceLock::new();

/// Once, in main, before the UI loop.
pub fn set_app(app: App) {
    let _ = CORE.set(app);
}

/// Core's handle. Panics before main set it, which no view can see.
pub fn app() -> &'static App {
    CORE.get().expect("core is set before the UI starts")
}

/// The feature host; None only before `app::start` ran.
pub fn host() -> Option<Host> {
    CORE.get().and_then(|a| a.host())
}

fn no_host() -> String {
    "the app is still starting".to_string()
}

/// Runs a synchronous core command on core's blocking pool. Await it from `cx.spawn`.
pub fn call<R: Send + 'static>(f: impl FnOnce(&Host) -> R + Send + 'static) -> impl Future<Output = Result<R, String>> {
    let (tx, rx) = oneshot::channel();
    match host() {
        Some(h) => {
            tetherly_core::rt::spawn_blocking(move || {
                let _ = tx.send(Ok(f(&h)));
            });
        }
        None => {
            let _ = tx.send(Err(no_host()));
        }
    }
    async move { rx.await.unwrap_or_else(|_| Err("the command was dropped".into())) }
}

/// Runs an async core command (most return `Result<_, String>`) on core's runtime.
pub fn call_async<R, F>(f: impl FnOnce(App, Host) -> F + Send + 'static) -> impl Future<Output = Result<R, String>>
where
    F: Future<Output = Result<R, String>> + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    match host() {
        Some(h) => {
            let app = app().clone();
            tetherly_core::rt::spawn(async move {
                let _ = tx.send(f(app, h).await);
            });
        }
        None => {
            let _ = tx.send(Err(no_host()));
        }
    }
    async move { rx.await.unwrap_or_else(|_| Err("the command was dropped".into())) }
}

/// Fire and forget: a command whose result the view does not need (`pair_cancel`, `ui_ready`).
pub fn send(f: impl FnOnce(&Host) + Send + 'static) {
    if let Some(h) = host() {
        tetherly_core::rt::spawn_blocking(move || f(&h));
    }
}
