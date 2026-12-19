//! Tauri commands and the event for the data link (`datalink` crate, contract in
//! `app\docs\datalink.md`). The onboarding UI is the owner's; these are what it calls.
//!
//! Commands: `datalink_connect {transport: "wired" | "bluetooth"}` and `datalink_status`, both
//! returning `datalink::Status`, and `datalink_probe` (the manual probe: every wifi method and
//! every speed again). Event: `datalink://batch` (`{events: [datalink::Event], status?}`, see
//! [`Batch`]), at most about 30 a second.
//! What the link decides (reach, transports up and down, failures, probe steps) is also logged to
//! `connectivity.log` next to the watcher's lines.
//!
//! The link starts at launch ([`datalink::setup::auto_start`]): no setup call is needed once
//! something is saved. Every connectivity trigger is a hint, and each hint runs only its own
//! workflow (cable, Bluetooth or Wi-Fi; see `datalink::link`).

use crate::linkprofiles::{probe_opts, RunGuard};
use datalink::{Event, Hint, Link, Status};
use linkprobe::watch::Trigger;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::broadcast::error::RecvError;

/// Supplies the probe options (with the Bluetooth connector) and the profile job lock, forwards
/// every link event to the UI, and starts the link. Call once from the app's setup.
pub fn start(app: &AppHandle) {
    datalink::setup::set_hooks(datalink::setup::Hooks {
        probe_opts: Arc::new(probe_opts),
        // quiet: the probe's end must not re-trigger the connectivity watcher into a loop
        job_lock: Arc::new(|| RunGuard::begin_quiet().ok().map(|(g, t)| (Box::new(g) as Box<dyn Send>, t))),
        coord_free: Arc::new(crate::connectivity::coord_free),
    });
    // `tetherly.exe --tool` children (the files tester's mount, scheduled steps) use this link
    datalink::share::serve(true);
    let mut rx = Link::global().events();
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut out = Outbox::default();
        let mut last_flush = tokio::time::Instant::now() - FLUSH_EVERY;
        'outer: loop {
            match rx.recv().await {
                Ok(e) => out.push(on_event(e)),
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
            // what comes in until the next flush is due goes in the same batch; an event after a
            // quiet spell goes out at once
            let due = last_flush + FLUSH_EVERY;
            loop {
                match tokio::time::timeout_at(due, rx.recv()).await {
                    Ok(Ok(e)) => out.push(on_event(e)),
                    Ok(Err(RecvError::Lagged(_))) => {
                        // events were lost: the status sent with the batch is still whole
                        out.status = true;
                    }
                    Ok(Err(RecvError::Closed)) => {
                        out.flush(&h);
                        break 'outer;
                    }
                    Err(_) => break,
                }
            }
            out.flush(&h);
            last_flush = tokio::time::Instant::now();
        }
    });
    // no probe until pairflow has looked: it releases the hold once setup is complete, or early
    // once a setup run has its Bluetooth bond
    datalink::setup::hold_probe(true);
    // nothing comes up before setup completes (the cable alone in wired mode, Bluetooth and Wi-Fi
    // once a setup run has its bond); pairflow keeps this in step from here on
    Link::global().allow(crate::pairflow::stored_link_kinds());
    datalink::setup::auto_start();
}

/// The UI gets the link's events in batches, at most this often (about 30 a second): every
/// event went to the page as its own script evaluation on the main thread, and a burst of them
/// (a probe's steps, a speed test) held up window moves, input and the page itself.
const FLUSH_EVERY: std::time::Duration = std::time::Duration::from_millis(33);

/// `datalink://batch`: the events since the last batch, in order, and the status after them when
/// any of them can change it (the page then needs no `datalink_status` round trip of its own).
#[derive(Clone, serde::Serialize)]
struct Batch<'a> {
    events: &'a [Event],
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<Status>,
}

#[derive(Default)]
struct Outbox {
    events: Vec<Event>,
    /// A batch event can change the status (a probe's linkprobe steps never do).
    status: bool,
}

impl Outbox {
    fn push(&mut self, e: Event) {
        if !matches!(&e, Event::Probe { progress: datalink::ProbeProgress::Linkprobe { .. } }) {
            self.status = true;
        }
        self.events.push(e);
    }

    fn flush(&mut self, h: &AppHandle) {
        if self.events.is_empty() && !self.status {
            return;
        }
        let status = std::mem::take(&mut self.status).then(|| Link::global().status());
        let _ = h.emit("datalink://batch", Batch { events: &self.events, status });
        self.events.clear();
    }
}

/// Everything but the UI's copy runs for each event as it comes.
fn on_event(e: Event) -> Event {
    // the watcher's facts count the link's own transports, and its hard prompt follows whether
    // anything reaches the phone. A retry that fails as the one before is no news, and is not
    // logged again.
    let repeat = repeated(&e);
    let news = !repeat
        && (matches!(&e, Event::Reach { .. } | Event::Up { .. } | Event::Down { .. } | Event::Failed { .. })
            || matches!(&e, Event::Workflow { info } if !info.running));
    if news {
        crate::connectivity::trigger(Trigger::DataLink);
    }
    if !repeat {
        log(&e);
    }
    crate::pairflow::on_datalink(&e);
    crate::assistive::on_datalink(&e);
    e
}

/// The connectivity watcher's OS events, passed on so the link switches without polling.
pub fn hint(t: &Trigger) {
    let Some(l) = Link::get() else { return };
    let h = match t {
        Trigger::Usb => Hint::Usb,
        Trigger::PhoneApp => Hint::PhoneApp,
        Trigger::Bluetooth => Hint::Bluetooth,
        Trigger::Network => Hint::Network,
        Trigger::JobEnded => Hint::Saved,
        // launch has its own start; the link's own news must not come back to it
        Trigger::AppOpened | Trigger::DataLink => return,
    };
    l.hint(h);
}

/// Clean shutdown: `bye` on every up transport.
pub fn shutdown() {
    if let Some(l) = Link::get() {
        l.shutdown("app exit");
    }
}

#[tauri::command]
pub async fn datalink_connect(transport: String) -> Result<Status, String> {
    match transport.as_str() {
        "wired" => datalink::setup::connect_wired().await,
        "bluetooth" => datalink::setup::connect_bluetooth().await,
        other => Err(format!("unknown transport \"{other}\": use wired or bluetooth")),
    }
}

#[tauri::command]
pub fn datalink_status() -> Status {
    Link::global().status()
}

/// The manual probe. Progress arrives as `probe` events; the status says it is running.
#[tauri::command]
pub fn datalink_probe() -> Result<Status, String> {
    datalink::setup::start_background_probe()?;
    Ok(Link::global().status())
}

/// How often the log gets a summary of the background retries it did not log one by one.
const RETRY_SUMMARY: std::time::Duration = std::time::Duration::from_secs(600);

#[derive(Default)]
struct Repeats {
    /// The last failure per transport, and the last retry result per workflow.
    last: std::collections::HashMap<String, String>,
    /// Per workflow: retries since the last summary, and how many were not logged.
    tries: std::collections::HashMap<String, (u64, u64)>,
    since: Option<std::time::Instant>,
}

/// A failure, or the end of a background retry, that says what the one before said: not logged
/// and no news. Every [`RETRY_SUMMARY`] the log gets one line with the counts.
fn repeated(e: &Event) -> bool {
    use std::sync::Mutex;
    static R: Mutex<Option<Repeats>> = Mutex::new(None);
    let mut g = R.lock().unwrap_or_else(|e| e.into_inner());
    let r = g.get_or_insert_with(Repeats::default);
    let (key, msg, retry) = match e {
        Event::Failed { transport, message } => (format!("failed:{transport}"), message.clone(), false),
        Event::Workflow { info } if info.retry && !info.running => (format!("retry:{:?}", info.workflow), info.last.clone().unwrap_or_default(), true),
        // a link up or down: the next failure is news again
        Event::Up { transport, .. } | Event::Down { transport, .. } => {
            r.last.remove(&format!("failed:{transport}"));
            return false;
        }
        _ => return false,
    };
    let same = r.last.get(&key) == Some(&msg);
    r.last.insert(key.clone(), msg.clone());
    if retry {
        let t = r.tries.entry(key).or_default();
        t.0 += 1;
        t.1 += u64::from(same);
        let since = *r.since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() >= RETRY_SUMMARY {
            let counts: Vec<serde_json::Value> = r.tries.iter().map(|(k, (n, q))| serde_json::json!({ "retry": k, "tries": n, "not_logged": q })).collect();
            crate::connectivity::log_line(serde_json::json!({ "datalink_retry_summary": counts, "minutes": RETRY_SUMMARY.as_secs() / 60 }));
            r.tries.clear();
            r.since = Some(std::time::Instant::now());
        }
    }
    same
}

/// The link's decisions in `connectivity.log`: every push, removal and switch of a link (`links`,
/// with what changed), each probe step, the probe's phases, and each method's result and engine line.
fn log(e: &Event) {
    use datalink::ProbeProgress as P;
    use linkprobe::Progress as L;
    let keep = match e {
        Event::Probe { progress: P::Linkprobe { progress } } => matches!(progress, L::Phase { .. } | L::Transport { .. } | L::Finished { .. } | L::Method { .. } | L::Log { .. } | L::Works { .. } | L::Usable { .. }),
        Event::Probe { .. } => true,
        // `links`: every watcher decision on a change to the list of links
        Event::Active { .. } | Event::Up { .. } | Event::Down { .. } | Event::Failed { .. } | Event::Reach { .. } | Event::Speed { .. } | Event::PhoneNet { .. } | Event::Pairing { .. } | Event::Links { .. } => true,
        // a workflow's end, with how it ended
        Event::Workflow { info } => !info.running,
        _ => false,
    };
    if keep {
        crate::connectivity::log_line(serde_json::json!({ "datalink": e }));
    }
}
