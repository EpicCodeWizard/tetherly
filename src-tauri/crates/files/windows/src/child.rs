//! The phone tester's child mount (`tetherly.exe --tool files-windows mount ..`): the volume
//! is served from its own process, because file I/O on a WinFsp volume from the process
//! that hosts it deadlocks. Stops on console events and on stdin closing (the parent's
//! stop signal), as the old standalone exe did.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tetherly_windows::{Ctx, StopToken};
use windows::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, GetStdHandle,
    STD_INPUT_HANDLE, SetConsoleCtrlHandler,
};
use windows::core::BOOL;

use crate::{api, folders, logf};

static STOP: OnceLock<StopToken> = OnceLock::new();
static DONE: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ctrl_handler(t: u32) -> BOOL {
    if [CTRL_C_EVENT, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT].contains(&t) {
        logf!("console control event {t}: unmounting");
        if let Some(s) = STOP.get() {
            s.stop();
        }
        if t >= CTRL_CLOSE_EVENT {
            // windows ends the process when this returns; give the unmount up to 4 s
            for _ in 0..40 {
                if DONE.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        return true.into();
    }
    false.into()
}

/// Stop on console events, and on stdin closing when stdin is a pipe (the supervisor's
/// stop signal). A console or NUL stdin is ignored.
pub fn install_stop_handlers(stop: &StopToken) {
    let _ = STOP.set(stop.clone());
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }
    let is_pipe = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.is_ok_and(|h| unsafe { GetFileType(h) } == FILE_TYPE_PIPE);
    if is_pipe {
        let stop = stop.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 256];
            let mut stdin = std::io::stdin();
            while matches!(stdin.read(&mut buf), Ok(n) if n > 0) {}
            logf!("stdin closed: stopping");
            stop.stop();
        });
    }
}

/// `args` are the `mount` arguments (without the `mount` word). Returns the old exe's code.
pub fn mount_main(args: &[String], ctx: Ctx) -> i32 {
    let log_dir = folders::log_dir();
    folders::ensure_directory(&log_dir);
    crate::crash::install(&log_dir, "tetherfs", &logging::file::TETHERFS);
    let opts = match api::Options::from_args(args) {
        Ok(o) => o,
        Err(e) => {
            ctx.err(&e);
            return 2;
        }
    };
    install_stop_handlers(&ctx.stop);
    let rc = api::run(opts, ctx);
    DONE.store(true, Ordering::SeqCst);
    rc
}
