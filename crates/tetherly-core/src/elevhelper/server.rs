//! The elevated side: `tetherly.exe --tool elevated-helper --parent <pid> --boot <handle>`.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows::Win32::System::Pipes::PeekNamedPipe;
use windows::Win32::System::Threading::{
    GetCurrentProcess, INFINITE, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use super::proto::{self, Action, KEY_LEN, Reply, ServerAuth, Status};
use super::win::{self, Owned, Pipe};

/// How long the parent has to connect after the helper starts.
const FIRST_CLIENT: Duration = Duration::from_secs(60);
/// Wrong clients tolerated (logged and dropped) before the helper gives up.
const MAX_WRONG_CLIENTS: u32 = 4;
/// A request's body must follow its header within this.
const BODY: Duration = Duration::from_secs(5);
const REPLY_WRITE: Duration = Duration::from_secs(10);
/// The boot payload: the key, then the pipe's random token.
pub const BOOT_LEN: usize = KEY_LEN + 32;

pub const EXIT_ARGS: i32 = 3;
pub const EXIT_PARENT: i32 = 4;
pub const EXIT_BOOT: i32 = 5;
pub const EXIT_PIPE: i32 = 6;
pub const EXIT_NO_CLIENT: i32 = 7;
pub const EXIT_AUTH: i32 = 8;

/// `elevated-helper.log` in the logs folder; every line stamped and tagged with the pid.
pub struct Log {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Log {
    pub fn open() -> Log {
        let dir = win::logs_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("elevated-helper.log");
        // one session's worth, roughly: start over past 1 MB
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::remove_file(&path);
        }
        Log { path, lock: Mutex::new(()) }
    }

    pub fn line(&self, text: &str) {
        use std::io::Write;
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = writeln!(f, "{}.{:03} [{}] {text}", t.as_secs(), t.subsec_millis(), std::process::id());
        }
    }
}

struct Args {
    parent: u32,
    boot: usize,
}

fn parse_args(args: &[String]) -> Option<Args> {
    let [p, parent, b, boot] = args else { return None };
    if p != "--parent" || b != "--boot" {
        return None;
    }
    Some(Args { parent: parent.parse().ok().filter(|p| *p != 0)?, boot: boot.parse().ok().filter(|b| *b != 0)? })
}

/// Entry from `tool_mode`. Returns the exit code.
pub fn run(args: &[String]) -> i32 {
    // first: nothing loaded later may be unsigned, injected or generated
    let mitigations = win::apply_mitigations();
    let log = Log::open();
    log.line(&format!(
        "start (elevated: {}); mitigations: {}",
        tetherly_windows::elevate::is_elevated(),
        mitigations.join(", ")
    ));
    let Some(a) = parse_args(args) else {
        log.line("refused: bad arguments");
        return EXIT_ARGS;
    };
    let own = match win::own_image() {
        Ok(i) => i,
        Err(e) => {
            log.line(&format!("cannot read own image: {e}"));
            return EXIT_PARENT;
        }
    };
    // held for the whole session, so the parent's pid cannot be reused under us
    // SAFETY: owned below.
    let parent = match unsafe {
        OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, a.parent)
    } {
        Ok(h) => Owned(h),
        Err(e) => {
            log.line(&format!("refused: cannot open parent {}: {e}", a.parent));
            return EXIT_PARENT;
        }
    };
    match win::image_of(parent.0) {
        Ok(img) if win::same_image(&img, &own) => {}
        Ok(img) => {
            log.line(&format!("refused: parent {} is {}, not this exe", a.parent, String::from_utf16_lossy(&img)));
            return EXIT_PARENT;
        }
        Err(e) => {
            log.line(&format!("refused: parent {}: {e}", a.parent));
            return EXIT_PARENT;
        }
    }
    let boot = match read_boot(parent.0, a.boot) {
        Ok(b) => b,
        Err(e) => {
            log.line(&format!("refused: boot: {e}"));
            return EXIT_BOOT;
        }
    };
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&boot[..KEY_LEN]);
    let token = String::from_utf8_lossy(&boot[KEY_LEN..]).into_owned();
    if !proto::valid_pipe_token(&token) {
        log.line("refused: boot: bad pipe token");
        return EXIT_BOOT;
    }
    watch_parent(Owned(dup_self(parent.0)), a.parent);
    let pipe = match win::logon_sid().and_then(|sid| Pipe::create_server(&proto::pipe_name(&token), &win::pipe_sddl(&sid))) {
        Ok(p) => p,
        Err(e) => {
            log.line(&format!("cannot create the pipe: {e}"));
            return EXIT_PIPE;
        }
    };
    let expect = Expect { client_pid: a.parent, image: own };
    let code = serve(&pipe, key, &expect, FIRST_CLIENT, &|l| log.line(l), &|act| execute(act, &log));
    log.line(&format!("end ({code})"));
    code
}

/// A second handle to the parent for the watchdog thread.
fn dup_self(h: HANDLE) -> HANDLE {
    let mut out = HANDLE::default();
    // SAFETY: duplicating our own handle within our own process.
    unsafe {
        let me = GetCurrentProcess();
        let _ = DuplicateHandle(me, h, me, &mut out, 0, false, DUPLICATE_SAME_ACCESS);
    }
    out
}

/// Takes the boot pipe's read end out of the parent (closing it there) and reads the key and
/// pipe token. The value on the command line is only a handle number in the parent.
pub(crate) fn read_boot(parent: HANDLE, handle: usize) -> Result<[u8; BOOT_LEN], String> {
    let mut local = HANDLE::default();
    // SAFETY: `handle` is only interpreted inside the parent; we get our own copy or an error.
    unsafe {
        DuplicateHandle(
            parent,
            HANDLE(handle as *mut _),
            GetCurrentProcess(),
            &mut local,
            0,
            false,
            DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE,
        )
    }
    .map_err(|e| format!("DuplicateHandle: {e}"))?;
    let local = Owned(local);
    let mut avail = 0u32;
    // SAFETY: a pipe handle (any other kind fails here).
    unsafe { PeekNamedPipe(local.0, None, 0, None, Some(&mut avail), None) }.map_err(|e| format!("not a pipe: {e}"))?;
    if avail as usize != BOOT_LEN {
        return Err(format!("{avail} bytes, expected {BOOT_LEN}"));
    }
    let mut buf = [0u8; BOOT_LEN];
    // SAFETY: the handle stays open while the File lives; ManuallyDrop leaves closing to `local`.
    let mut f = std::mem::ManuallyDrop::new(unsafe {
        <std::fs::File as std::os::windows::io::FromRawHandle>::from_raw_handle(local.0.0)
    });
    f.read_exact(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

/// Exits this process the moment the parent ends, also in the middle of a step (the step's
/// own process then finishes on its own).
fn watch_parent(parent: Owned, pid: u32) {
    let _ = std::thread::Builder::new().name("parent-watch".into()).spawn(move || {
        // the whole handle, not its field (edition 2024 closures capture fields)
        let parent = parent;
        // SAFETY: a process handle with SYNCHRONIZE.
        unsafe { WaitForSingleObject(parent.0, INFINITE) };
        Log::open().line(&format!("parent {pid} exited: exiting"));
        std::process::exit(0);
    });
}

pub struct Expect {
    pub client_pid: u32,
    pub image: Vec<u16>,
}

/// Accepts exactly one client, the parent, then answers its requests until it leaves. Returns
/// the exit code.
pub fn serve(
    pipe: &Pipe,
    key: [u8; KEY_LEN],
    expect: &Expect,
    first_client: Duration,
    log: &dyn Fn(&str),
    exec: &dyn Fn(&Action) -> (Status, i32, String),
) -> i32 {
    let deadline = Instant::now() + first_client;
    let mut wrong = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let pid = match pipe.accept(Some(left)) {
            Ok(pid) => pid,
            Err(e) => {
                log(&format!("no client: {e}"));
                return EXIT_NO_CLIENT;
            }
        };
        let why = if pid != expect.client_pid {
            Some(format!("pid {pid} is not the parent {}", expect.client_pid))
        } else {
            match win::image_of_pid(pid) {
                Ok(img) if win::same_image(&img, &expect.image) => None,
                Ok(img) => Some(format!("pid {pid} runs {}", String::from_utf16_lossy(&img))),
                Err(e) => Some(format!("pid {pid}: {e}")),
            }
        };
        let Some(why) = why else {
            log(&format!("client {pid} accepted"));
            break;
        };
        log(&format!("rejected client: {why}"));
        pipe.disconnect();
        wrong += 1;
        if wrong >= MAX_WRONG_CLIENTS {
            log("too many wrong clients: exiting");
            return EXIT_NO_CLIENT;
        }
    }
    let mut auth = ServerAuth::new(key);
    loop {
        // between requests the parent may stay quiet for hours; its exit ends this process
        let payload = match pipe.read_frame(proto::MAX_REQUEST, None, BODY) {
            Ok(p) => p,
            Err(e) => {
                log(&format!("client gone: {e}"));
                return 0;
            }
        };
        let (counter, status, code, message) = match auth.accept(&payload) {
            Ok(req) => {
                log(&format!("request {}: {:?}", req.counter, req.action));
                let (status, code, message) = exec(&req.action);
                log(&format!("result {}: {status:?} {code} {}", req.counter, message.lines().last().unwrap_or("")));
                (req.counter, status, code, message)
            }
            Err((Some(counter), reject)) if !reject.fatal() => {
                log(&format!("request {counter} {reject}"));
                (counter, Status::Refused, -1, reject.to_string())
            }
            Err((_, reject)) => {
                log(&format!("closing the session: {reject}"));
                return EXIT_AUTH;
            }
        };
        let frame = auth.seal_reply(&Reply { v: proto::VERSION, counter, status, code, message });
        if let Err(e) = pipe.write_all(&frame, Some(REPLY_WRITE)) {
            log(&format!("cannot reply: {e}"));
            return 0;
        }
    }
}

/// Runs one step: this exe, the allowlisted arguments, the log in this process's own logs
/// folder, no window, ended at the action's timeout.
fn execute(action: &Action, log: &Log) -> (Status, i32, String) {
    if *action == (Action::Ping {}) {
        return (Status::Ran, 0, "pong".into());
    }
    let logs = win::logs_dir();
    let Some(args) = action.tool_args(&logs) else {
        return (Status::Refused, -1, "nothing to run".into());
    };
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return (Status::Failed, -1, format!("cannot find this exe: {e}")),
    };
    let log_file = action.log_name().map(|n| logs.join(n));
    if let Some(l) = &log_file {
        let _ = std::fs::remove_file(l);
        if matches!(action, Action::SetupBatch { .. }) {
            let _ = std::fs::remove_file(l.with_extension("json"));
        }
    }
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = match Command::new(&exe)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return (Status::Failed, -1, format!("cannot start the step: {e}")),
    };
    log.line(&format!("step pid {}", child.id()));
    let until = Instant::now() + action.timeout();
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(1),
            Ok(None) if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return (Status::TimedOut, -1, format!("the step ran past {} s", action.timeout().as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return (Status::Failed, -1, format!("waiting for the step: {e}")),
        }
    };
    let text = log_file.and_then(|l| std::fs::read_to_string(l).ok()).unwrap_or_default();
    (Status::Ran, code, proto::clip(text.trim(), proto::MAX_MESSAGE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_are_strict() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(parse_args(&s(&["--parent", "12", "--boot", "40"])).is_some());
        for bad in [
            s(&[]),
            s(&["--parent", "12"]),
            s(&["--parent", "0", "--boot", "40"]),
            s(&["--parent", "12", "--boot", "x"]),
            s(&["--boot", "40", "--parent", "12"]),
            s(&["--parent", "12", "--boot", "40", "--exe", "c:\\x.exe"]),
        ] {
            assert!(parse_args(&bad).is_none(), "{bad:?}");
        }
    }
}
