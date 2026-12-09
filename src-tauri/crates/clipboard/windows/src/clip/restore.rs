#![allow(clippy::missing_safety_doc)] // raw Win32 handle helpers; callers pass handles the clipboard just gave them
//! Writes a bundle to the clipboard with Win32, or via a live OLE IDataObject flushed only on dispose.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::GlobalSize;
use windows::Win32::System::Ole::*;
use windows::core::HSTRING;

use super::data_object::{OleFormat, RestoreDataObject};
use super::handles;
use super::restore_files;
use super::restore_plan::*;
use super::sta::{self, DelayedRender, StaThread};
use crate::core::*;

pub struct RestoreReport {
    pub set: Vec<String>,
    pub skipped: Vec<String>,
    pub mismatches: Vec<String>,
    pub elapsed: Duration,
}

type OpenFn = dyn Fn(HWND) -> bool + Send + Sync;
type OleSetFn = dyn Fn(Option<&IDataObject>) -> i32 + Send + Sync;

pub struct ClipboardRestore {
    thread: Arc<StaThread>,
    log: Option<Arc<dyn EventLog>>,
    root: PathBuf,
    sessions: Mutex<Vec<PathBuf>>,
    current: Mutex<Option<PathBuf>>,
    pub open_attempts: usize,
    pub open_fn: Box<OpenFn>,
    pub ole_set_fn: Box<OleSetFn>,
    pub sleep: Box<dyn Fn(u64) + Send + Sync>,
}

impl ClipboardRestore {
    pub fn new(thread: Arc<StaThread>, log: Option<Arc<dyn EventLog>>, root: Option<PathBuf>) -> Self {
        Self {
            thread,
            log,
            root: root.unwrap_or_else(restore_files::default_root),
            sessions: Mutex::new(Vec::new()),
            current: Mutex::new(None),
            open_attempts: DEFAULT_ATTEMPTS,
            open_fn: Box::new(|h| unsafe { OpenClipboard(Some(h)).is_ok() }),
            ole_set_fn: Box::new(|o| unsafe {
                match o {
                    Some(o) => OleSetClipboard(o),
                    None => OleSetClipboard(None::<&IDataObject>),
                }
                .err()
                .map(|e| e.code().0)
                .unwrap_or(0)
            }),
            sleep: Box::new(std_sleep),
        }
    }

    pub fn current_session_directory(&self) -> Option<PathBuf> {
        self.current.lock().unwrap().clone()
    }

    /// Must run on the STA thread.
    pub fn restore(&self, content: &ClipContent, o: &RestoreOptions) -> CbResult<RestoreReport> {
        if !self.thread.is_current_thread() {
            return Err(CbError::Other("restore must run on the clipboard thread".into()));
        }
        let sw = Instant::now();
        let session = self.root.join(restore_files::new_session_name());
        let file_dir = o.file_directory.clone().unwrap_or_else(|| session.clone());
        let mut plan = build(content, o, &file_dir, Some(&restore_files::existing));
        let mut set = Vec::new();
        let mut mismatches = plan.notes.clone();
        let mut used_session = false;

        let mut kept = Vec::new();
        for f in std::mem::take(&mut plan.files) {
            if f.reuse {
                kept.push(f);
                continue;
            }
            let r = (|| -> std::io::Result<()> {
                if let Some(parent) = f.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut src = f.payload.open_read()?;
                let mut dst = std::fs::OpenOptions::new().write(true).create_new(true).open(&f.path)?;
                std::io::copy(&mut src, &mut dst)?;
                Ok(())
            })();
            used_session |= o.file_directory.is_none();
            match r {
                Ok(()) => kept.push(f),
                Err(e) => mismatches.push(format!("file: could not be written ({:?})", e.kind())),
            }
        }
        plan.files = kept;
        if let Some(hd) = plan.hdrop {
            if plan.files.is_empty() {
                let hd_name = plan.entries[hd].name.clone();
                plan.entries.retain(|e| e.name != hd_name && e.name != PREFERRED_DROP_EFFECT);
                mismatches.push("CF_HDROP: no file could be written".into());
            } else {
                let paths: Vec<String> = plan.files.iter().map(|f| f.path.to_string_lossy().into_owned()).collect();
                plan.entries[hd].payload = RestorePayload::of_bytes(restore_files::build_hdrop(&paths));
            }
        }
        let use_ole = plan.use_ole;
        for e in plan.entries.iter_mut().filter(|e| e.payload.is_file_backed() && (e.delayed || use_ole)) {
            if e.payload.pin(&session.join("render")).is_ok() {
                used_session = true;
            }
        }
        if use_ole {
            self.set_ole(&plan, &mut set, &mut mismatches)?;
        } else {
            self.set_win32(&plan, &mut set, &mut mismatches)?;
        }
        if used_session {
            self.rotate_session(session);
        }
        let elapsed = sw.elapsed();
        if let Some(log) = &self.log {
            let mut ev = ClipEvent::new(
                "restore",
                format!(
                    "restore {}: set {}, skipped {}, mismatches {}",
                    if use_ole { "ole" } else { "win32" },
                    set.len(),
                    plan.skipped.len(),
                    mismatches.len()
                ),
            );
            ev.bytes = Some(plan.entries.iter().map(|e| e.payload.length).sum());
            ev.items = Some(content.items.len());
            ev.elapsed = Some(elapsed);
            ev.is_error = !mismatches.is_empty();
            log.write(ev);
            for m in &mismatches {
                log.write(ClipEvent::error("restore", format!("mismatch: {m}")));
            }
        }
        Ok(RestoreReport { set, skipped: plan.skipped, mismatches, elapsed })
    }

    fn resolve(e: &RestorePlanEntry) -> u32 {
        e.id.unwrap_or_else(|| unsafe { RegisterClipboardFormatW(&HSTRING::from(e.name.as_str())) })
    }

    fn open(&self) -> CbResult<()> {
        let hwnd = self.thread.owner_window();
        if retry_run(|| (self.open_fn)(hwnd), |ok| !*ok, self.open_attempts, &*self.sleep) {
            return Ok(());
        }
        Err(CbError::Busy(format!("Clipboard is busy ({})", unsafe { GetLastError().0 })))
    }

    fn set_win32(&self, plan: &RestorePlan, set: &mut Vec<String>, mismatches: &mut Vec<String>) -> CbResult<()> {
        let mut requested: Vec<(usize, u32)> = Vec::new();
        self.open()?;
        let r = (|| -> CbResult<()> {
            unsafe { EmptyClipboard() }.map_err(|_| CbError::Other(format!("EmptyClipboard failed ({})", unsafe { GetLastError().0 })))?;
            sta::set_ole_object(None);
            for (i, e) in plan.entries.iter().enumerate() {
                let id = Self::resolve(e);
                if id == 0 {
                    mismatches.push(format!("{}: could not register format", e.name));
                    continue;
                }
                if e.delayed {
                    unsafe {
                        let _ = SetClipboardData(id, None);
                    }
                    let (kind, payload) = (e.kind, e.payload.clone());
                    sta::add_delayed_render(
                        id,
                        DelayedRender {
                            create: Box::new(move || handles::create(kind, &payload)),
                            free: Box::new(move |h| handles::free(kind, h)),
                            owner_frees: kind == HandleKind::PrivateHGlobal,
                        },
                    );
                } else {
                    let h = handles::create(e.kind, &e.payload);
                    if h.0.is_null() {
                        mismatches.push(format!("{}: could not build handle", e.name));
                        continue;
                    }
                    if unsafe { SetClipboardData(id, Some(h)) }.is_err() {
                        handles::free(e.kind, h);
                        mismatches.push(format!("{}: SetClipboardData failed ({})", e.name, unsafe { GetLastError().0 }));
                        continue;
                    }
                    if e.kind == HandleKind::PrivateHGlobal {
                        sta::track_owner_freed(h);
                    }
                }
                requested.push((i, id));
                set.push(e.label());
            }
            Ok(())
        })();
        unsafe {
            let _ = CloseClipboard();
        }
        r?;
        let seq = unsafe { GetClipboardSequenceNumber() };
        self.verify_win32(plan, &requested, seq, mismatches);
        Ok(())
    }

    fn verify_win32(&self, plan: &RestorePlan, requested: &[(usize, u32)], seq: u32, mismatches: &mut Vec<String>) {
        if requested.is_empty() {
            return;
        }
        if self.open().is_err() {
            mismatches.push("verify: clipboard busy".into());
            return;
        }
        unsafe {
            if GetClipboardSequenceNumber() != seq {
                mismatches.push("verify: clipboard changed before verification".into());
            } else {
                let present = enum_formats();
                for &(i, id) in requested {
                    let e = &plan.entries[i];
                    if !present.contains(&id) {
                        mismatches.push(format!("{}: missing after restore", e.name));
                        continue;
                    }
                    if e.delayed || !matches!(e.kind, HandleKind::HGlobal | HandleKind::PrivateHGlobal) {
                        continue;
                    }
                    let size = match GetClipboardData(id) {
                        Ok(h) if !h.0.is_null() => GlobalSize(HGLOBAL(h.0)) as i64,
                        _ => -1,
                    };
                    if size != e.payload.length as i64 {
                        mismatches.push(format!("{}: size {size}, expected {}", e.name, e.payload.length));
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }

    fn set_ole(&self, plan: &RestorePlan, set: &mut Vec<String>, mismatches: &mut Vec<String>) -> CbResult<()> {
        let mut formats = Vec::new();
        for e in &plan.entries {
            let id = Self::resolve(e);
            if id == 0 || id > 0xFFFF {
                mismatches.push(format!("{}: could not register format", e.name));
                continue;
            }
            formats.push(OleFormat { format: id as u16, entry: e.clone() });
        }
        let obj: IDataObject = RestoreDataObject::new(formats.clone()).into();
        let hr = retry_run(|| (self.ole_set_fn)(Some(&obj)), |hr| is_busy(*hr), self.open_attempts, &*self.sleep);
        if hr != 0 {
            return Err(CbError::Busy(format!("OleSetClipboard failed (0x{hr:08X})")));
        }
        sta::set_ole_object(Some(obj.clone()));
        set.extend(formats.iter().map(|f| f.entry.label()));
        self.verify_ole(&obj, &formats, mismatches);
        Ok(())
    }

    // not OleGetClipboard: its wrapper can degrade to plain Win32 data while others hold the clipboard
    fn verify_ole(&self, obj: &IDataObject, formats: &[OleFormat], mismatches: &mut Vec<String>) {
        if unsafe { OleIsCurrentClipboard(obj) }.is_err() {
            mismatches.push("verify: data object is not on the clipboard".into());
            return;
        }
        if self.open().is_err() {
            mismatches.push("verify: clipboard busy".into());
            return;
        }
        let present = unsafe { enum_formats() };
        unsafe {
            let _ = CloseClipboard();
        }
        let mut seen = HashSet::new();
        for f in formats.iter().filter(|f| !present.contains(&(f.format as u32))) {
            if seen.insert(f.entry.name.clone()) {
                mismatches.push(format!("{}: not offered by the OLE clipboard", f.entry.name));
            }
        }
    }

    // keep the newest session (its files may be on the clipboard), delete older ones
    fn rotate_session(&self, session: PathBuf) {
        let mut s = self.sessions.lock().unwrap();
        for old in s.iter() {
            restore_files::try_delete(old);
        }
        s.retain(|p| p.exists());
        s.push(session.clone());
        *self.current.lock().unwrap() = Some(session);
    }

    pub fn dispose(&self) {
        let cur = self.current.lock().unwrap().clone();
        let mut s = self.sessions.lock().unwrap();
        for p in s.iter().filter(|p| Some(*p) != cur.as_ref()) {
            restore_files::try_delete(p);
        }
        if let Some(c) = cur {
            restore_files::try_delete(&c.join("render"));
        }
        s.clear();
    }
}

pub unsafe fn enum_formats() -> HashSet<u32> {
    let mut present = HashSet::new();
    let mut f = 0;
    loop {
        f = unsafe { EnumClipboardFormats(f) };
        if f == 0 {
            break;
        }
        present.insert(f);
    }
    present
}
