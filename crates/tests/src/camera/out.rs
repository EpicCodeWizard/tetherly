//! Where the camera's testers and probes print: a line sink set for the calling thread, else
//! stdout/stderr. `println!`, `eprintln!` and `print!` in this module tree go through here.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

type Sink = *const (dyn Fn(&str) + 'static);

thread_local! {
    static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
}

/// One printed text (may hold several lines) to the thread's sink or the console.
pub fn emit(err: bool, text: String) {
    let sink = SINK.with(|s| *s.borrow());
    match sink {
        Some(f) => {
            for line in text.split('\n') {
                unsafe { (*f)(line) };
            }
        }
        None => {
            use std::io::Write;
            if err {
                let _ = writeln!(std::io::stderr(), "{text}");
            } else {
                let _ = writeln!(std::io::stdout(), "{text}");
            }
        }
    }
}

/// `print!`: without a sink the text stays on the current console line.
pub fn emit_part(text: String) {
    let sink = SINK.with(|s| *s.borrow());
    match sink {
        Some(f) => unsafe { (*f)(&text) },
        None => {
            use std::io::Write;
            let _ = write!(std::io::stdout(), "{text}");
        }
    }
}

struct Restore(Option<Sink>);

impl Drop for Restore {
    fn drop(&mut self) {
        SINK.with(|s| *s.borrow_mut() = self.0);
    }
}

/// Runs `f` on this thread with every line it prints handed to `sink`.
pub fn with_sink<R>(sink: &dyn Fn(&str), f: impl FnOnce() -> R) -> R {
    // the sink outlives the call: `Restore` puts the previous one back before returning
    let p: Sink = unsafe { std::mem::transmute::<*const (dyn Fn(&str) + '_), Sink>(sink) };
    let prev = SINK.with(|s| s.borrow_mut().replace(p));
    let _restore = Restore(prev);
    f()
}

/// Runs `f` on a new thread and returns its exit code and everything it printed.
pub fn capture(f: impl FnOnce() -> i32 + Send + 'static) -> Result<(i32, String), String> {
    let buf = Arc::new(Mutex::new(String::new()));
    let b2 = buf.clone();
    let code = std::thread::Builder::new()
        .name("cf-capture".into())
        .spawn(move || {
            with_sink(
                &|l: &str| {
                    let mut b = b2.lock().unwrap_or_else(|e| e.into_inner());
                    b.push_str(l);
                    b.push('\n');
                },
                f,
            )
        })
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|_| "panicked".to_string())?;
    let out = std::mem::take(&mut *buf.lock().unwrap_or_else(|e| e.into_inner()));
    Ok((code, out))
}
