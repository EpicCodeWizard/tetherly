//! tetherly-core's shell in GPUI: core's events, window intents and UI-thread calls arrive here
//! from any thread and run on GPUI's UI thread through one channel, drained by a foreground task.
//! Window work itself is in `crate::windows`.

use std::cell::RefCell;
use std::sync::Arc;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui_kit::{App, AsyncApp};
use tetherly_core::ui::{EventSink, Shell, WindowIntents};

use crate::core::bus;
use crate::windows;

type Decoded = Vec<(u64, Box<dyn std::any::Any + Send>)>;

pub enum Msg {
    Run(Box<dyn FnOnce() + Send + 'static>),
    /// One core event, already parsed for its subscribers.
    Event(Decoded),
    Quit,
}

pub struct GpuiShell {
    tx: UnboundedSender<Msg>,
}

thread_local! {
    /// The UI thread's app while a queued message runs (no GPUI borrow is held then, so core's
    /// calls can reach GPUI at once); None everywhere else.
    static CX: RefCell<Option<AsyncApp>> = const { RefCell::new(None) };
}

static TX: std::sync::OnceLock<UnboundedSender<Msg>> = std::sync::OnceLock::new();

impl GpuiShell {
    pub fn new() -> (Arc<Self>, UnboundedReceiver<Msg>) {
        let (tx, rx) = unbounded();
        let _ = TX.set(tx.clone());
        (Arc::new(GpuiShell { tx }), rx)
    }
}

/// Runs `f` with the app now when inside a queued message on the UI thread, else queues it there.
/// Inside a GPUI callback (a close request, a render) it always queues: the app is borrowed then.
pub fn on_ui(f: impl FnOnce(&AsyncApp) + Send + 'static) {
    let now = CX.with(|c| c.borrow().clone());
    match now {
        Some(cx) => f(&cx),
        None => {
            if let Some(tx) = TX.get() {
                let _ = tx.unbounded_send(Msg::Run(Box::new(move || {
                    if let Some(cx) = CX.with(|c| c.borrow().clone()) {
                        f(&cx);
                    }
                })));
            }
        }
    }
}

/// The app for a synchronous call core makes on the UI thread (`WindowIntents::build`).
pub fn current() -> Option<AsyncApp> {
    CX.with(|c| c.borrow().clone())
}

/// Runs `f` as a UI-thread message would: core's calls inside it reach GPUI at once.
pub fn with_ui(cx: &AsyncApp, f: impl FnOnce()) {
    let prev = CX.with(|c| c.borrow_mut().replace(cx.clone()));
    f();
    CX.with(|c| *c.borrow_mut() = prev);
}

/// The UI thread's side of the channel. Each wake drains everything queued, so a burst of events
/// costs one wake.
pub fn drain(mut rx: UnboundedReceiver<Msg>, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(first) = rx.next().await {
            let mut next = Some(first);
            while let Some(m) = next.take() {
                match m {
                    Msg::Run(f) => with_ui(cx, f),
                    Msg::Event(items) => cx.update(|cx| bus::deliver(items, cx)),
                    Msg::Quit => {
                        cx.update(|cx| cx.quit());
                        return;
                    }
                }
                next = rx.try_recv().ok();
            }
        }
    })
    .detach();
}

impl EventSink for GpuiShell {
    fn emit_json(&self, event: &str, payload: String) {
        let items = bus::decode(event, &payload);
        if !items.is_empty() {
            let _ = self.tx.unbounded_send(Msg::Event(items));
        }
    }
}

impl WindowIntents for GpuiShell {
    fn exists(&self, label: &str) -> bool {
        windows::exists(label)
    }

    fn is_visible(&self, label: &str) -> bool {
        windows::is_visible(label)
    }

    fn build(&self, label: &str) -> Result<(), String> {
        windows::build(label)
    }

    fn show(&self, label: &str) {
        windows::show(label)
    }

    fn hide(&self, label: &str) {
        windows::hide(label)
    }

    // GPUI parks a hidden or minimized window's frames itself: nothing to switch off
    fn set_rendering(&self, _label: &str, _on: bool) {}

    fn hide_rendering(&self, _label: &str) {}

    fn close(&self, label: &str) {
        windows::close(label)
    }

    fn destroy(&self, label: &str) {
        windows::destroy(label)
    }

    fn hwnd(&self, label: &str) -> Option<isize> {
        windows::hwnd(label)
    }
}

impl Shell for GpuiShell {
    fn run_on_main(&self, f: Box<dyn FnOnce() + Send + 'static>) -> Result<(), String> {
        self.tx.unbounded_send(Msg::Run(f)).map_err(|e| e.to_string())
    }

    fn exit(&self, _code: i32) {
        let _ = self.tx.unbounded_send(Msg::Quit);
    }
}
