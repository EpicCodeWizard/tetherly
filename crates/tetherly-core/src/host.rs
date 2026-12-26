//! Runs features in this process, one thread each. Knows nothing about the UI: events go to a `Sink`.
//! Every method may block, so call them from worker threads only.

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;
use tetherly_windows::{Controller, Ctx, Stream as FeatureStream};

use crate::feature::{ActionKind, CommandCall, Feature, Kind, Spec, Variant};
use crate::latency::{self, LatencyLog};
use crate::pipe::{self, Key, Msg, Pipe};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    Stopped,
    Starting,
    Running,
    Stopping,
    /// `run` returned on its own.
    Exited {
        code: i32,
        /// From the feature's exit notes, when it returned before `ready`.
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Crashed {
        message: String,
    },
    /// Stop timed out. The thread is left alone; the row turns Stopped if it returns later.
    NotStopped,
}

impl State {
    fn live(&self) -> bool {
        matches!(
            self,
            State::Starting | State::Running | State::Stopping | State::NotStopped
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub stream: Stream,
    pub line: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// Row id.
    pub id: String,
    pub feature: String,
    #[serde(flatten)]
    pub state: State,
    /// The latest `ready` detail or event JSON.
    pub last_line: Option<String>,
    /// Kept for error messages and tests; the window does not show it.
    #[serde(skip)]
    pub log: Vec<LogLine>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ActionResult {
    /// Commands: what was sent.
    pub sent: Option<String>,
    pub code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// `id` is the row id.
    State { id: String, state: State },
    Log {
        id: String,
        stream: Stream,
        line: String,
    },
    /// `ctx.event(kind, json)`; latency events go to the latency log only.
    Feature {
        id: String,
        kind: String,
        json: String,
    },
    /// Process total of messages dropped because the ring was full.
    Dropped { total: u64 },
    /// Everything but states of one drain interval, in order. At most 10 a second.
    Batch(Vec<Event>),
}

impl Event {
    pub fn flatten(self) -> Vec<Event> {
        match self {
            Event::Batch(v) => v.into_iter().flat_map(Event::flatten).collect(),
            e => vec![e],
        }
    }
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Options {
    pub log_lines: usize,
    pub require_timeout: Duration,
    pub action_timeout: Duration,
    /// Elevated `--tool` steps relaunch this exe. Off by default so tests never prompt.
    pub elevate: bool,
    /// None: latency events are not written.
    pub latency_log: Option<PathBuf>,
    pub realtime: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            log_lines: 200,
            require_timeout: Duration::from_secs(15),
            action_timeout: Duration::from_secs(60),
            elevate: false,
            latency_log: None,
            realtime: true,
        }
    }
}

struct Run {
    generation: u64,
    controller: Controller,
    commands: Sender<CommandCall>,
    thread: Option<JoinHandle<()>>,
    stop_requested: bool,
}

#[derive(Default)]
struct Slot {
    generation: u64,
    state: Option<State>,
    /// Row of the current or last run.
    row: Option<String>,
    run: Option<Run>,
    /// Thread of a run that ended on its own; joined by the next start or stop.
    ended: Option<JoinHandle<()>>,
    log: VecDeque<LogLine>,
    last_line: Option<String>,
    /// Lines the current run's sink dropped, and how many of them the row was told about.
    dropped: Arc<AtomicU64>,
    dropped_seen: u64,
}

impl Slot {
    fn state(&self) -> State {
        self.state.clone().unwrap_or(State::Stopped)
    }
}

struct Entry {
    feature: Arc<dyn Feature>,
    spec: Spec,
}

struct Inner {
    entries: Vec<Entry>,
    rows: HashMap<&'static str, usize>,
    opts: Options,
    sink: Sink,
    slots: Mutex<HashMap<&'static str, Slot>>,
    changed: Condvar,
    next_generation: AtomicU64,
    pipe: Arc<Pipe>,
    /// Lock order: pump, then slots.
    pump: Mutex<Pump>,
    /// Features whose Set up or Uninstall step runs now; the cards leave them alone.
    tools: Mutex<std::collections::HashSet<&'static str>>,
}

struct Pump {
    pending: Vec<Event>,
    /// `pending` holds a feature event, which goes out without waiting for the interval.
    prompt: bool,
    last_emit: Instant,
    latency: Option<LatencyLog>,
    dropped_reported: u64,
}

#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub id: String,
    pub feature: String,
    pub label: String,
    pub group: String,
    pub kind: Kind,
    pub note: String,
    pub available: bool,
    /// Why the feature cannot run on this Windows (the API it needs is missing), if so.
    pub unavailable: Option<String>,
    /// The data link gate (`featuregate`): what the feature needs and whether it is up now.
    /// Changes arrive as `features://gate`.
    pub link: crate::featuregate::Gate,
    /// Actions show on the feature's first row only; commands on every row.
    pub actions: Vec<crate::feature::ActionSpec>,
    pub commands: Vec<crate::feature::CommandSpec>,
    pub status: Status,
}

fn panic_message(p: &(dyn Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

impl Host {
    /// Panics on a broken table (duplicate ids, unknown or chained `requires`): it is code, not input.
    pub fn new(features: Vec<Arc<dyn Feature>>, opts: Options, sink: Sink) -> Self {
        let entries: Vec<Entry> = features
            .into_iter()
            .map(|f| Entry {
                spec: f.spec(),
                feature: f,
            })
            .collect();
        let mut rows = HashMap::new();
        let mut ids = std::collections::HashSet::new();
        for (i, e) in entries.iter().enumerate() {
            assert!(ids.insert(e.spec.id), "duplicate feature id {}", e.spec.id);
            for r in e.spec.rows() {
                assert!(rows.insert(r.id, i).is_none(), "duplicate row id {}", r.id);
            }
        }
        for e in &entries {
            for dep in &e.spec.requires {
                let ok = entries.iter().any(|d| {
                    d.spec.id == *dep && d.spec.kind == Kind::Toggle && d.spec.requires.is_empty()
                });
                assert!(
                    ok && dep != &e.spec.id,
                    "{} requires {dep}, which must be a toggle without requires",
                    e.spec.id
                );
            }
        }
        let slots = entries
            .iter()
            .map(|e| (e.spec.id, Slot::default()))
            .collect();
        let latency = opts.latency_log.clone().map(LatencyLog::new);
        let pipe = Arc::new(Pipe::default());
        let host = Host {
            inner: Arc::new(Inner {
                entries,
                rows,
                opts,
                sink,
                slots: Mutex::new(slots),
                changed: Condvar::new(),
                next_generation: AtomicU64::new(1),
                pipe: pipe.clone(),
                pump: Mutex::new(Pump {
                    pending: Vec::new(),
                    prompt: false,
                    last_emit: Instant::now(),
                    latency,
                    dropped_reported: 0,
                }),
                tools: Mutex::default(),
            }),
        };
        let weak = Arc::downgrade(&host.inner);
        pipe::spawn_drain(&pipe, "host-log", move || match weak.upgrade() {
            Some(inner) => Some(Host { inner }.pump(false)),
            None => None,
        });
        host
    }

    pub fn dropped_total(&self) -> u64 {
        self.inner.pipe.dropped()
    }

    pub fn flush(&self) {
        self.pump(true);
    }

    /// Sends a batch when the interval is up, on `force`, when a state changed, or for a feature
    /// event once the last batch is [`pipe::EVENT_GAP`] old. Returns how long the drain may sleep.
    fn pump(&self, force: bool) -> Duration {
        let mut guard = self.inner.pump.lock().unwrap_or_else(|e| e.into_inner());
        let p = &mut *guard;
        let mut msgs = Vec::new();
        while let Some(m) = self.inner.pipe.pop() {
            msgs.push(m);
        }
        let mut states: Vec<(String, State)> = Vec::new();
        let max = self.inner.opts.log_lines;
        let now_ms = latency::now_ms();
        {
            let mut slots = self.slots();
            for m in msgs {
                let Key { id, generation } = m.key();
                let Some(s) = slots.get_mut(id).filter(|s| s.generation == generation) else {
                    continue;
                };
                let row = s.row.clone().unwrap_or_default();
                match m {
                    Msg::Log { stream, line, .. } => {
                        let stream = match stream {
                            FeatureStream::Out => Stream::Stdout,
                            FeatureStream::Err => Stream::Stderr,
                        };
                        push_log(s, max, stream, line.clone());
                        p.pending.push(Event::Log {
                            id: row,
                            stream,
                            line,
                        });
                    }
                    Msg::Ready { detail, .. } => {
                        let text = if detail.is_empty() {
                            "ready".to_string()
                        } else {
                            format!("ready {detail}")
                        };
                        push_log(s, max, Stream::Stdout, text.clone());
                        s.last_line = Some(text.clone());
                        p.pending.push(Event::Log {
                            id: row.clone(),
                            stream: Stream::Stdout,
                            line: text,
                        });
                        if s.state() == State::Starting {
                            s.state = Some(State::Running);
                            states.push((row, State::Running));
                        }
                    }
                    Msg::Event { text, split, .. } => {
                        let (kind, json) = text.split_at(split);
                        if kind == logging::latency::KIND {
                            if let Some(log) = p.latency.as_mut() {
                                log.write(&latency::log_line(now_ms, id, &row, json));
                            }
                        } else {
                            s.last_line = Some(json.to_string());
                            p.prompt = true;
                            p.pending.push(Event::Feature {
                                id: row,
                                kind: kind.to_string(),
                                json: json.to_string(),
                            });
                        }
                    }
                }
            }
            for s in slots.values_mut() {
                let d = s.dropped.load(Ordering::Relaxed);
                if d > s.dropped_seen {
                    let line = format!(
                        "{} log line(s) dropped: the log ring was full",
                        d - s.dropped_seen
                    );
                    s.dropped_seen = d;
                    push_log(s, max, Stream::Stderr, line.clone());
                    p.pending.push(Event::Log {
                        id: s.row.clone().unwrap_or_default(),
                        stream: Stream::Stderr,
                        line,
                    });
                }
            }
        }
        let total = self.inner.pipe.dropped();
        if total != p.dropped_reported {
            p.dropped_reported = total;
            p.pending.push(Event::Dropped { total });
        }
        if let Some(log) = p.latency.as_mut() {
            log.flush();
        }
        let since = p.last_emit.elapsed();
        let due = force
            || !states.is_empty()
            || since >= pipe::INTERVAL
            || (p.prompt && since >= pipe::EVENT_GAP);
        let mut nap = pipe::INTERVAL;
        if due && !p.pending.is_empty() {
            p.last_emit = Instant::now();
            p.prompt = false;
            self.emit(Event::Batch(std::mem::take(&mut p.pending)));
        } else if p.prompt {
            nap = pipe::EVENT_GAP.saturating_sub(since);
        }
        // before waiters wake, so a dependent started on this ready is listed after it
        let changed = !states.is_empty();
        for (row, st) in states {
            self.emit_state(&row, st);
        }
        if changed {
            self.inner.changed.notify_all();
        }
        nap
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<&'static str, Slot>> {
        self.inner.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn entry_by_row(&self, row: &str) -> Result<&Entry, String> {
        self.inner
            .rows
            .get(row)
            .map(|&i| &self.inner.entries[i])
            .ok_or_else(|| format!("unknown feature: {row}"))
    }

    fn entry_by_id(&self, id: &str) -> Result<&Entry, String> {
        self.inner
            .entries
            .iter()
            .find(|e| e.spec.id == id)
            .ok_or_else(|| format!("unknown feature: {id}"))
    }

    pub fn feature(&self, id: &str) -> Option<Arc<dyn Feature>> {
        self.entry_by_id(id).ok().map(|e| e.feature.clone())
    }

    fn row_label(spec: &Spec, row: &str) -> String {
        spec.rows()
            .into_iter()
            .find(|v| v.id == row)
            .map(|v| v.label.to_string())
            .unwrap_or_else(|| row.to_string())
    }

    fn emit(&self, ev: Event) {
        (self.inner.sink)(ev)
    }

    fn emit_state(&self, row: &str, state: State) {
        self.emit(Event::State {
            id: row.to_string(),
            state,
        });
    }

    /// Built in, and every API this row needs exists on this Windows.
    fn usable(e: &Entry, row: &str) -> Result<(), String> {
        if !e.feature.available() {
            return Err(i18n::t("errors.host.notInBuild").into());
        }
        match crate::compat::unavailable_reason(e.spec.id, row) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    /// Built in and usable on this Windows; false for an unknown row.
    pub fn usable_row(&self, row: &str) -> bool {
        self.entry_by_row(row).is_ok_and(|e| Self::usable(e, row).is_ok())
    }

    /// A Set up or Uninstall step of this feature is running.
    pub fn tool_busy(&self, feature: &str) -> bool {
        self.inner.tools.lock().unwrap_or_else(|e| e.into_inner()).contains(feature)
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut out = Vec::new();
        for e in self.inner.entries.iter().filter(|e| !e.spec.hidden) {
            let gate = crate::featuregate::check(e.spec.id);
            for (i, v) in e.spec.rows().into_iter().enumerate() {
                if e.spec.hidden_rows.contains(&v.id) {
                    continue;
                }
                out.push(Row {
                    id: v.id.to_string(),
                    feature: e.spec.id.to_string(),
                    label: v.label.to_string(),
                    group: e.spec.group.to_string(),
                    kind: e.spec.kind,
                    // the fallback this Windows gets, then the row's own note
                    note: match crate::compat::row_notice(v.id) {
                        Some(n) => format!("{n} {}", v.note).trim_end().to_string(),
                        None => v.note.to_string(),
                    },
                    // what this build and this Windows allow, which never changes while the app
                    // runs; the link gate changes all the time and travels on its own (`link`,
                    // then `features://gate`), so a list fetched once never holds a stale "not
                    // connected"
                    available: Self::usable(e, v.id).is_ok(),
                    unavailable: crate::compat::unavailable_reason(e.spec.id, v.id),
                    link: gate.clone(),
                    actions: if i == 0 {
                        e.spec.actions.clone()
                    } else {
                        Vec::new()
                    },
                    commands: e.spec.commands.clone(),
                    status: self.status(v.id).expect("listed row"),
                });
            }
        }
        out
    }

    /// Whether this row (not just its feature: `live` lists feature ids) runs or is starting.
    pub fn row_live(&self, row: &str) -> bool {
        let Ok(e) = self.entry_by_row(row) else { return false };
        let slots = self.slots();
        let s = &slots[e.spec.id];
        s.row.as_deref() == Some(row) && (s.run.is_some() || s.state().live())
    }

    /// Status of a row. Rows of a feature whose other variant runs show Stopped.
    pub fn status(&self, row: &str) -> Result<Status, String> {
        let e = self.entry_by_row(row)?;
        let slots = self.slots();
        let s = &slots[e.spec.id];
        let mine = s.row.as_deref() == Some(row);
        Ok(Status {
            id: row.to_string(),
            feature: e.spec.id.to_string(),
            state: if mine { s.state() } else { State::Stopped },
            last_line: if mine { s.last_line.clone() } else { None },
            log: if mine {
                s.log.iter().cloned().collect()
            } else {
                Vec::new()
            },
        })
    }

    /// Returns once the feature's thread runs; Running follows with its `ready`. Starting the row
    /// that already runs (and was not asked to stop) is a no-op that returns its status.
    pub fn start(&self, row: &str) -> Result<Status, String> {
        let e = self.entry_by_row(row)?;
        let label = Self::row_label(&e.spec, row);
        if e.spec.kind != Kind::Toggle {
            return Err(i18n::tf("errors.host.nothingToStart", &[("label", &label)]));
        }
        if self.runs_row(e, row) {
            return self.status(row);
        }
        Self::usable(e, row).map_err(|why| i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &why)]))?;
        self.check_free(e, row, &label)?;
        // before `before_start`: screen mirror's driver switch drops usbmux, and wired with it
        if let Some(why) = crate::featuregate::check(e.spec.id).reason {
            return Err(i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &why)]));
        }
        let r = (|| {
            if let Some(verb) = e.feature.before_start(row) {
                // the tool can report a failure after it did what was needed; trust the state
                if let Err(err) = self.run_tool(e.spec.id, verb)
                    && e.feature.before_start(row).is_some()
                {
                    return Err(i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &err)]));
                }
            }
            for dep in &e.spec.requires {
                self.ensure_running(dep)?;
            }
            self.spawn(e, row, &label)
        })();
        if r.is_err() {
            e.feature.start_failed(row);
        }
        r?;
        self.status(row)
    }

    fn runs_row(&self, e: &Entry, row: &str) -> bool {
        let slots = self.slots();
        let s = &slots[e.spec.id];
        s.row.as_deref() == Some(row) && s.run.as_ref().is_some_and(|r| !r.stop_requested)
    }

    fn check_free(&self, e: &Entry, row: &str, label: &str) -> Result<(), String> {
        let slots = self.slots();
        let s = &slots[e.spec.id];
        if s.run.is_some() {
            return Err(match s.row.as_deref() {
                Some(r) if r == row => i18n::tf("errors.host.alreadyRunning", &[("label", &label)]),
                Some(r) => i18n::tf("errors.host.stopFirst", &[("label", &Self::row_label(&e.spec, r))]),
                None => i18n::tf("errors.host.alreadyRunning", &[("label", &label)]),
            });
        }
        Ok(())
    }

    fn spawn(&self, e: &Entry, row: &str, label: &str) -> Result<(), String> {
        let id = e.spec.id;
        let generation = self.inner.next_generation.fetch_add(1, Ordering::Relaxed);
        let dropped = Arc::new(AtomicU64::new(0));
        let sink = Arc::new(FeatureSink {
            pipe: self.inner.pipe.clone(),
            key: Key { id, generation },
            dropped: dropped.clone(),
        });
        let (ctx, controller) = Ctx::new(sink);
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let old_thread = {
            let mut slots = self.slots();
            let s = slots.get_mut(id).expect("slot");
            if s.run.is_some() {
                return Err(i18n::tf("errors.host.alreadyRunning", &[("label", &label)]));
            }
            s.generation = generation;
            s.state = Some(State::Starting);
            s.row = Some(row.to_string());
            s.log.clear();
            s.last_line = None;
            s.dropped = dropped;
            s.dropped_seen = 0;
            s.run = Some(Run {
                generation,
                controller,
                commands: cmd_tx,
                thread: None,
                stop_requested: false,
            });
            s.ended.take()
        };
        if let Some(t) = old_thread {
            let _ = t.join();
        }
        self.inner.changed.notify_all();
        self.emit_state(row, State::Starting);

        let host = self.clone();
        let feature = e.feature.clone();
        let row_owned = row.to_string();
        let realtime = e.spec.realtime && self.inner.opts.realtime;
        let spawned = std::thread::Builder::new()
            .name(format!("feature-{id}"))
            .spawn(move || {
                // the last real-time feature to stop releases the settings
                let hold = realtime
                    .then(|| tetherly_windows::process::realtime("Tetherly real-time feature"));
                if let Some(h) = hold.as_ref().filter(|h| !h.report.is_empty()) {
                    ctx.out(&format!("host: real-time settings held: {}", h.report));
                }
                let result =
                    catch_unwind(AssertUnwindSafe(|| feature.run(&row_owned, ctx, cmd_rx)));
                drop(hold);
                host.finish(
                    id,
                    generation,
                    result.map_err(|p| panic_message(p.as_ref())),
                );
            });
        let mut slots = self.slots();
        let s = slots.get_mut(id).expect("slot");
        match spawned {
            Ok(handle) => {
                match s.run.as_mut() {
                    Some(r) if r.generation == generation => r.thread = Some(handle),
                    // already finished: finish() parked nothing, so park the handle here
                    _ => s.ended = Some(handle),
                }
                Ok(())
            }
            Err(err) => {
                s.run = None;
                s.state = Some(State::Stopped);
                drop(slots);
                self.inner.changed.notify_all();
                self.emit_state(row, State::Stopped);
                Err(i18n::tf("errors.host.cannotStart", &[("label", &label), ("error", &err)]))
            }
        }
    }

    /// Runs on the feature's own thread.
    fn finish(&self, id: &'static str, generation: u64, result: Result<i32, String>) {
        // everything the run logged lands in its row before the state changes
        self.pump(true);
        let (row, state) = {
            let mut slots = self.slots();
            let s = slots.get_mut(id).expect("slot");
            if s.generation != generation {
                return;
            }
            let was = s.state();
            let run = s.run.take();
            let stop_requested = run.as_ref().is_some_and(|r| r.stop_requested);
            if let Some(t) = run.and_then(|mut r| r.thread.take()) {
                s.ended = Some(t);
            }
            let spec = &self.entry_by_id(id).expect("entry").spec;
            let state = match result {
                Err(message) => State::Crashed { message },
                Ok(_) if stop_requested => State::Stopped,
                Ok(code) => {
                    let note = if was == State::Starting {
                        spec.note_for_exit(code).map(str::to_string)
                    } else {
                        None
                    };
                    State::Exited { code, note }
                }
            };
            if let State::Crashed { message } = &state {
                push_log(
                    s,
                    self.inner.opts.log_lines,
                    Stream::Stderr,
                    format!("crashed: {message}"),
                );
            }
            s.state = Some(state.clone());
            if matches!(state, State::Crashed { .. } | State::Exited { code: 1.., .. } | State::Exited { code: i32::MIN..=-1, .. }) {
                write_run_log(id, &state, &s.log);
            }
            (s.row.clone().unwrap_or_default(), state)
        };
        self.inner.changed.notify_all();
        self.emit_state(&row, state);
    }

    fn ensure_running(&self, id: &str) -> Result<(), String> {
        let e = self.entry_by_id(id)?;
        let row = e.spec.rows()[0].id;
        let label = Self::row_label(&e.spec, row);
        let live = self.slots()[e.spec.id].run.is_some();
        if !live {
            Self::usable(e, row).map_err(|why| i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &why)]))?;
            if let Some(why) = crate::featuregate::check(e.spec.id).reason {
                return Err(i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &why)]));
            }
            self.check_free(e, row, &label)?;
            self.spawn(e, row, &label)
                .map_err(|err| i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &err)]))?;
        }
        let deadline = Instant::now() + self.inner.opts.require_timeout;
        let mut slots = self.slots();
        loop {
            let s = &slots[e.spec.id];
            match s.state() {
                State::Running => return Ok(()),
                State::Starting => {
                    let now = Instant::now();
                    if now >= deadline {
                        drop(slots);
                        let _ = self.stop_feature(e);
                        return Err(i18n::tf("errors.host.notReady", &[("label", &label)]));
                    }
                    slots = self
                        .inner
                        .changed
                        .wait_timeout(slots, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                other => {
                    let last = s.log.back().map(|l| l.line.clone());
                    return Err(match (other, last) {
                        (State::Exited { note: Some(n), .. }, _) => i18n::tf("errors.host.labeled", &[("label", &label), ("reason", &n)]),
                        (_, Some(l)) => i18n::tf("errors.host.didNotStartWith", &[("label", &label), ("line", &l)]),
                        _ => i18n::tf("errors.host.didNotStart", &[("label", &label)]),
                    });
                }
            }
        }
    }

    /// Returns once `run` returned, or after the stop timeout with the state NotStopped.
    pub fn stop(&self, row: &str) -> Result<Status, String> {
        let e = self.entry_by_row(row)?;
        self.stop_feature(e)?;
        self.status(row)
    }

    fn stop_feature(&self, e: &Entry) -> Result<(), String> {
        let id = e.spec.id;
        let (generation, row, stop) = {
            let mut slots = self.slots();
            let s = slots.get_mut(id).expect("slot");
            let Some(run) = s.run.as_mut() else {
                return Ok(());
            };
            run.stop_requested = true;
            let stop = run.controller.stop.clone();
            s.state = Some(State::Stopping);
            (run.generation, s.row.clone().unwrap_or_default(), stop)
        };
        self.inner.changed.notify_all();
        self.emit_state(&row, State::Stopping);
        // the feature's stop hooks run on this worker thread, outside the lock
        stop.stop();

        let deadline = Instant::now() + e.spec.stop_timeout;
        let mut slots = self.slots();
        loop {
            let s = slots.get_mut(id).expect("slot");
            let running = s.run.as_ref().is_some_and(|r| r.generation == generation);
            if !running {
                let t = s.ended.take();
                drop(slots);
                if let Some(t) = t {
                    let _ = t.join();
                }
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                s.state = Some(State::NotStopped);
                drop(slots);
                self.inner.changed.notify_all();
                self.emit_state(&row, State::NotStopped);
                return Ok(());
            }
            slots = self
                .inner
                .changed
                .wait_timeout(slots, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Stops what nothing running requires first, in parallel, then what they required.
    pub fn stop_all(&self) {
        self.stop_where(|_| true);
    }

    /// [`Host::stop_all`] that says how long each feature's stop took (the exit log names the
    /// slow ones).
    pub fn stop_all_timed(&self) -> Vec<(&'static str, Duration)> {
        self.stop_where_timed(|_| true)
    }

    /// [`Host::stop_all`] for the running features whose id `pick` accepts.
    pub fn stop_where(&self, pick: impl Fn(&str) -> bool) {
        self.stop_where_timed(pick);
    }

    fn stop_where_timed(&self, pick: impl Fn(&str) -> bool) -> Vec<(&'static str, Duration)> {
        let took = Mutex::new(Vec::new());
        let mut left: Vec<&Entry> = {
            let slots = self.slots();
            self.inner
                .entries
                .iter()
                .filter(|e| slots[e.spec.id].run.is_some() && pick(e.spec.id))
                .collect()
        };
        while !left.is_empty() {
            let needed = |e: &Entry, left: &[&Entry]| {
                left.iter().any(|o| o.spec.requires.contains(&e.spec.id))
            };
            let (wave, rest): (Vec<&Entry>, Vec<&Entry>) =
                left.iter().partition(|e| !needed(e, &left));
            let (wave, rest) = if wave.is_empty() {
                (rest, Vec::new())
            } else {
                (wave, rest)
            };
            std::thread::scope(|scope| {
                for e in &wave {
                    scope.spawn(|| {
                        let t = Instant::now();
                        let _ = self.stop_feature(e);
                        took.lock().unwrap_or_else(|e| e.into_inner()).push((e.spec.id, t.elapsed()));
                    });
                }
            });
            left = rest;
        }
        took.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    /// Features whose `run` is still going, NotStopped ones included.
    pub fn live(&self) -> Vec<String> {
        let slots = self.slots();
        self.inner
            .entries
            .iter()
            .filter(|e| slots[e.spec.id].run.is_some() || slots[e.spec.id].state().live())
            .map(|e| e.spec.id.to_string())
            .collect()
    }

    pub fn send_command(&self, row: &str, id: &str, input: Option<&str>) -> Result<String, String> {
        let e = self.entry_by_row(row)?;
        let label = Self::row_label(&e.spec, row);
        let spec = e
            .spec
            .commands
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| format!("unknown command: {id}"))?;
        let input = match (spec.input, input.map(str::trim)) {
            (Some(_), Some(v)) if !v.is_empty() => Some(v.to_string()),
            (Some(_), _) => return Err(i18n::t("errors.host.enterValue").into()),
            (None, _) => None,
        };
        let slots = self.slots();
        let s = &slots[e.spec.id];
        let run = s
            .run
            .as_ref()
            .filter(|r| !r.stop_requested && s.row.as_deref() == Some(row))
            .ok_or_else(|| i18n::tf("errors.host.notRunning", &[("label", &label)]))?;
        let shown = match &input {
            Some(v) => format!("{id} {v}"),
            None => id.to_string(),
        };
        run.commands
            .send(CommandCall {
                id: id.to_string(),
                input,
            })
            .map_err(|_| i18n::tf("errors.host.noCommands", &[("label", &label)]))?;
        Ok(shown)
    }

    pub fn run_action(
        &self,
        row: &str,
        action_id: &str,
        input: Option<&str>,
    ) -> Result<ActionResult, String> {
        let e = self.entry_by_row(row)?;
        if e.spec.commands.iter().any(|c| c.id == action_id) {
            let sent = self.send_command(row, action_id, input)?;
            return Ok(ActionResult {
                sent: Some(sent),
                ..Default::default()
            });
        }
        let action = e
            .spec
            .actions
            .iter()
            .find(|a| a.id == action_id)
            .ok_or_else(|| format!("unknown action: {action_id}"))?;
        let input = match (action.input, input.map(str::trim)) {
            (Some(_), Some(v)) if !v.is_empty() => Some(v.to_string()),
            (Some(_), _) => return Err(i18n::t("errors.host.enterValue").into()),
            (None, _) => None,
        };
        match &action.kind {
            ActionKind::Call => {
                Self::usable(e, e.spec.rows()[0].id).map_err(|why| format!("{}: {why}", e.spec.id))?;
                let feature = e.feature.clone();
                let id = action_id.to_string();
                let (tx, rx) = mpsc::channel();
                std::thread::Builder::new()
                    .name(format!("action-{}-{action_id}", e.spec.id))
                    .spawn(move || {
                        let r = catch_unwind(AssertUnwindSafe(|| {
                            feature.action(&id, input.as_deref())
                        }))
                        .unwrap_or_else(|p| Err(format!("crashed: {}", panic_message(p.as_ref()))));
                        let _ = tx.send(r);
                    })
                    .map_err(|err| err.to_string())?;
                Ok(match rx.recv_timeout(self.inner.opts.action_timeout) {
                    Ok(Ok(text)) => ActionResult {
                        code: Some(0),
                        stdout: text,
                        ..Default::default()
                    },
                    Ok(Err(err)) => ActionResult {
                        code: Some(1),
                        stderr: err,
                        ..Default::default()
                    },
                    Err(_) => ActionResult {
                        timed_out: true,
                        ..Default::default()
                    },
                })
            }
            ActionKind::Tool { verb } => {
                // marked before the stop, so nothing restarts the feature under its tool
                let _busy = ToolBusy::new(&self.inner.tools, e.spec.id);
                self.stop_feature(e)?;
                for dep in &e.spec.requires {
                    if let Some(d) = self.inner.entries.iter().find(|x| x.spec.id == *dep) {
                        self.stop_feature(d)?;
                    }
                }
                // Set up shares the startup batch's code path; Uninstall stays per feature
                let (code, text) = if *verb == "setup" {
                    crate::setup_batch::launch(self, e.spec.id, &[e.spec.id]).map(|l| (l.code, l.text))?
                } else {
                    self.run_tool_logged(e.spec.id, verb)?
                };
                Ok(ActionResult {
                    code: Some(code),
                    stdout: if code == 0 && text.is_empty() {
                        "Done.".into()
                    } else {
                        text
                    },
                    ..Default::default()
                })
            }
        }
    }

    /// Runs `tetherly.exe --tool <feature> <verb>` elevated with no window and waits for it. One
    /// UAC prompt; declining it is an error. Returns the exit code and what the tool logged.
    fn run_tool_logged(&self, feature: &str, verb: &str) -> Result<(i32, String), String> {
        self.run_elevated_logged(&tool_log_path(feature, verb), &[feature, verb])
    }

    /// `tetherly.exe --tool-log <log> --tool <rest..>` elevated, hidden, waited for. Declining
    /// the prompt is `Err(DECLINED_MESSAGE)`.
    pub fn run_elevated_logged(&self, log: &std::path::Path, rest: &[&str]) -> Result<(i32, String), String> {
        if !self.inner.opts.elevate {
            return Err("elevated steps are off in this host".into());
        }
        use tetherly_windows::elevate::{can_elevate, is_elevated, uac_enabled};
        if !can_elevate(uac_enabled(), is_elevated()) {
            return Err(NO_ADMIN_MESSAGE.into());
        }
        if let Some(d) = log.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::remove_file(log);
        let mut args = vec![crate::TOOL_LOG_ARG.to_string(), log.display().to_string(), crate::TOOL_ARG.to_string()];
        args.extend(rest.iter().map(|s| s.to_string()));
        let code = tetherly_windows::elevate::run_self_elevated(&args)?;
        if code == tetherly_windows::elevate::DECLINED {
            return Err(DECLINED_MESSAGE.into());
        }
        let text = std::fs::read_to_string(log).unwrap_or_default();
        Ok((code as i32, tail(&text, TOOL_TEXT_MAX)))
    }

    fn run_tool(&self, feature: &str, verb: &str) -> Result<(), String> {
        match self.run_tool_logged(feature, verb)? {
            (0, _) => Ok(()),
            (c, text) => Err(match text.lines().last() {
                Some(l) => i18n::tf("errors.host.toolFailedWith", &[("verb", &verb), ("code", &c), ("line", &l)]),
                None => i18n::tf("errors.host.toolFailed", &[("verb", &verb), ("code", &c)]),
            }),
        }
    }

    pub fn variants(&self) -> Vec<Variant> {
        self.inner
            .entries
            .iter()
            .flat_map(|e| e.spec.rows())
            .collect()
    }
}

struct ToolBusy<'a> {
    set: &'a Mutex<std::collections::HashSet<&'static str>>,
    id: &'static str,
}

impl<'a> ToolBusy<'a> {
    fn new(set: &'a Mutex<std::collections::HashSet<&'static str>>, id: &'static str) -> Self {
        set.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
        ToolBusy { set, id }
    }
}

impl Drop for ToolBusy<'_> {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(self.id);
    }
}

pub const DECLINED_MESSAGE: &str = "the administrator prompt was declined";
/// UAC is off and Tetherly is not elevated: "runas" cannot give it administrator rights.
pub const NO_ADMIN_MESSAGE: &str = "administrator rights are not available (UAC is off and Tetherly is not running as administrator)";

/// Where the elevated tool writes its lines: `%LOCALAPPDATA%\Tetherly\logs\tool-<feature>-<verb>.log`.
pub fn tool_log_path(feature: &str, verb: &str) -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Tetherly")
        .join("logs")
        .join(format!("tool-{feature}-{verb}.log"))
}

/// A failed run's log (the window does not show run logs):
/// `%LOCALAPPDATA%\Tetherly\logs\run-<feature>.log`, replaced by the next failure.
fn write_run_log<'a>(feature: &str, state: &State, log: impl IntoIterator<Item = &'a LogLine>) {
    let path = tool_log_path(feature, "x").with_file_name(format!("run-{feature}.log"));
    let mut text = format!("{state:?}\n");
    for l in log {
        text.push_str(&format!("{:?}: {}\n", l.stream, l.line));
    }
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(path, text);
}

/// What the window shows of a tool's log.
const TOOL_TEXT_MAX: usize = 4000;

fn tail(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.len() <= max {
        return t.to_string();
    }
    let mut start = t.len() - max;
    while !t.is_char_boundary(start) {
        start += 1;
    }
    t[start..].to_string()
}

/// The arguments of an elevated tool step: `--tool-log <log> --tool <feature> <verb>`.
pub fn tool_args<'a>(log: &'a str, feature: &'a str, verb: &'a str) -> [&'a str; 5] {
    [crate::TOOL_LOG_ARG, log, crate::TOOL_ARG, feature, verb]
}

fn push_log(s: &mut Slot, max: usize, stream: Stream, line: String) {
    if s.log.len() >= max.max(1) {
        s.log.pop_front();
    }
    s.log.push_back(LogLine { stream, line });
}

/// Every call only pushes onto the pipe; the drain drops what belongs to an old run.
struct FeatureSink {
    pipe: Arc<Pipe>,
    key: Key,
    dropped: Arc<AtomicU64>,
}

impl tetherly_windows::Host for FeatureSink {
    fn log(&self, stream: FeatureStream, line: &str) {
        self.pipe.push(
            Msg::Log {
                key: self.key,
                stream,
                line: line.to_owned(),
            },
            &self.dropped,
        );
    }

    fn ready(&self, detail: &str) {
        self.pipe.push(
            Msg::Ready {
                key: self.key,
                detail: detail.to_owned(),
            },
            &self.dropped,
        );
    }

    fn event(&self, kind: &str, json: &str) {
        self.pipe
            .push(Msg::event(self.key, kind, json), &self.dropped);
    }
}
