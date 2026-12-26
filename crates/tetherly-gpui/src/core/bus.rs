//! Core's events to the views. Core emits `(name, json)` from any thread; a subscription names an
//! event and the type to read it as. The JSON is parsed on the emitting thread (never the UI
//! thread), and only for events someone listens to; the UI thread then runs each handler with
//! the typed value. Handlers update entities and `cx.notify()`; GPUI draws once per frame however
//! many events came in, so there is no extra coalescing here.
//!
//! ```ignore
//! let sub = bus::on_entity(&cx.entity(), "ui://cards", |this: &mut Main, cards: Cards, cx| {
//!     this.cards = Some(cards);
//!     cx.notify();
//! });
//! self.subs.push(sub); // dropped with the view: the subscription ends
//! ```

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use gpui_kit::{App, Context, Entity};
use serde::de::DeserializeOwned;

type Value = Box<dyn Any + Send>;
type Decoder = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
type Handler = Rc<RefCell<dyn FnMut(Value, &mut App)>>;

static NEXT: AtomicU64 = AtomicU64::new(1);

fn decoders() -> &'static RwLock<HashMap<String, Vec<(u64, Decoder)>>> {
    static D: OnceLock<RwLock<HashMap<String, Vec<(u64, Decoder)>>>> = OnceLock::new();
    D.get_or_init(Default::default)
}

thread_local! {
    // UI thread only: subscriptions are made and dropped there
    static HANDLERS: RefCell<HashMap<u64, Handler>> = RefCell::new(HashMap::new());
}

/// A live subscription; dropping it ends it. Made and dropped on the UI thread.
#[must_use = "the subscription ends when this is dropped"]
pub struct Sub {
    id: u64,
    event: String,
}

impl Drop for Sub {
    fn drop(&mut self) {
        if let Ok(mut d) = decoders().write()
            && let Some(v) = d.get_mut(&self.event)
        {
            v.retain(|(id, _)| *id != self.id);
            if v.is_empty() {
                d.remove(&self.event);
            }
        }
        let _ = HANDLERS.try_with(|h| h.borrow_mut().remove(&self.id));
    }
}

fn add(event: &str, decode: Decoder, handler: Handler) -> Sub {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    HANDLERS.with(|h| h.borrow_mut().insert(id, handler));
    decoders().write().unwrap_or_else(|e| e.into_inner()).entry(event.to_string()).or_default().push((id, decode));
    Sub { id, event: event.to_string() }
}

/// Runs `f` with each `event`, read as `T`. A payload that does not parse as `T` is logged and
/// skipped.
pub fn on<T: DeserializeOwned + Send + 'static>(event: &str, f: impl FnMut(T, &mut App) + 'static) -> Sub {
    let name = event.to_string();
    let decode: Decoder = Arc::new(move |json: &str| match serde_json::from_str::<T>(json) {
        Ok(v) => Some(Box::new(v) as Value),
        Err(e) => {
            eprintln!("event {name}: {e}");
            None
        }
    });
    let f = RefCell::new(f);
    let handler: Handler = Rc::new(RefCell::new(move |v: Value, cx: &mut App| {
        if let Ok(v) = v.downcast::<T>() {
            (f.borrow_mut())(*v, cx);
        }
    }));
    add(event, decode, handler)
}

/// Runs `f` with each `event`'s JSON text, for payloads read only in part or passed on.
pub fn on_raw(event: &str, f: impl FnMut(Arc<str>, &mut App) + 'static) -> Sub {
    let decode: Decoder = Arc::new(|json: &str| Some(Box::new(Arc::<str>::from(json)) as Value));
    let f = RefCell::new(f);
    let handler: Handler = Rc::new(RefCell::new(move |v: Value, cx: &mut App| {
        if let Ok(v) = v.downcast::<Arc<str>>() {
            (f.borrow_mut())(*v, cx);
        }
    }));
    add(event, decode, handler)
}

/// [`on`] for a view: the handler gets the view, and stops once the view is gone.
pub fn on_entity<V: 'static, T: DeserializeOwned + Send + 'static>(
    entity: &Entity<V>,
    event: &str,
    f: impl Fn(&mut V, T, &mut Context<V>) + 'static,
) -> Sub {
    let weak = entity.downgrade();
    on(event, move |v: T, cx: &mut App| {
        let _ = weak.update(cx, |view, cx| f(view, v, cx));
    })
}

/// An event that carries nothing the view reads (`ui://hidden`, `photos://window-shown`).
pub fn on_signal<V: 'static>(entity: &Entity<V>, event: &str, f: impl Fn(&mut V, &mut Context<V>) + 'static) -> Sub {
    let weak = entity.downgrade();
    on_raw(event, move |_, cx: &mut App| {
        let _ = weak.update(cx, |view, cx| f(view, cx));
    })
}

/// From the shell, on the emitting thread: the event parsed once per subscriber. Empty when
/// nobody listens.
pub(crate) fn decode(event: &str, json: &str) -> Vec<(u64, Value)> {
    let d = decoders().read().unwrap_or_else(|e| e.into_inner());
    let Some(list) = d.get(event) else { return Vec::new() };
    list.iter().filter_map(|(id, dec)| dec(json).map(|v| (*id, v))).collect()
}

/// From the shell, on the UI thread: runs the handlers. A handler gone meanwhile is skipped.
pub(crate) fn deliver(items: Vec<(u64, Value)>, cx: &mut App) {
    for (id, v) in items {
        // cloned out first: a handler may subscribe or drop subscriptions
        let h = HANDLERS.with(|h| h.borrow().get(&id).cloned());
        if let Some(h) = h {
            (h.borrow_mut())(v, cx);
        }
    }
}
