//! Runs Impactor's futures on their own thread.
//!
//! Impactor's code unwraps in many places (an unexpected reply from Apple is a panic) and some of
//! its futures are not `Send`. Every call therefore runs on a fresh thread with its own
//! single-thread runtime; a panic comes back as an error text instead of taking the app down. The
//! caller's task only awaits a channel, so it stays `Send` and cancellable.

use std::future::Future;

pub fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    let m = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
    format!("Apple or the phone sent a reply the library did not expect (internal error: {m})")
}

pub async fn isolated<T, F, Fut>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T>,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("sideload".into())
        .stack_size(16 << 20)
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| format!("cannot start a runtime: {e}"))?;
                Ok::<T, String>(rt.block_on(f()))
            }));
            let _ = tx.send(match r {
                Ok(v) => v,
                Err(p) => Err(panic_text(p)),
            });
        })
        .map_err(|e| format!("cannot start a thread: {e}"))?;
    rx.await.map_err(|_| "the worker thread ended without a result".to_string())?
}

/// A blocking call (one that starts its own runtime, like the Apple login) on a thread of its own,
/// with a panic as an error text.
pub async fn blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("sideload".into())
        .stack_size(16 << 20)
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = tx.send(r.unwrap_or_else(|p| Err(panic_text(p))));
        })
        .map_err(|e| format!("cannot start a thread: {e}"))?;
    rx.await.map_err(|_| "the worker thread ended without a result".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_the_value() {
        assert_eq!(isolated(|| async { 7 }).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_panic_becomes_an_error_text() {
        let e = isolated(|| async { if true { panic!("Response missing") } else { 1 } }).await.unwrap_err();
        assert!(e.contains("internal error: Response missing"), "{e}");
    }

    #[tokio::test]
    async fn non_send_futures_are_fine() {
        let r = isolated(|| async {
            let rc = std::rc::Rc::new(5);
            tokio::task::yield_now().await;
            *rc
        })
        .await
        .unwrap();
        assert_eq!(r, 5);
    }
}
