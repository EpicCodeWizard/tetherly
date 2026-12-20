//! Reads every Windows clipboard format with Win32 and OLE, plus derived reps and file items for the phone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::HENHMETAFILE;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::core::HSTRING;

use super::classifier::{self, describe, describe_win32};
use super::handles::*;
use super::shell;
use crate::core::*;

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    pub max_entry_bytes: u64,
    pub max_total_bytes: u64,
    pub render_timeout: Duration,
    pub include_ole: bool,
    pub include_derived: bool,
    pub spill_directory: Option<PathBuf>,
    pub spill_threshold: u64,
    pub cpus: Vec<u32>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            max_entry_bytes: limits::MAX_PAYLOAD,
            max_total_bytes: limits::MAX_SESSION,
            render_timeout: Duration::from_secs(2),
            include_ole: true,
            include_derived: true,
            spill_directory: None,
            spill_threshold: 8 * 1024 * 1024,
            cpus: Vec::new(),
        }
    }
}

pub struct CaptureResult {
    pub content: ClipContent,
    pub sequence_number: u32,
    pub skipped: Vec<WinFormatDescriptor>,
    pub elapsed: Duration,
    pub attempts: u32,
    pub budget_hit: bool,
}

const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_ATTEMPTS: u32 = 3;
const READ_HANG_LIMIT: Duration = Duration::from_secs(30);

pub fn default_spill_root() -> PathBuf {
    std::env::temp_dir().join("Tetherly").join("clipboard").join("spill")
}

#[derive(Clone)]
pub struct CapturedEntry {
    pub desc: WinFormatDescriptor,
    pub payload: Payload,
}

impl CapturedEntry {
    pub fn new(desc: WinFormatDescriptor, payload: Payload) -> Self {
        let desc = if payload.status == desc.status { desc } else { desc.with_status(payload.status) };
        Self { desc, payload }
    }
    pub fn ok(&self) -> bool {
        self.desc.status == WinEntryStatus::Ok
    }
    pub fn read_bytes(&self) -> Option<Bytes> {
        if !self.ok() {
            return None;
        }
        if let Some(b) = &self.payload.bytes {
            return Some(b.clone());
        }
        match &self.payload.path {
            None => Some(Bytes::new()),
            Some(p) => std::fs::read(p).ok().map(Bytes::from),
        }
    }
    pub fn to_representation(&self) -> ClipRepresentation {
        if self.ok()
            && let Some(p) = &self.payload.path
            && let Ok(r) = ClipRepresentation::from_win_entry_file(self.desc.clone(), p)
        {
            return r;
        }
        ClipRepresentation::from_win_entry(self.desc.clone(), self.payload.bytes.clone().unwrap_or_default())
    }
}

struct RunState {
    entries: Vec<CapturedEntry>,
    plan: Vec<WinFormatDescriptor>,
    plan_done: usize,
    abandoned: bool,
}

pub struct CaptureRun {
    pub options: CaptureOptions,
    pub spill: SpillStore,
    pub budget: CaptureBudget,
    state: Mutex<RunState>,
    base: Instant,
    op_start: AtomicU64,
    op_limit: AtomicU64,
    pub sequence_number: AtomicU64,
    pub attempts: AtomicU64,
}

impl CaptureRun {
    pub fn new(options: CaptureOptions, spill: SpillStore) -> Self {
        let budget = CaptureBudget::new(options.max_entry_bytes, options.max_total_bytes);
        Self {
            options,
            spill,
            budget,
            state: Mutex::new(RunState { entries: Vec::new(), plan: Vec::new(), plan_done: 0, abandoned: false }),
            base: Instant::now(),
            op_start: AtomicU64::new(0),
            op_limit: AtomicU64::new(0),
            sequence_number: AtomicU64::new(0),
            attempts: AtomicU64::new(0),
        }
    }
    fn render_timeout(&self) -> Duration {
        self.options.render_timeout
    }
    pub fn abandoned(&self) -> bool {
        self.state.lock().unwrap().abandoned
    }
    pub fn snapshot(&self) -> Vec<CapturedEntry> {
        self.state.lock().unwrap().entries.clone()
    }
    fn reset(&self) {
        let mut s = self.state.lock().unwrap();
        for e in &s.entries {
            SpillStore::try_delete(e.payload.path.as_ref());
        }
        s.entries.clear();
        s.plan.clear();
        s.plan_done = 0;
        self.budget.reset();
    }
    pub fn plan(&self, planned: Vec<WinFormatDescriptor>) {
        let mut s = self.state.lock().unwrap();
        s.plan = planned;
        s.plan_done = 0;
    }
    pub fn report(&self, e: CapturedEntry) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.abandoned {
            SpillStore::try_delete(e.payload.path.as_ref());
            return false;
        }
        s.entries.push(e);
        if s.plan_done < s.plan.len() {
            s.plan_done += 1;
        }
        true
    }
    fn timed<T>(&self, limit: Duration, op: impl FnOnce() -> T) -> (T, Duration) {
        let start = Instant::now();
        self.op_limit.store(limit.as_nanos() as u64, Ordering::SeqCst);
        self.op_start.store((start - self.base).as_nanos() as u64 + 1, Ordering::SeqCst);
        let r = op();
        self.op_start.store(0, Ordering::SeqCst);
        (r, start.elapsed())
    }
    fn current_op_overdue(&self) -> bool {
        let s = self.op_start.load(Ordering::SeqCst);
        if s == 0 {
            return false;
        }
        let now = (Instant::now() - self.base).as_nanos() as u64 + 1;
        now.saturating_sub(s) > self.op_limit.load(Ordering::SeqCst)
    }
    fn abandon(&self) -> Vec<CapturedEntry> {
        let mut s = self.state.lock().unwrap();
        s.abandoned = true;
        let mut list = s.entries.clone();
        for d in &s.plan[s.plan_done..] {
            list.push(CapturedEntry::new(d.with_status(WinEntryStatus::Timeout), Payload::timeout()));
        }
        list
    }
    fn read_hang_limit(&self) -> Duration {
        2 * self.render_timeout() + READ_HANG_LIMIT
    }
}

/// Waits while dispatching COM calls, so it is safe on the STA thread that owns the clipboard data.
pub fn capture(options: &CaptureOptions, cancel: &AtomicBool) -> CbResult<CaptureResult> {
    let sw = Instant::now();
    let dir = options
        .spill_directory
        .clone()
        .unwrap_or_else(|| default_spill_root().join(format!("{}-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"), &new_guid_hex()[..8])));
    let run = Arc::new(CaptureRun::new(options.clone(), SpillStore::new(dir)));
    let done = unsafe { CreateEventW(None, true, false, None) }.map_err(|e| CbError::Other(format!("event 0x{:08X}", e.code().0)))?;
    let done_raw = done.0 as usize;
    let failure: Arc<Mutex<Option<CbError>>> = Arc::new(Mutex::new(None));
    {
        let run = run.clone();
        let failure = failure.clone();
        std::thread::Builder::new()
            .name("clipboard capture".into())
            .spawn(move || {
                let _placed = super::placement::enter("capture", &run.options.cpus);
                if let Err(e) = work(&run) {
                    *failure.lock().unwrap() = Some(e);
                }
                unsafe {
                    let _ = SetEvent(HANDLE(done_raw as *mut _));
                }
            })
            .map_err(|e| CbError::Other(format!("capture thread: {e}")))?;
    }
    let entries;
    loop {
        if super::sta::sta_wait(done, 20) {
            if let Some(f) = failure.lock().unwrap().take() {
                for e in run.snapshot() {
                    SpillStore::try_delete(e.payload.path.as_ref());
                }
                unsafe {
                    let _ = CloseHandle(done);
                }
                return Err(match f {
                    CbError::Busy(m) => CbError::Busy(m),
                    other => CbError::Other(format!("Clipboard capture failed: {other}")),
                });
            }
            entries = run.snapshot();
            unsafe {
                let _ = CloseHandle(done);
            }
            break;
        }
        if cancel.load(Ordering::SeqCst) {
            for e in run.abandon() {
                SpillStore::try_delete(e.payload.path.as_ref());
            }
            // the worker may still signal the event: leak it rather than race a close
            return Err(CbError::Timeout("capture cancelled".into()));
        }
        if run.current_op_overdue() {
            entries = run.abandon();
            break;
        }
    }
    let content = build_derived(&entries, &run.options, &run.spill, &run.budget);
    let skipped = entries.iter().filter(|e| !e.ok()).map(|e| e.desc.clone()).collect();
    Ok(CaptureResult {
        content,
        sequence_number: run.sequence_number.load(Ordering::SeqCst) as u32,
        skipped,
        elapsed: sw.elapsed(),
        attempts: run.attempts.load(Ordering::SeqCst) as u32,
        budget_hit: run.budget.was_refused(),
    })
}

pub fn cleanup_stale(max_age: Duration) -> usize {
    super::restore_files::cleanup_stale(&default_spill_root(), max_age, None)
}

fn work(run: &CaptureRun) -> CbResult<()> {
    let ole = unsafe { OleInitialize(None) }.is_ok();
    let r = (|| {
        for attempt in 1..=MAX_ATTEMPTS {
            run.attempts.store(attempt as u64, Ordering::SeqCst);
            if attempt > 1 {
                run.reset();
            }
            let seq_after_win32 = win32_pass(run)?;
            if run.abandoned() {
                return Ok(());
            }
            if run.options.include_ole {
                ole_pass_from_clipboard(run);
            }
            if run.abandoned() {
                return Ok(());
            }
            // the clipboard cannot change while open; only between CloseClipboard and the end of the OLE pass
            let seq_now = unsafe { GetClipboardSequenceNumber() };
            run.sequence_number.store(seq_now as u64, Ordering::SeqCst);
            if seq_now == seq_after_win32 {
                return Ok(());
            }
        }
        Ok(())
    })();
    if ole {
        unsafe { OleUninitialize() };
    }
    r
}

fn open_with_retry() -> CbResult<()> {
    let sw = Instant::now();
    let mut delay = 5u64;
    while unsafe { OpenClipboard(None) }.is_err() {
        if sw.elapsed() > OPEN_TIMEOUT {
            return Err(CbError::Busy("The clipboard is held open by another process.".into()));
        }
        std::thread::sleep(Duration::from_millis(delay));
        delay = (delay * 2).min(100);
    }
    Ok(())
}

fn win32_pass(run: &CaptureRun) -> CbResult<u32> {
    open_with_retry()?;
    let r = {
        let mut ids = Vec::new();
        let mut f = 0u32;
        loop {
            f = unsafe { EnumClipboardFormats(f) };
            if f == 0 {
                break;
            }
            ids.push(f);
        }
        let synth = classifier::mark_synthesized(&ids);
        let plan: Vec<WinFormatDescriptor> = ids
            .iter()
            .zip(&synth)
            .map(|(&id, &s)| {
                let mut d = describe_win32(id, &registered_name(id));
                if s {
                    d.flags |= dflags::SYNTHESIZED;
                }
                d
            })
            .collect();
        run.plan(plan.clone());
        for d in plan {
            if run.abandoned() {
                break;
            }
            let (h, took) = run.timed(2 * run.render_timeout(), || unsafe { GetClipboardData(d.format_id) });
            let p = if took > run.render_timeout() {
                Payload::timeout()
            } else {
                match h {
                    Ok(h) if !h.0.is_null() => read_win32_handle(&d, h, run),
                    _ => Payload::unavailable(),
                }
            };
            if !run.report(CapturedEntry::new(d, p)) {
                break;
            }
        }
        unsafe { GetClipboardSequenceNumber() }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    Ok(r)
}

pub fn registered_name(id: u32) -> String {
    if id < 0xC000 {
        return String::new();
    }
    let mut buf = [0u16; 512];
    let n = unsafe { GetClipboardFormatNameW(id, &mut buf) };
    // no name: keep entries distinct anyway
    if n > 0 { String::from_utf16_lossy(&buf[..n as usize]) } else { format!("#{id}") }
}

fn reserve(b: Option<Vec<u8>>, run: &CaptureRun) -> Payload {
    match b {
        None => Payload::unavailable(),
        Some(b) => {
            if run.budget.try_reserve(b.len() as i64) {
                Payload::of(b)
            } else {
                Payload::too_large()
            }
        }
    }
}

fn read_win32_handle(d: &WinFormatDescriptor, h: HANDLE, run: &CaptureRun) -> Payload {
    unsafe {
        match d.tymed {
            tymed::HGLOBAL => read_hglobal(HGLOBAL(h.0), &run.budget, &run.spill, run.options.spill_threshold),
            tymed::GDI => reserve(gdi_object(h.0), run),
            tymed::MFPICT => reserve(metafile_pict(HGLOBAL(h.0)), run),
            tymed::ENHMF => reserve(enh_metafile(HENHMETAFILE(h.0)), run),
            _ => Payload::unavailable(),
        }
    }
}

const CLIPBRD_E_CANT_OPEN: i32 = 0x800401D0u32 as i32;

// OLE gives up at once while a listener holds the clipboard right after a change: retried
fn is_transient(hr: i32) -> bool {
    hr == CLIPBRD_E_CANT_OPEN || hr == E_OUTOFMEMORY.0
}

fn backoff(attempt: u32) {
    std::thread::sleep(Duration::from_millis((5u64 << attempt).min(100)));
}

fn ole_pass_from_clipboard(run: &CaptureRun) {
    let mut attempt = 0;
    let obj = loop {
        match unsafe { OleGetClipboard() } {
            Ok(o) => break o,
            Err(_) => {
                if attempt >= 8 {
                    return;
                }
                backoff(attempt);
                attempt += 1;
            }
        }
    };
    ole_run(&obj, run);
}

struct Request {
    desc: WinFormatDescriptor,
    tymeds: Vec<u32>,
}

const TYMED_ORDER: [u32; 6] = [tymed::HGLOBAL, tymed::ISTREAM, tymed::ISTORAGE, tymed::GDI, tymed::MFPICT, tymed::ENHMF];
const FILE_CONTENTS_ORDER: [u32; 3] = [tymed::ISTREAM, tymed::HGLOBAL, tymed::ISTORAGE];

pub fn ole_run(obj: &IDataObject, run: &CaptureRun) {
    let win32 = run.snapshot();
    // dedup with Win32 (content, lindex -1): Ok skips every TYMED, failed still tries ISTREAM and ISTORAGE
    let mut win32_ok = HashSet::new();
    let mut win32_seen = HashSet::new();
    for e in win32.iter().filter(|e| e.desc.source == WinFormatSource::Clipboard) {
        win32_seen.insert(e.desc.format_id);
        if e.ok() {
            win32_ok.insert(e.desc.format_id);
        }
    }
    let formats = enumerate(obj);
    let mut requests = Vec::new();
    let mut planned: HashSet<(u32, u32, i32, u32)> = HashSet::new();
    for fe in formats {
        let cf = fe.cfFormat as u32;
        let aspect = fe.dwAspect;
        let name = registered_name(cf);
        let mask = fe.tymed;
        if name == "FileContents" {
            let count = virtual_file_count(&win32, run, obj);
            if count > 0 {
                let order: Vec<u32> = FILE_CONTENTS_ORDER.iter().copied().filter(|t| mask & t != 0).collect();
                if order.is_empty() {
                    continue;
                }
                for i in 0..count as i32 {
                    if planned.insert((cf, aspect, i, 0)) {
                        requests.push(Request { desc: describe(cf, &name, WinFormatSource::Ole, Some(order[0]), aspect, i), tymeds: order.clone() });
                    }
                }
                continue;
            }
        }
        // the OLE wrapper treats private, GDI and display handles as HGLOBALs, which corrupts the heap
        if matches!(classifier::classify(cf), WinFormatKind::Private | WinFormatKind::GdiObj | WinFormatKind::Display) {
            continue;
        }
        let plain = aspect == 1 && fe.lindex == -1;
        if plain && win32_ok.contains(&cf) {
            continue;
        }
        for t in TYMED_ORDER {
            if mask & t == 0 {
                continue;
            }
            if plain && win32_seen.contains(&cf) && (t == tymed::HGLOBAL || t == classifier::native_tymed(cf)) {
                continue;
            }
            if !planned.insert((cf, aspect, fe.lindex, t)) {
                continue;
            }
            requests.push(Request { desc: describe(cf, &name, WinFormatSource::Ole, Some(t), aspect, fe.lindex), tymeds: vec![t] });
        }
    }
    run.plan(requests.iter().map(|r| r.desc.clone()).collect());
    for r in &requests {
        if run.abandoned() {
            return;
        }
        if !run.report(fetch(obj, r, run)) {
            return;
        }
    }
}

fn enumerate(obj: &IDataObject) -> Vec<FORMATETC> {
    let mut attempt = 0;
    loop {
        match enumerate_once(obj) {
            Ok(l) => return l,
            Err(hr) if is_transient(hr) && attempt < 8 => {
                backoff(attempt);
                attempt += 1;
            }
            Err(_) => return Vec::new(),
        }
    }
}

fn enumerate_once(obj: &IDataObject) -> Result<Vec<FORMATETC>, i32> {
    let mut list = Vec::new();
    let en = unsafe { obj.EnumFormatEtc(DATADIR_GET.0 as u32) }.map_err(|e| e.code().0)?;
    loop {
        if list.len() >= 4096 {
            break;
        }
        let mut one = [FORMATETC::default()];
        let mut fetched = 0u32;
        let hr = unsafe { en.Next(&mut one, Some(&mut fetched)) };
        if hr != S_OK || fetched != 1 {
            if hr.is_err() && list.is_empty() {
                return Err(hr.0);
            }
            break;
        }
        if !one[0].ptd.is_null() {
            unsafe { CoTaskMemFree(Some(one[0].ptd as *const _)) };
            one[0].ptd = std::ptr::null_mut();
        }
        list.push(one[0]);
    }
    Ok(list)
}

fn virtual_file_count(win32: &[CapturedEntry], run: &CaptureRun, obj: &IDataObject) -> usize {
    for (fgd, wide) in [("FileGroupDescriptorW", true), ("FileGroupDescriptor", false)] {
        let e = win32.iter().find(|x| x.ok() && x.desc.kind == WinFormatKind::Registered && x.desc.name == fgd);
        let mut bytes = e.and_then(|e| e.read_bytes());
        if bytes.is_none() {
            let cf = unsafe { RegisterClipboardFormatW(&HSTRING::from(fgd)) };
            if cf == 0 {
                continue;
            }
            let probe = fetch(
                obj,
                &Request { desc: describe(cf, fgd, WinFormatSource::Ole, Some(tymed::HGLOBAL), 1, -1), tymeds: vec![tymed::HGLOBAL] },
                run,
            );
            bytes = probe.read_bytes();
            SpillStore::try_delete(probe.payload.path.as_ref());
        }
        if let Some(b) = bytes {
            return shell::parse_file_group_descriptor(&b, wide).len();
        }
    }
    0
}

fn fetch(obj: &IDataObject, r: &Request, run: &CaptureRun) -> CapturedEntry {
    let d = &r.desc;
    for &t in &r.tymeds {
        let fe = FORMATETC { cfFormat: d.format_id as u16, ptd: std::ptr::null_mut(), dwAspect: d.aspect, lindex: d.lindex, tymed: t };
        let (medium, took) = run.timed(2 * run.render_timeout(), || {
            let mut attempt = 0;
            loop {
                match unsafe { obj.GetData(&fe) } {
                    Ok(m) => return Some(m),
                    Err(e) if is_transient(e.code().0) && attempt < 5 => {
                        backoff(attempt);
                        attempt += 1;
                    }
                    Err(_) => return None,
                }
            }
        });
        let Some(mut medium) = medium else { continue };
        let mut actual = medium.tymed;
        if actual == 0 || actual & (actual - 1) != 0 {
            actual = t;
        }
        let mut desc = d.clone();
        desc.tymed = actual;
        let entry = if took > run.render_timeout() {
            CapturedEntry::new(desc, Payload::timeout())
        } else {
            let p = extract(&medium, actual, run);
            CapturedEntry::new(desc, p)
        };
        unsafe { ReleaseStgMedium(&mut medium) };
        return entry;
    }
    CapturedEntry::new(d.clone(), Payload::unavailable())
}

fn extract(m: &STGMEDIUM, ty: u32, run: &CaptureRun) -> Payload {
    unsafe {
        let raw = m.u.hGlobal.0;
        if raw.is_null() {
            return Payload::unavailable();
        }
        match ty {
            tymed::HGLOBAL => read_hglobal(m.u.hGlobal, &run.budget, &run.spill, run.options.spill_threshold),
            tymed::ISTREAM => {
                let Some(s) = (*m.u.pstm).clone() else { return Payload::unavailable() };
                run.timed(run.read_hang_limit(), || read_stream(&s, &run.budget, &run.spill, run.options.spill_threshold)).0
            }
            tymed::ISTORAGE => {
                let Some(s) = (*m.u.pstg).clone() else { return Payload::unavailable() };
                let b = run.timed(run.read_hang_limit(), || serialize_storage(&s)).0;
                reserve(b, run)
            }
            tymed::GDI => reserve(gdi_object(raw), run),
            tymed::MFPICT => reserve(metafile_pict(HGLOBAL(raw)), run),
            tymed::ENHMF => reserve(enh_metafile(HENHMETAFILE(raw)), run),
            _ => Payload::unavailable(),
        }
    }
}

pub fn capture_data_object(obj: &IDataObject, options: &CaptureOptions) -> CaptureResult {
    let sw = Instant::now();
    let dir = options.spill_directory.clone().unwrap_or_else(|| default_spill_root().join(format!("t-{}", &new_guid_hex()[..8])));
    let run = CaptureRun::new(options.clone(), SpillStore::new(dir));
    ole_run(obj, &run);
    let entries = run.snapshot();
    let content = build_derived(&entries, options, &run.spill, &run.budget);
    CaptureResult {
        content,
        sequence_number: 0,
        skipped: entries.iter().filter(|e| !e.ok()).map(|e| e.desc.clone()).collect(),
        elapsed: sw.elapsed(),
        attempts: 1,
        budget_hit: run.budget.was_refused(),
    }
}

const URL_SCHEMES: [&str; 5] = ["http", "https", "ftp", "mailto", "file"];

pub fn build_derived(entries: &[CapturedEntry], o: &CaptureOptions, spill: &SpillStore, budget: &CaptureBudget) -> ClipContent {
    let mut item0 = Vec::new();
    let mut files = Vec::new();
    let mut remaining = budget.remaining();
    let mut fits = |n: u64| {
        if n > o.max_entry_bytes || n as i64 > remaining {
            budget.note_refused();
            return false;
        }
        remaining -= n as i64;
        true
    };
    if o.include_derived {
        for rep in native_reps(entries) {
            if fits(rep.length) {
                item0.push(rep);
            }
        }
        for item in file_items(entries, spill) {
            if files.len() >= limits::MAX_ITEMS - 1 {
                break;
            }
            if fits(item.reps[0].length) {
                files.push(item);
            }
        }
    }
    for e in entries {
        if item0.len() >= limits::MAX_REPRESENTATIONS {
            break;
        }
        item0.push(e.to_representation());
    }
    if item0.is_empty() {
        return ClipContent::empty();
    }
    let mut items = vec![ClipItem::new(item0)];
    items.extend(files);
    ClipContent::new(items)
}

fn registered<'a>(entries: &'a [CapturedEntry], name: &str) -> Option<&'a CapturedEntry> {
    entries.iter().find(|e| e.ok() && e.desc.kind == WinFormatKind::Registered && e.desc.name == name)
}

fn standard(entries: &[CapturedEntry], id: u32) -> Option<&CapturedEntry> {
    entries
        .iter()
        .find(|e| e.ok() && e.desc.kind == WinFormatKind::Standard && e.desc.format_id == id && e.desc.tymed == classifier::native_tymed(id))
}

pub fn native_reps(entries: &[CapturedEntry]) -> Vec<ClipRepresentation> {
    let mut out = Vec::new();
    if let Some(frag) = registered(entries, "HTML Format").and_then(|e| e.read_bytes()).and_then(|h| shell::extract_fragment(&h)) {
        out.push(ClipRepresentation::from_bytes(uti::HTML, frag, None, None, true));
    }
    if let Some(rtf) = registered(entries, "Rich Text Format").and_then(|e| e.read_bytes()) {
        let mut n = rtf.len();
        while n > 0 && rtf[n - 1] == 0 {
            n -= 1;
        }
        if n > 0 {
            out.push(ClipRepresentation::from_bytes(uti::RTF, rtf.slice(..n), None, None, true));
        }
    }
    if let Some(png) = png_from(entries) {
        out.push(ClipRepresentation::from_bytes(uti::PNG, png, None, None, true));
    }
    let mut text = None;
    if let Some(uni) = standard(entries, 13).and_then(|e| e.read_bytes()) {
        let t = utf16z(&uni);
        out.push(ClipRepresentation::from_text(&t, uti::PLAIN_TEXT, true));
        text = Some(t);
    }
    let url = match registered(entries, "UniformResourceLocatorW").and_then(|e| e.read_bytes()) {
        Some(u) => Some(utf16z(&u).trim().to_string()),
        None => text.as_deref().and_then(single_url),
    };
    if let Some(u) = url.filter(|u| !u.is_empty()) {
        out.push(ClipRepresentation::from_text(&u, uti::URL, true));
    }
    out
}

fn png_from(entries: &[CapturedEntry]) -> Option<Vec<u8>> {
    if let Some(png) = registered(entries, "PNG").and_then(|e| e.read_bytes())
        && png.len() > 8
        && png[0] == 0x89
        && &png[1..4] == b"PNG"
    {
        return Some(png.to_vec());
    }
    // prefer the DIB the owner provided; the synthesized one is a lossy conversion of it
    let mut dibs: Vec<&CapturedEntry> = [standard(entries, 17), standard(entries, 8)].into_iter().flatten().collect();
    dibs.sort_by_key(|e| e.desc.has_flag(dflags::SYNTHESIZED) as u8);
    for e in dibs {
        if let Some(p) = e.read_bytes().and_then(|b| super::image::dib_to_png(&b)) {
            return Some(p);
        }
    }
    None
}

pub fn utf16z(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let z = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..z])
}

pub fn single_url(t: &str) -> Option<String> {
    // no trimming: text with any whitespace stays text
    if t.is_empty() || t.encode_utf16().count() > 8192 || t.chars().any(char::is_whitespace) {
        return None;
    }
    let u = url::Url::parse(t).ok()?;
    let scheme = u.scheme();
    if !URL_SCHEMES.contains(&scheme) {
        return None;
    }
    t.to_ascii_lowercase().starts_with(&format!("{scheme}:")).then(|| t.to_string())
}

/// The Tetherly file drive is one: this process serves it, and opening it from here can deadlock.
pub type ExcludedRoots = Arc<std::sync::RwLock<Vec<PathBuf>>>;
type ExcludeLog = Arc<dyn Fn(&str) + Send + Sync>;
static EXCLUDED: Mutex<Option<(ExcludedRoots, ExcludeLog)>> = Mutex::new(None);

pub fn set_excluded_roots(v: Option<(ExcludedRoots, ExcludeLog)>) {
    *EXCLUDED.lock().unwrap_or_else(|e| e.into_inner()) = v;
}

pub fn is_excluded(path: &str) -> bool {
    let guard = EXCLUDED.lock().unwrap_or_else(|e| e.into_inner());
    let Some((roots, log)) = guard.as_ref() else { return false };
    let roots = roots.read().unwrap_or_else(|e| e.into_inner());
    let p = path.replace('/', "\\").to_lowercase();
    let p = p.strip_prefix(r"\\?\").unwrap_or(&p);
    let hit = roots.iter().any(|r| {
        let mut r = r.to_string_lossy().replace('/', "\\").to_lowercase();
        if !r.ends_with('\\') {
            r.push('\\');
        }
        p.starts_with(&r) || p == r.trim_end_matches('\\')
    });
    if hit {
        log(&format!("skipped a file on the phone's own drive: {path}"));
    }
    hit
}

pub fn file_items(entries: &[CapturedEntry], spill: &SpillStore) -> Vec<ClipItem> {
    let mut out = Vec::new();
    if let Some(drop) = standard(entries, 15).and_then(|e| e.read_bytes()) {
        for path in shell::parse_drop_files(&drop) {
            if is_excluded(&path) {
                continue;
            }
            let p = Path::new(&path);
            let Ok(md) = std::fs::metadata(p) else { continue };
            if !md.is_file() {
                continue;
            }
            let fname = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let name = shell::safe_file_name(&fname, "file");
            let full = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
            if let Ok(rep) = ClipRepresentation::from_file(shell::guess_uti(&name), &full, Some(name), None, true) {
                out.push(ClipItem::single(rep));
            }
        }
    }
    let fgd_w = registered(entries, "FileGroupDescriptorW").and_then(|e| e.read_bytes());
    let fgd_a = if fgd_w.is_none() { registered(entries, "FileGroupDescriptor").and_then(|e| e.read_bytes()) } else { None };
    let vfs = match (&fgd_w, &fgd_a) {
        (Some(w), _) => shell::parse_file_group_descriptor(w, true),
        (None, Some(a)) => shell::parse_file_group_descriptor(a, false),
        _ => Vec::new(),
    };
    for (i, vf) in vfs.iter().enumerate() {
        if vf.is_directory {
            continue;
        }
        let Some(c) =
            entries.iter().find(|e| e.ok() && e.desc.kind == WinFormatKind::Registered && e.desc.name == "FileContents" && e.desc.lindex == i as i32)
        else {
            continue;
        };
        let path = match &c.payload.path {
            Some(p) => p.clone(),
            None => {
                let p = spill.new_path();
                if std::fs::write(&p, c.payload.bytes.clone().unwrap_or_default()).is_err() {
                    continue;
                }
                p
            }
        };
        let name = shell::safe_file_name(&vf.name, &format!("file{}", i + 1));
        if let Ok(rep) = ClipRepresentation::from_file(shell::guess_uti(&name), &path, Some(name), None, true) {
            out.push(ClipItem::single(rep));
        }
    }
    out
}
