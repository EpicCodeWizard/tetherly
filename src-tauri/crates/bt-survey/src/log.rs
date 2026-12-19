//! Console output and the run log. Every line goes to the console and to `survey.log`; every
//! request, result and received frame also goes to `survey.jsonl` with the protocol, step, raw
//! hex and decoded form. Per-protocol counts feed the final summary table.

use crate::util::{hex, hex_compact, t_ms, unix_ms, Fail};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// How far a protocol got, for the summary table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Available,
    Partial,
    Unavailable,
    Skipped,
}

impl Status {
    pub fn text(self) -> &'static str {
        match self {
            Status::Available => "available",
            Status::Partial => "partial",
            Status::Unavailable => "unavailable",
            Status::Skipped => "skipped",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub ok: u32,
    pub fail: u32,
    pub unreachable: u32,
    pub events: u32,
    pub first_err: Option<String>,
    pub status: Option<(Status, String)>,
    pub ran: bool,
}

struct LogState {
    dir: PathBuf,
    text: Option<File>,
    json: Option<File>,
}

static LOG: Mutex<Option<LogState>> = Mutex::new(None);
static STATS: Mutex<Vec<Stats>> = Mutex::new(Vec::new());

/// Opens the log files in `dir` (created). Console output works without it.
pub fn init(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let text = File::create(dir.join("survey.log")).map_err(|e| format!("survey.log: {e}"))?;
    let json = File::create(dir.join("survey.jsonl")).map_err(|e| format!("survey.jsonl: {e}"))?;
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(LogState { dir: dir.to_path_buf(), text: Some(text), json: Some(json) });
    let mut s = STATS.lock().unwrap_or_else(|e| e.into_inner());
    s.clear();
    s.resize(11, Stats::default());
    Ok(())
}

pub fn out_dir() -> Option<PathBuf> {
    LOG.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| l.dir.clone())
}

fn stamp() -> String {
    let t = t_ms();
    format!("[{:>4}.{:03}]", t / 1000, t % 1000)
}

/// One console line, also written to the text log.
pub fn line(s: &str) {
    println!("{s}");
    write_text(s);
}

fn write_text(s: &str) {
    if let Some(l) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if let Some(f) = l.text.as_mut() {
            let _ = writeln!(f, "{s}");
        }
    }
}

/// Text log only (full hex dumps that would flood the console).
pub fn text_only(s: &str) {
    write_text(s);
}

#[allow(clippy::too_many_arguments)]
fn json(proto: &str, step: &str, request: &str, result: &str, code: &str, msg: &str, raw: &[u8], decoded: &str) {
    let v = serde_json::json!({
        "t_ms": t_ms(),
        "unix_ms": unix_ms() as u64,
        "protocol": proto,
        "step": step,
        "request": request,
        "result": result,
        "code": code,
        "msg": msg,
        "raw_hex": hex_compact(raw),
        "decoded": decoded,
    });
    if let Some(l) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if let Some(f) = l.json.as_mut() {
            let _ = writeln!(f, "{v}");
        }
    }
}

pub fn flush() {
    if let Some(l) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if let Some(f) = l.text.as_mut() {
            let _ = f.flush();
        }
        if let Some(f) = l.json.as_mut() {
            let _ = f.flush();
        }
    }
}

/// Writes a big dump next to the log. Returns the path, or the error text.
pub fn save_file(name: &str, bytes: &[u8]) -> String {
    let Some(dir) = out_dir() else { return "(no output dir)".into() };
    let path = dir.join(name);
    match std::fs::write(&path, bytes) {
        Ok(()) => path.display().to_string(),
        Err(e) => format!("(could not write {}: {e})", path.display()),
    }
}

/// Prints a hex dump: up to 256 bytes on the console, all of it in the text log.
fn raw_lines(raw: &[u8]) {
    if raw.is_empty() {
        return;
    }
    const CON: usize = 256;
    let full = format!("              raw {} B: {}", raw.len(), hex(raw));
    if raw.len() <= CON {
        line(&full);
    } else {
        println!(
            "              raw {} B: {} ... (+{} B, full dump in survey.log)",
            raw.len(),
            hex(&raw[..CON]),
            raw.len() - CON
        );
        write_text(&full);
    }
}

pub fn stats() -> Vec<Stats> {
    STATS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn with_stats(id: usize, f: impl FnOnce(&mut Stats)) {
    let mut s = STATS.lock().unwrap_or_else(|e| e.into_inner());
    if s.len() < 11 {
        s.resize(11, Stats::default());
    }
    if let Some(st) = s.get_mut(id) {
        f(st);
    }
}

/// Logging handle for one protocol (id 1..=10, 0 for setup).
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub id: usize,
    pub name: &'static str,
}

impl Ctx {
    pub const fn new(id: usize, name: &'static str) -> Ctx {
        Ctx { id, name }
    }

    fn tag(&self) -> String {
        if self.id == 0 {
            "setup".to_string()
        } else {
            format!("P{}", self.id)
        }
    }

    pub fn mark_ran(&self) {
        with_stats(self.id, |s| s.ran = true);
    }

    /// Plain text for the reader.
    pub fn say(&self, s: &str) {
        line(&format!("{} {}", stamp(), s));
        json(self.name, "", "", "info", "", s, &[], "");
    }

    /// A request that worked, with what came back.
    pub fn ok(&self, step: &str, req: &str, raw: &[u8], decoded: &str) {
        with_stats(self.id, |s| s.ok += 1);
        line(&format!("{} {} OK    {} | {} | {}", stamp(), self.tag(), step, req, decoded));
        raw_lines(raw);
        json(self.name, step, req, "ok", "", "", raw, decoded);
    }

    /// A request that failed.
    pub fn fail(&self, step: &str, req: &str, f: &Fail) {
        self.fail_raw(step, req, f, &[]);
    }

    pub fn fail_raw(&self, step: &str, req: &str, f: &Fail, raw: &[u8]) {
        with_stats(self.id, |s| {
            s.fail += 1;
            if s.first_err.is_none() {
                s.first_err = Some(format!("{} ({step})", f.code));
            }
        });
        line(&format!("{} {} FAIL  {} | {} | {}: {}", stamp(), self.tag(), step, req, f.code, f.msg));
        raw_lines(raw);
        json(self.name, step, req, "fail", &f.code, &f.msg, raw, "");
    }

    /// Something received (notification, frame, event), with its decoding.
    pub fn ev(&self, step: &str, raw: &[u8], decoded: &str) {
        with_stats(self.id, |s| s.events += 1);
        line(&format!("{} {} RX    {} | {}", stamp(), self.tag(), step, decoded));
        raw_lines(raw);
        json(self.name, step, "", "event", "", "", raw, decoded);
    }

    /// Bytes sent (the request itself is logged by ok/fail once the answer is in).
    pub fn tx(&self, step: &str, raw: &[u8], what: &str) {
        line(&format!("{} {} TX    {} | {}", stamp(), self.tag(), step, what));
        raw_lines(raw);
        json(self.name, step, what, "tx", "", "", raw, "");
    }

    /// A request that Windows user mode cannot send at all.
    pub fn unreachable(&self, step: &str, req: &str, why: &str) {
        with_stats(self.id, |s| s.unreachable += 1);
        line(&format!("{} {} UNREACHABLE_ON_WINDOWS  {} | {} | {}", stamp(), self.tag(), step, req, why));
        json(self.name, step, req, "unreachable", "UNREACHABLE_ON_WINDOWS", why, &[], "");
    }

    /// A step deliberately not run (user said no, precondition missing).
    pub fn skip(&self, step: &str, why: &str) {
        line(&format!("{} {} SKIP  {} | {}", stamp(), self.tag(), step, why));
        json(self.name, step, "", "skip", "", why, &[], "");
    }

    /// Saves a big dump and says where.
    pub fn save(&self, name: &str, bytes: &[u8]) -> String {
        let fname = format!("p{:02}_{}", self.id, name);
        let p = save_file(&fname, bytes);
        self.say(&format!("Saved {} B to {p}", bytes.len()));
        p
    }

    /// Logs the failure of `r` (if any) and turns it into an Option.
    pub fn check<T>(&self, step: &str, req: &str, r: Result<T, Fail>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(f) => {
                self.fail(step, req, &f);
                None
            }
        }
    }

    pub fn set_status(&self, st: Status, why: &str) {
        with_stats(self.id, |s| s.status = Some((st, why.to_string())));
    }

    pub fn counts(&self) -> (u32, u32) {
        let s = stats();
        s.get(self.id).map(|s| (s.ok, s.fail)).unwrap_or((0, 0))
    }
}

/// The setup context (device discovery, radio).
pub const SETUP: Ctx = Ctx::new(0, "setup");
