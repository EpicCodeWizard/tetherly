//! In-process API: what `camera.exe` does, as functions the host exe calls on its own threads.

use crate::log::{self, Sink};
use crate::{app, install};
use camera_ipc::names;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tetherly_windows::Ctx;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex};

pub use crate::options::{
    BoundaryMode, CopyMode, GpuWait, InstallArgs, Keepalive, Options, PhoneProfile, PhoneTestArgs,
};

/// Exit code when another receiver already holds `Local\Camerafy.Instance`.
pub const EXIT_ALREADY_RUNNING: i32 = 5;

/// Which cameras `run` creates (`--cams`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Cams {
    #[default]
    Both,
    Ds,
    Mf,
}

impl Options {
    /// The camera command's flags (without the program name), as `camera.exe` takes them.
    pub fn from_args(args: &[String]) -> Result<Options, String> {
        let it = std::iter::once("camera".to_string()).chain(args.iter().cloned());
        match crate::options::parse_from(it) {
            Ok(crate::options::Parsed::Run(o)) => Ok(o),
            Ok(_) => Err("not the camera command (install, uninstall and phone-test have their own functions)".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn cams(&self) -> Cams {
        match (self.no_ds, self.no_mf) {
            (false, true) => Cams::Ds,
            (true, false) => Cams::Mf,
            _ => Cams::Both,
        }
    }

    pub fn set_cams(&mut self, c: Cams) {
        (self.no_ds, self.no_mf) = match c {
            Cams::Both => (false, false),
            Cams::Ds => (false, true),
            Cams::Mf => (true, false),
        };
    }
}

/// `Local\Camerafy.Instance`, owned by the calling thread until dropped.
struct Instance(HANDLE);

impl Instance {
    fn take() -> Option<Instance> {
        let n = names::wide(&names::instance_mutex());
        unsafe {
            let h = CreateMutexW(None, true, windows::core::PCWSTR(n.as_ptr())).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Instance(h))
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// COM (MTA) for the calling thread, undone only if this call initialised it.
struct Com(bool);

impl Com {
    fn mta() -> Com {
        use windows::Win32::System::Com::*;
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

fn drain_hot_events() {
    for r in &log::EVENTS {
        while r.pop().is_some() {}
    }
}

/// Holds `Local\Camerafy.Instance`, routes logs to `sink`, resets the stop flag and runs `f` on
/// an MTA thread (the self test and bench in tetherly-tests run through it too).
pub fn guarded(sink: Sink, verbose: bool, f: impl FnOnce() -> i32) -> i32 {
    // mutex first: a refused call must not touch the running call's stop flag or sink
    let Some(_inst) = Instance::take() else {
        let _scope = log::route(sink);
        error!(
            "another camerafy.exe or camera.exe (camera, --self-test or --bench) is already running in this session"
        );
        return EXIT_ALREADY_RUNNING;
    };
    let _scope = log::begin(sink);
    logging::console::CAMERA.verbose.store(verbose, Ordering::Relaxed);
    let _com = Com::mta();
    drain_hot_events();
    f()
}

/// `f` with its logs captured; Ok(log) on exit code 0. `mutex` takes the instance mutex.
pub fn captured(verbose: bool, mutex: bool, f: impl FnOnce() -> i32) -> Result<String, String> {
    let buf = Arc::new(Mutex::new(String::new()));
    let code = if mutex {
        guarded(Sink::Buffer(buf.clone()), verbose, f)
    } else {
        let _scope = log::route(Sink::Buffer(buf.clone()));
        let _com = Com::mta();
        f()
    };
    let text = std::mem::take(&mut *buf.lock().unwrap_or_else(|e| e.into_inner()));
    if code == 0 {
        Ok(text)
    } else {
        Err(format!("exit {code}\n{text}"))
    }
}

/// Streams until `ctx.stop` fires (or `--duration`); returns the exit code (0, 1, 3, 4 or 5).
pub fn run(opts: Options, ctx: Ctx) -> i32 {
    let v = opts.verbose;
    guarded(Sink::Host(ctx), v, || app::run_camera(&opts))
}

/// `--verify-no-network`: runs the camera 10 s and lists every socket; 0 pass, 4 violation.
pub fn verify_no_network_with(mut opts: Options, ctx: Ctx) -> i32 {
    opts.verify_no_network = true;
    run(opts, ctx)
}

/// `--verify-no-network`; Ok(log) on pass.
pub fn verify_no_network(mut opts: Options) -> Result<String, String> {
    opts.verify_no_network = true;
    let v = opts.verbose;
    captured(v, true, || app::run_camera(&opts))
}

/// Live shared GPU devices and shared-memory views; waits up to 2 s for a release in progress.
pub fn live_objects() -> (u64, u64) {
    gpu::wait_released(std::time::Duration::from_secs(2));
    (
        gpu::live_devices() as u64,
        crate::publisher::LIVE_VIEWS.load(Ordering::SeqCst),
    )
}

/// `--list-devices` with logs through `ctx`.
pub fn list_devices_with(ctx: Ctx) -> i32 {
    let _scope = log::route(Sink::Host(ctx));
    app::list_devices_cmd()
}

/// `--list-devices`: one line per device (`udid DeviceID n USB "name"`).
pub fn list_devices() -> Result<String, String> {
    captured(false, false, app::list_devices_cmd)
}

/// `camera install` with logs through `ctx`; the exit code.
pub fn install_with(args: &InstallArgs, ctx: Ctx) -> i32 {
    let _scope = log::route(Sink::Host(ctx));
    install::install(args)
}

/// `camera uninstall` with logs through `ctx`; the exit code.
pub fn uninstall_with(args: &InstallArgs, ctx: Ctx) -> i32 {
    let _scope = log::route(Sink::Host(ctx));
    install::uninstall(args)
}

/// `camera install` (elevated): copies and registers the camera DLLs.
pub fn install(args: &InstallArgs) -> Result<String, String> {
    captured(false, false, || install::install(args))
}

/// `camera uninstall` (elevated). Ok(log).
pub fn uninstall(args: &InstallArgs) -> Result<String, String> {
    captured(false, false, || install::uninstall(args))
}
