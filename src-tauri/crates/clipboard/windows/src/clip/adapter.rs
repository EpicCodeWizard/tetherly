//! ClipboardAdapter over the real clipboard, all on one STA thread: OpenClipboard(NULL) does not serialize threads.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::System::DataExchange::{GetClipboardOwner, GetClipboardSequenceNumber};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use super::capture::{self, CaptureOptions, CaptureResult};
use super::restore::{ClipboardRestore, RestoreReport};
use super::restore_files;
use super::restore_plan::RestoreOptions;
use super::sta::StaThread;
use crate::core::*;

pub const STALE_AGE: Duration = Duration::from_secs(24 * 3600);

/// Covers a 12 MP picture, the DIB twins Windows synthesizes and its PNG.
pub const EAGER_DEFAULT_LIMIT: u64 = 128 * 1024 * 1024;
/// Apps often write their formats in more than one open/close; wait for the burst to end.
const EAGER_SETTLE: Duration = Duration::from_millis(20);

struct Cached {
    seq: u32,
    content: ClipContent,
}

#[derive(Default)]
struct Eager {
    limit: AtomicU64,
    cache: tokio::sync::Mutex<Option<Cached>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    retired: Mutex<Vec<PathBuf>>,
    hits: AtomicU64,
    captures: AtomicU64,
    cpus: Mutex<Option<Vec<u32>>>,
}

pub struct WindowsClipboardAdapter {
    thread: Arc<StaThread>,
    restore: Arc<ClipboardRestore>,
    capture_options: CaptureOptions,
    restore_options: RestoreOptions,
    pub last_restore: Mutex<Option<(usize, usize, usize)>>,
    disposed: AtomicBool,
    eager: Eager,
}

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl WindowsClipboardAdapter {
    pub fn new(capture_options: CaptureOptions, restore_options: RestoreOptions, log: Option<Arc<dyn EventLog>>) -> CbResult<Self> {
        let removed = restore_files::cleanup_stale(&restore_files::default_root(), STALE_AGE, None);
        if removed > 0
            && let Some(l) = &log
        {
            l.write(ClipEvent::new("clipboard", format!("removed {removed} stale received dirs")));
        }
        let thread = StaThread::start("ClipBridge clipboard STA")?;
        let restore = Arc::new(ClipboardRestore::new(thread.clone(), log, None));
        Ok(Self {
            thread,
            restore,
            capture_options,
            restore_options,
            last_restore: Mutex::new(None),
            disposed: AtomicBool::new(false),
            eager: Eager::default(),
        })
    }

    pub fn thread(&self) -> &Arc<StaThread> {
        &self.thread
    }

    pub fn restore_engine(&self) -> &Arc<ClipboardRestore> {
        &self.restore
    }

    pub fn enable_eager(self: &Arc<Self>, limit: u64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        if limit == 0 || self.eager.task.lock().unwrap().is_some() {
            return;
        }
        self.eager.limit.store(limit, Ordering::SeqCst);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let listen = self.thread.invoke(move || {
            super::sta::set_update_listener(Some(Box::new(move || {
                let _ = tx.send(());
            })))
        });
        if listen.is_err() {
            return;
        }
        let weak = Arc::downgrade(self);
        let task = rt.spawn(async move {
            // what is on the clipboard already counts as a change
            let mut pending = true;
            loop {
                if !pending && rx.recv().await.is_none() {
                    return;
                }
                pending = false;
                loop {
                    tokio::select! {
                        m = rx.recv() => if m.is_none() { return },
                        _ = tokio::time::sleep(EAGER_SETTLE) => break,
                    }
                }
                let Some(me) = weak.upgrade() else { return };
                me.eager_capture().await;
            }
        });
        *self.eager.task.lock().unwrap() = Some(task);
    }

    pub fn set_eager_cpus(&self, ids: Vec<u32>) {
        *self.eager.cpus.lock().unwrap() = Some(ids);
    }

    pub fn eager_hits(&self) -> u64 {
        self.eager.hits.load(Ordering::SeqCst)
    }

    pub fn eager_captures(&self) -> u64 {
        self.eager.captures.load(Ordering::SeqCst)
    }

    async fn eager_capture(&self) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let seq = unsafe { GetClipboardSequenceNumber() };
        let mut g = self.eager.cache.lock().await;
        if g.as_ref().is_some_and(|c| c.seq == seq) {
            return;
        }
        if let Some(old) = g.take() {
            self.retire(&old.content);
        }
        self.sweep_retired();
        // content this process wrote (a transfer from the phone) is read on request
        if owned_by_this_process() {
            return;
        }
        let limit = self.eager.limit.load(Ordering::SeqCst);
        let mut o = self.capture_options.clone();
        o.max_total_bytes = o.max_total_bytes.min(limit);
        let base = o.spill_directory.clone().unwrap_or_else(capture::default_spill_root);
        o.spill_directory = Some(base.join(format!("eager-{}", &new_guid_hex()[..12])));
        o.cpus = self.eager.cpus.lock().unwrap().clone().unwrap_or_else(super::placement::background);
        match self.capture_with(o).await {
            Ok(r) if !r.budget_hit && r.sequence_number == unsafe { GetClipboardSequenceNumber() } => {
                self.eager.captures.fetch_add(1, Ordering::SeqCst);
                *g = Some(Cached { seq: r.sequence_number, content: r.content });
            }
            Ok(r) => self.retire(&r.content),
            Err(_) => {}
        }
    }

    fn retire(&self, c: &ClipContent) {
        let mut dirs: Vec<PathBuf> = backing_paths(c).iter().filter_map(|p| p.parent().map(|d| d.to_path_buf())).collect();
        dirs.sort();
        dirs.dedup();
        let eager = dirs.into_iter().filter(|d| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with("eager-")));
        self.eager.retired.lock().unwrap().extend(eager);
    }

    fn sweep_retired(&self) {
        self.eager.retired.lock().unwrap().retain(|d| std::fs::remove_dir_all(d).is_err() && d.exists());
    }

    async fn cached(&self) -> Option<ClipContent> {
        if self.eager.task.lock().unwrap().is_none() {
            return None;
        }
        // wait for a capture already running for this change instead of starting another
        let g = self.eager.cache.lock().await;
        let c = g.as_ref()?;
        if c.seq != unsafe { GetClipboardSequenceNumber() } {
            return None;
        }
        self.eager.hits.fetch_add(1, Ordering::SeqCst);
        Some(c.content.clone())
    }

    pub async fn capture(&self) -> CbResult<CaptureResult> {
        self.capture_with(self.capture_options.clone()).await
    }

    async fn capture_with(&self, o: CaptureOptions) -> CbResult<CaptureResult> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(CbError::Other("clipboard adapter disposed".into()));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = CancelOnDrop(cancel.clone());
        let r = self.thread.invoke_async(move || capture::capture(&o, &cancel)).await?;
        std::mem::forget(guard);
        r
    }

    pub async fn restore_content(&self, content: ClipContent) -> CbResult<RestoreReport> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(CbError::Other("clipboard adapter disposed".into()));
        }
        let r = self.restore.clone();
        let o = self.restore_options.clone();
        let rep = self.thread.invoke_async(move || r.restore(&content, &o)).await??;
        *self.last_restore.lock().unwrap() = Some((rep.set.len(), rep.skipped.len(), rep.mismatches.len()));
        Ok(rep)
    }

    pub fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(t) = self.eager.task.lock().unwrap().take() {
            t.abort();
        }
        self.thread.dispose();
        self.restore.dispose();
        if let Ok(mut g) = self.eager.cache.try_lock()
            && let Some(old) = g.take()
        {
            self.retire(&old.content);
        }
        self.sweep_retired();
    }
}

impl Drop for WindowsClipboardAdapter {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl ClipboardAdapter for WindowsClipboardAdapter {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        Box::pin(async move {
            if let Some(c) = self.cached().await {
                return Ok(c);
            }
            Ok(self.capture().await?.content)
        })
    }

    fn write(&self, content: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            self.restore_content(content).await?;
            Ok(())
        })
    }
}

fn owned_by_this_process() -> bool {
    unsafe {
        let Ok(owner) = GetClipboardOwner() else { return false };
        let mut pid = 0u32;
        GetWindowThreadProcessId(owner, Some(&mut pid));
        pid == std::process::id()
    }
}
