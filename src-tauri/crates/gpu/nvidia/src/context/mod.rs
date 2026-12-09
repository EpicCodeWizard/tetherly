//! One CUDA context, one GPU keepalive and per-user streams for every feature in the process.
//! The context lives on a thread this crate owns and is destroyed with the last [`Gpu`] handle.
//!
//! ```ignore
//! let gpu = gpu_nvidia::Gpu::acquire(&gpu_nvidia::ContextOptions::default())?; // shared, ref counted
//! let stream = gpu.stream(gpu_nvidia::StreamPriority::Highest)?;               // this user's own
//! let ka = gpu.keepalive(gpu_nvidia::KeepaliveConfig::new("mirror", KeepaliveMode::Yield));
//! ka.note_picture();                       // per picture: keeps the clocks up while video flows
//! { let _cur = gpu.push(); /* CUDA calls on this thread */ }                    // pops on drop
//! ```
//!
//! Never set, push or destroy the shared context directly, and never leave it current on a
//! thread you do not own.

mod keepalive;
mod vendor;

pub use vendor::{VENDOR_ID, VENDOR_NAME, h264_decode, hevc_decode, probe};

use crate::cuda::{self, CUcontext, CUdevice, CUstream, CUDA_SUCCESS};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How the context waits in blocking calls. The first user's choice wins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sched {
    /// The waiting thread sleeps.
    #[default]
    BlockingSync,
    /// The waiting thread spins in the driver.
    Spin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContextOptions {
    /// CUDA device ordinal. One shared context per ordinal.
    pub ordinal: u32,
    pub sched: Sched,
}

/// How the keepalive holds the clocks up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeepaliveMode {
    /// One sleeping warp that exits within about 8 us when any user starts a frame.
    Yield,
    /// Two queued 50 ms sleeping one-warp kernels (never yields).
    Kernel,
    /// Device-to-device copies of 32 MB on a copy engine.
    Copy,
    /// 32 MB memsets.
    Memset,
}

impl KeepaliveMode {
    pub fn name(self) -> &'static str {
        match self {
            KeepaliveMode::Yield => "yield",
            KeepaliveMode::Kernel => "kernel",
            KeepaliveMode::Copy => "copy",
            KeepaliveMode::Memset => "memset",
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeepaliveConfig {
    pub name: String,
    pub mode: KeepaliveMode,
    /// Hold the clocks up before this user's first picture. False: only within 2 s of a picture.
    pub warm_before_first_picture: bool,
}

impl KeepaliveConfig {
    pub fn new(name: &str, mode: KeepaliveMode) -> Self {
        KeepaliveConfig {
            name: name.to_string(),
            mode,
            warm_before_first_picture: true,
        }
    }
}

/// No picture for this long: the user no longer needs the clocks.
pub const IDLE_AFTER: Duration = Duration::from_secs(2);

/// How long the last release waits for the destroy; it then finishes on the owner thread.
pub const RELEASE_WAIT: Duration = Duration::from_millis(500);

fn now_ns() -> u64 {
    static ANCHOR: OnceLock<Instant> = OnceLock::new();
    let a = *ANCHOR.get_or_init(Instant::now);
    Instant::now().duration_since(a).as_nanos() as u64 + 1
}

#[derive(Debug)]
enum Phase {
    Starting,
    Ready,
    Failed(String),
    TearingDown,
    Gone,
}

pub(crate) struct State {
    phase: Phase,
    refs: usize,
    users: Vec<Arc<UserShared>>,
    users_gen: u64,
    setup_done: bool,
    setup_report: String,
    sched: Sched,
    created_ms: f64,
}

pub(crate) struct Slot {
    ordinal: u32,
    state: Mutex<State>,
    cv: Condvar,
    ctx: AtomicPtr<c_void>,
    dev: AtomicI32,
    /// Pinned, device-mapped yield flag; null until set up.
    flag: AtomicPtr<u32>,
    /// Frames in flight, all users.
    inflight: AtomicI32,
    /// Users inside `Gpu::quiesce`: the keepalive launches nothing meanwhile.
    quiet: AtomicI32,
    /// Pinned flag the kernel-mode launches poll: 1 while `quiet` > 0.
    abort: AtomicPtr<u32>,
}

unsafe impl Send for Slot {}
unsafe impl Sync for Slot {}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn frame_begin(&self) {
        self.inflight.fetch_add(1, Ordering::AcqRel);
        let f = self.flag.load(Ordering::Acquire);
        if !f.is_null() {
            unsafe { f.write_volatile(1) };
        }
    }

    #[inline]
    fn frame_end(&self) {
        if self.inflight.fetch_sub(1, Ordering::AcqRel) == 1 {
            let f = self.flag.load(Ordering::Acquire);
            if f.is_null() {
                return;
            }
            unsafe { f.write_volatile(0) };
            // a racing frame_begin: the flag must be 1 whenever frames are in flight
            if self.inflight.load(Ordering::Acquire) != 0 {
                unsafe { f.write_volatile(1) };
            }
            keepalive::wake(f);
        }
    }
}

static SLOTS: Mutex<Vec<Arc<Slot>>> = Mutex::new(Vec::new());
static LIVE: AtomicUsize = AtomicUsize::new(0);
static CREATED: AtomicU64 = AtomicU64::new(0);

fn slots() -> MutexGuard<'static, Vec<Arc<Slot>>> {
    SLOTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn finished(s: &Slot) -> bool {
    matches!(s.lock().phase, Phase::Gone | Phase::Failed(_))
}

/// Shared contexts that exist right now (0 or 1 per GPU ordinal).
pub fn live_contexts() -> usize {
    LIVE.load(Ordering::SeqCst)
}

pub fn contexts_created() -> u64 {
    CREATED.load(Ordering::SeqCst)
}

/// Waits until every shared context has been destroyed. False on timeout.
pub fn wait_released(timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    loop {
        {
            let mut s = slots();
            s.retain(|x| !finished(x));
            if s.is_empty() && live_contexts() == 0 {
                return true;
            }
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A counted reference to the shared context for one GPU. Dropping the last one destroys it,
/// waiting at most [`RELEASE_WAIT`].
pub struct Gpu {
    slot: Arc<Slot>,
}

impl Gpu {
    /// The shared context for `o.ordinal`, created on first use. Blocks until it exists.
    pub fn acquire(o: &ContextOptions) -> Result<Gpu, String> {
        cuda::load()?;
        loop {
            let slot = {
                let mut all = slots();
                all.retain(|x| !finished(x));
                let found = all.iter().find(|s| s.ordinal == o.ordinal).cloned();
                if let Some(s) = found {
                    let mut st = s.lock();
                    if matches!(st.phase, Phase::TearingDown) {
                        drop(st);
                        drop(all);
                        let mut st = s.lock();
                        while !matches!(st.phase, Phase::Gone | Phase::Failed(_)) {
                            st = s.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        continue;
                    }
                    st.refs += 1;
                    drop(st);
                    s
                } else {
                    let s = Arc::new(Slot {
                        ordinal: o.ordinal,
                        state: Mutex::new(State {
                            phase: Phase::Starting,
                            refs: 1,
                            users: Vec::new(),
                            users_gen: 0,
                            setup_done: false,
                            setup_report: String::new(),
                            sched: o.sched,
                            created_ms: 0.0,
                        }),
                        cv: Condvar::new(),
                        ctx: AtomicPtr::new(std::ptr::null_mut()),
                        dev: AtomicI32::new(0),
                        flag: AtomicPtr::new(std::ptr::null_mut()),
                        inflight: AtomicI32::new(0),
                        quiet: AtomicI32::new(0),
                        abort: AtomicPtr::new(std::ptr::null_mut()),
                    });
                    let s2 = s.clone();
                    let sched = o.sched;
                    let spawned = std::thread::Builder::new()
                        .name("gpu-shared".into())
                        .spawn(move || owner(s2, sched));
                    if let Err(e) = spawned {
                        return Err(format!("gpu-shared owner thread: {e}"));
                    }
                    all.push(s.clone());
                    s
                }
            };
            let mut st = slot.lock();
            while matches!(st.phase, Phase::Starting) {
                st = slot.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if let Phase::Failed(e) = &st.phase {
                let e = e.clone();
                st.refs -= 1;
                return Err(e);
            }
            drop(st);
            return Ok(Gpu { slot });
        }
    }

    pub fn context(&self) -> CUcontext {
        self.slot.ctx.load(Ordering::Acquire)
    }

    pub fn device(&self) -> CUdevice {
        self.slot.dev.load(Ordering::Acquire)
    }

    pub fn ordinal(&self) -> u32 {
        self.slot.ordinal
    }

    /// The scheduling the context was created with (the first user's choice).
    pub fn sched(&self) -> Sched {
        self.slot.lock().sched
    }

    /// Milliseconds the context creation took (0 for a context that already existed).
    pub fn created_ms(&self) -> f64 {
        self.slot.lock().created_ms
    }

    /// Makes the context current on this thread until the guard drops (push / pop).
    pub fn push(&self) -> Pushed<'_> {
        unsafe { (cuda::api().cuCtxPushCurrent)(self.context()) };
        Pushed {
            _gpu: PhantomData,
            _thread: PhantomData,
        }
    }

    /// Makes the context current on this thread until the guard drops. Keeps the context alive.
    pub fn bind_thread(&self) -> Bound {
        let a = cuda::api();
        let mut prev: CUcontext = std::ptr::null_mut();
        unsafe {
            (a.cuCtxGetCurrent)(&mut prev);
            (a.cuCtxSetCurrent)(self.context());
        }
        Bound {
            gpu: self.clone(),
            prev,
            _thread: PhantomData,
        }
    }

    /// Binds the context with no guard. Only on a thread that holds a [`CurrentScope`], and
    /// only while the caller keeps this `Gpu` alive.
    pub fn make_current(&self) {
        unsafe { (cuda::api().cuCtxSetCurrent)(self.context()) };
    }

    /// The context's stream priority range (least, greatest).
    pub fn stream_priority_range(&self) -> (i32, i32) {
        let _p = self.push();
        let (mut least, mut greatest) = (0, 0);
        unsafe { (cuda::api().cuCtxGetStreamPriorityRange)(&mut least, &mut greatest) };
        (least, greatest)
    }

    /// A non-blocking stream owned by the caller.
    pub fn stream(&self, priority: StreamPriority) -> Result<Stream, String> {
        let (least, greatest) = self.stream_priority_range();
        let prio = match priority {
            StreamPriority::Lowest => least,
            StreamPriority::Default => 0,
            StreamPriority::Highest => greatest,
        };
        let _p = self.push();
        let mut s: CUstream = std::ptr::null_mut();
        cuda::ok_name(
            unsafe {
                (cuda::api().cuStreamCreateWithPriority)(&mut s, cuda::CU_STREAM_NON_BLOCKING, prio)
            },
            "cuStreamCreateWithPriority",
        )?;
        Ok(Stream {
            raw: s,
            priority: prio,
            gpu: self.clone(),
        })
    }

    /// Joins the keepalive. Dropping the user leaves it without waiting on the GPU.
    pub fn keepalive(&self, cfg: KeepaliveConfig) -> KeepaliveUser {
        let u = Arc::new(UserShared {
            name: cfg.name,
            mode: cfg.mode,
            warm_first: cfg.warm_before_first_picture,
            last_pic_ns: AtomicU64::new(0),
            inflight: AtomicI32::new(0),
            left: AtomicBool::new(false),
            done_fence: OnceLock::new(),
            done_value: AtomicU64::new(0),
        });
        let mut st = self.slot.lock();
        st.users.push(u.clone());
        st.users_gen += 1;
        drop(st);
        self.slot.cv.notify_all();
        KeepaliveUser {
            u,
            gpu: self.clone(),
        }
    }

    /// Keeps the keepalive off the GPU until the guard drops. Hold it while destroying decoders:
    /// `cuvidDestroyDecoder` waits for the whole context to go idle (1.2 to 2.5 s without this).
    pub fn quiesce(&self) -> Quiet {
        let s = &self.slot;
        s.quiet.fetch_add(1, Ordering::AcqRel);
        let a = s.abort.load(Ordering::Acquire);
        if !a.is_null() {
            unsafe { a.write_volatile(1) };
        }
        s.frame_begin();
        Quiet { gpu: self.clone() }
    }

    /// Waits for the keepalive's one-time setup and returns its report. None on timeout.
    pub fn wait_setup(&self, timeout: Duration) -> Option<String> {
        let end = Instant::now() + timeout;
        let mut st = self.slot.lock();
        while !st.setup_done {
            let now = Instant::now();
            if now >= end {
                return None;
            }
            st = self
                .slot
                .cv
                .wait_timeout(st, end - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        Some(st.setup_report.clone())
    }

    /// The keepalive's users and the mode it would run now, for a status line.
    pub fn keepalive_status(&self) -> String {
        let st = self.slot.lock();
        let names: Vec<String> = st
            .users
            .iter()
            .map(|u| format!("{} ({})", u.name, u.mode.name()))
            .collect();
        format!(
            "{} user(s){}{}",
            names.len(),
            if names.is_empty() { "" } else { ": " },
            names.join(", ")
        )
    }
}

impl Clone for Gpu {
    fn clone(&self) -> Self {
        self.slot.lock().refs += 1;
        Gpu {
            slot: self.slot.clone(),
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        let mut st = self.slot.lock();
        st.refs -= 1;
        if st.refs > 0 {
            return;
        }
        self.slot.cv.notify_all();
        let end = Instant::now() + RELEASE_WAIT;
        while st.refs == 0 && !matches!(st.phase, Phase::Gone | Phase::Failed(_)) {
            let now = Instant::now();
            if now >= end {
                break;
            }
            st = self
                .slot
                .cv
                .wait_timeout(st, end - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl std::fmt::Debug for Gpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Gpu(ordinal {}, context {:p})",
            self.slot.ordinal,
            self.context()
        )
    }
}

pub struct Quiet {
    gpu: Gpu,
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let s = &self.gpu.slot;
        s.frame_end();
        if s.quiet.fetch_sub(1, Ordering::AcqRel) == 1 {
            let a = s.abort.load(Ordering::Acquire);
            if !a.is_null() {
                unsafe { a.write_volatile(0) };
            }
            // a quiesce that began in between keeps the flag up
            if s.quiet.load(Ordering::Acquire) != 0 && !a.is_null() {
                unsafe { a.write_volatile(1) };
            }
        }
    }
}

/// From [`Gpu::push`]: pops the context when dropped, on the same thread.
pub struct Pushed<'a> {
    _gpu: PhantomData<&'a Gpu>,
    _thread: PhantomData<*const ()>,
}

impl Drop for Pushed<'_> {
    fn drop(&mut self) {
        let mut x: CUcontext = std::ptr::null_mut();
        unsafe { (cuda::api().cuCtxPopCurrent)(&mut x) };
    }
}

/// From [`Gpu::bind_thread`]: unbinds when dropped, on the same thread.
pub struct Bound {
    gpu: Gpu,
    prev: CUcontext,
    _thread: PhantomData<*const ()>,
}

impl Drop for Bound {
    fn drop(&mut self) {
        let a = cuda::api();
        let ctx = self.gpu.context();
        let mut cur: CUcontext = std::ptr::null_mut();
        unsafe {
            (a.cuCtxGetCurrent)(&mut cur);
            if cur == ctx {
                let back = if self.prev == ctx {
                    std::ptr::null_mut()
                } else {
                    self.prev
                };
                (a.cuCtxSetCurrent)(back);
            }
        }
    }
}

/// Clears this thread's current CUDA context when dropped. Required by [`Gpu::make_current`].
pub struct CurrentScope {
    _thread: PhantomData<*const ()>,
}

pub fn current_scope() -> CurrentScope {
    CurrentScope {
        _thread: PhantomData,
    }
}

impl Drop for CurrentScope {
    fn drop(&mut self) {
        if let Ok(a) = cuda::load() {
            let mut cur: CUcontext = std::ptr::null_mut();
            unsafe {
                if (a.cuCtxGetCurrent)(&mut cur) == CUDA_SUCCESS && !cur.is_null() {
                    (a.cuCtxSetCurrent)(std::ptr::null_mut());
                }
            }
        }
    }
}

/// True if this thread has a current CUDA context (any).
pub fn thread_has_context() -> bool {
    let Ok(a) = cuda::load() else { return false };
    let mut cur: CUcontext = std::ptr::null_mut();
    unsafe { (a.cuCtxGetCurrent)(&mut cur) == CUDA_SUCCESS && !cur.is_null() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamPriority {
    Lowest,
    Default,
    Highest,
}

/// A user's own non-blocking stream. Keeps the context alive until dropped.
pub struct Stream {
    raw: CUstream,
    priority: i32,
    gpu: Gpu,
}

unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl Stream {
    pub fn raw(&self) -> CUstream {
        self.raw
    }
    pub fn priority(&self) -> i32 {
        self.priority
    }
    /// cuStreamSynchronize (the context need not be current).
    pub fn synchronize(&self) -> cuda::CUresult {
        unsafe { (cuda::api().cuStreamSynchronize)(self.raw) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _p = self.gpu.push();
        unsafe { (cuda::api().cuStreamDestroy)(self.raw) };
    }
}

/// ID3D11Fence methods are free-threaded, so the keepalive thread may read it.
pub(crate) struct SendFence(pub(crate) windows::Win32::Graphics::Direct3D11::ID3D11Fence);
unsafe impl Send for SendFence {}
unsafe impl Sync for SendFence {}

pub(crate) struct UserShared {
    name: String,
    mode: KeepaliveMode,
    warm_first: bool,
    last_pic_ns: AtomicU64,
    inflight: AtomicI32,
    left: AtomicBool,
    done_fence: OnceLock<SendFence>,
    done_value: AtomicU64,
}

impl UserShared {
    fn active(&self, now: u64) -> bool {
        let last = self.last_pic_ns.load(Ordering::Relaxed);
        if last == 0 {
            self.warm_first
        } else {
            now.saturating_sub(last) <= IDLE_AFTER.as_nanos() as u64
        }
    }
}

/// One feature's membership in the keepalive. Hot-path calls are a few atomics.
pub struct KeepaliveUser {
    u: Arc<UserShared>,
    gpu: Gpu,
}

impl KeepaliveUser {
    /// A picture was submitted: the user needs the clocks for the next 2 s.
    #[inline]
    pub fn note_picture(&self) {
        self.u.last_pic_ns.store(now_ns(), Ordering::Relaxed);
    }

    /// A frame's GPU work starts: the yield keepalive steps aside until [`frame_end`](Self::frame_end).
    #[inline]
    pub fn frame_begin(&self) {
        if self.u.left.load(Ordering::Relaxed) {
            return;
        }
        self.u.inflight.fetch_add(1, Ordering::AcqRel);
        self.gpu.slot.frame_begin();
    }

    #[inline]
    pub fn frame_end(&self) {
        if self.u.left.load(Ordering::Relaxed) {
            return;
        }
        if self.u.inflight.fetch_sub(1, Ordering::AcqRel) <= 0 {
            self.u.inflight.fetch_add(1, Ordering::AcqRel);
            return;
        }
        self.gpu.slot.frame_end();
    }

    /// The yield keepalive waits for this fence to reach the last
    /// [`note_gpu_work`](Self::note_gpu_work) value before relaunching. Set once.
    pub fn set_done_fence(&self, f: windows::Win32::Graphics::Direct3D11::ID3D11Fence) {
        let _ = self.u.done_fence.set(SendFence(f));
    }

    #[inline]
    pub fn note_gpu_work(&self, v: u64) {
        self.u.done_value.store(v, Ordering::Release);
    }

    /// Leaves the keepalive now (also done on drop). Frames still bracketed are released.
    pub fn leave(&self) {
        if self.u.left.swap(true, Ordering::AcqRel) {
            return;
        }
        let slot = &self.gpu.slot;
        let mut st = slot.lock();
        st.users.retain(|x| !Arc::ptr_eq(x, &self.u));
        st.users_gen += 1;
        drop(st);
        let n = self.u.inflight.swap(0, Ordering::AcqRel);
        for _ in 0..n.max(0) {
            slot.frame_end();
        }
        slot.cv.notify_all();
    }

    pub fn gpu(&self) -> &Gpu {
        &self.gpu
    }
}

impl Drop for KeepaliveUser {
    fn drop(&mut self) {
        self.leave();
    }
}

fn owner(slot: Arc<Slot>, sched: Sched) {
    let a = cuda::api();
    let t0 = Instant::now();
    let created = (|| -> Result<(CUcontext, CUdevice), String> {
        unsafe {
            cuda::ok_name((a.cuInit)(0), "cuInit")?;
            let mut count = 0;
            (a.cuDeviceGetCount)(&mut count);
            if slot.ordinal as i32 >= count {
                return Err(format!(
                    "GPU ordinal {} out of range ({count} CUDA devices)",
                    slot.ordinal
                ));
            }
            let mut dev = 0;
            cuda::ok_name(
                (a.cuDeviceGet)(&mut dev, slot.ordinal as i32),
                "cuDeviceGet",
            )?;
            let flags = match sched {
                Sched::BlockingSync => cuda::CU_CTX_SCHED_BLOCKING_SYNC,
                Sched::Spin => cuda::CU_CTX_SCHED_SPIN,
            };
            let mut ctx: CUcontext = std::ptr::null_mut();
            cuda::ok_name((a.cuCtxCreate)(&mut ctx, flags, dev), "cuCtxCreate")?;
            Ok((ctx, dev))
        }
    })();
    let (ctx, dev) = match created {
        Ok(v) => v,
        Err(e) => {
            let mut st = slot.lock();
            st.phase = Phase::Failed(e);
            st.setup_done = true;
            drop(st);
            slot.cv.notify_all();
            slots().retain(|x| !Arc::ptr_eq(x, &slot));
            return;
        }
    };
    LIVE.fetch_add(1, Ordering::SeqCst);
    CREATED.fetch_add(1, Ordering::SeqCst);
    slot.ctx.store(ctx, Ordering::Release);
    slot.dev.store(dev, Ordering::Release);
    {
        let mut st = slot.lock();
        st.phase = Phase::Ready;
        st.created_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }
    slot.cv.notify_all();

    let t1 = Instant::now();
    let mut ka = keepalive::Ka::setup(&slot);
    {
        let mut st = slot.lock();
        st.setup_done = true;
        st.setup_report = format!(
            "{} ({:.0} ms)",
            ka.report(),
            t1.elapsed().as_secs_f64() * 1000.0
        );
    }
    slot.cv.notify_all();
    keepalive::lower_thread_priority();

    let mut users: Vec<Arc<UserShared>> = Vec::new();
    let mut gen = u64::MAX;
    loop {
        {
            let mut st = slot.lock();
            if st.refs == 0 {
                st.phase = Phase::TearingDown;
                break;
            }
            if st.users_gen != gen {
                gen = st.users_gen;
                users = st.users.clone();
            }
        }
        if let Some(d) = ka.step(&slot, &users) {
            let st = slot.lock();
            if st.refs > 0 && st.users_gen == gen {
                let _ = slot.cv.wait_timeout(st, d);
            }
        }
    }
    drop(users);
    ka.teardown(&slot);
    unsafe { (a.cuCtxDestroy)(ctx) };
    slot.ctx.store(std::ptr::null_mut(), Ordering::Release);
    LIVE.fetch_sub(1, Ordering::SeqCst);
    slot.lock().phase = Phase::Gone;
    slot.cv.notify_all();
    slots().retain(|x| !Arc::ptr_eq(x, &slot));
}

static WARM: Mutex<Option<Gpu>> = Mutex::new(None);

/// Creates the shared context, loads nvcuvid.dll and finishes the keepalive setup; the returned
/// hold keeps it all. Blocks for hundreds of ms on a cold driver: call it on a background thread.
pub fn warm(o: &ContextOptions) -> Result<(Gpu, String), String> {
    let t0 = Instant::now();
    let g = Gpu::acquire(o)?;
    let ctx_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cuvid = cuda::load_nvcuvid().map(|_| ());
    let setup = g
        .wait_setup(Duration::from_secs(30))
        .unwrap_or_else(|| "keepalive setup still running".into());
    let text = format!(
        "GPU warm: context {:.0} ms{}, nvcuvid {}, keepalive {}; total {:.0} ms",
        ctx_ms,
        if g.created_ms() == 0.0 {
            " (already there)"
        } else {
            ""
        },
        match cuvid {
            Ok(()) => "loaded".to_string(),
            Err(e) => e,
        },
        setup,
        t0.elapsed().as_secs_f64() * 1000.0
    );
    Ok((g, text))
}

/// [`warm`] with the default options, the hold kept by this crate until [`release_warm`].
pub fn warm_process() -> Result<String, String> {
    if WARM.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        return Ok("GPU warm: already held".into());
    }
    let (g, text) = warm(&ContextOptions::default())?;
    let mut w = WARM.lock().unwrap_or_else(|e| e.into_inner());
    if w.is_none() {
        *w = Some(g);
    }
    Ok(text)
}

/// Drops the hold [`warm_process`] took. True if a hold was released.
pub fn release_warm() -> bool {
    let g = WARM.lock().unwrap_or_else(|e| e.into_inner()).take();
    g.is_some()
}
