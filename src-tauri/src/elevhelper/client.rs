//! The unelevated side: starts the helper once (the session's one administrator prompt) and
//! sends it the app's admin steps.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use rand::RngCore;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{GetProcessId, WaitForSingleObject};

use super::proto::{self, Action, ClientAuth, KEY_LEN, Reply, Status};
use super::server::{BOOT_LEN, Log};
use super::win::{Owned, Pipe};

/// How long the started helper has to open its pipe.
const CONNECT: Duration = Duration::from_secs(30);
const WRITE: Duration = Duration::from_secs(10);

pub struct Session {
    pipe: Pipe,
    auth: ClientAuth,
    _helper: Owned,
}

enum State {
    /// Not started yet, or its prompt was declined (the next need asks again).
    Idle,
    Running(Session),
    /// Failed or refused: every later step prompts on its own, as before the helper.
    Gone,
}

/// Also orders the requests: the helper runs one at a time.
static STATE: Mutex<State> = Mutex::new(State::Idle);

pub enum Outcome {
    Ran(i32),
    Declined,
    /// Not run; the caller prompts for this step itself.
    Unavailable(String),
    /// Sent but not answered: it may have run, so it is not retried with a prompt.
    Error(String),
}

fn note(line: &str) {
    Log::open().line(&format!("parent: {line}"));
}

/// [`tetherly_windows::elevate::Broker`]: the steps on the helper's allowlist go to it.
pub fn broker(args: &[String]) -> Option<Result<u32, String>> {
    let action = Action::from_tool_args(args)?;
    match call(&action) {
        Outcome::Ran(code) => Some(Ok(code as u32)),
        Outcome::Declined => Some(Ok(tetherly_windows::elevate::DECLINED)),
        Outcome::Unavailable(why) => {
            note(&format!("{action:?}: prompting for it instead ({why})"));
            None
        }
        Outcome::Error(e) => Some(Err(e)),
    }
}

/// Starts the helper now, so the session's one prompt comes at app start and every later admin
/// step (pairing's phone and contacts setup, drivers, Retry admin) reuses it with no prompt.
pub fn start_now() -> Outcome {
    call(&Action::Ping {})
}

pub fn call(action: &Action) -> Outcome {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*st, State::Idle) {
        match launch() {
            Ok(Some(s)) => *st = State::Running(s),
            Ok(None) => return Outcome::Declined,
            Err(e) => {
                note(&format!("not started: {e}"));
                *st = State::Gone;
                return Outcome::Unavailable(e);
            }
        }
    }
    let State::Running(s) = &mut *st else {
        return Outcome::Unavailable("the elevated helper is not running".into());
    };
    let r = s.request(action, action.timeout() + Duration::from_secs(60));
    match r {
        Ok(Reply { status: Status::Ran, code, .. }) => Outcome::Ran(code),
        Ok(Reply { status: Status::TimedOut, message, .. }) => Outcome::Error(message),
        Ok(Reply { status, message, .. }) => Outcome::Unavailable(format!("{status:?}: {message}")),
        Err((sent, e)) => {
            note(&format!("session lost: {e}"));
            *st = State::Gone;
            if sent { Outcome::Error(format!("the elevated helper stopped: {e}")) } else { Outcome::Unavailable(e) }
        }
    }
}

impl Session {
    /// `Err((sent, why))`: `sent` once the request may have reached the helper.
    fn request(&mut self, action: &Action, timeout: Duration) -> Result<Reply, (bool, String)> {
        let (counter, frame) = self.auth.seal_request(action);
        self.pipe.write_all(&frame, Some(WRITE)).map_err(|e| (false, format!("write: {e}")))?;
        let payload = self.pipe.read_frame(proto::MAX_REPLY, Some(timeout), WRITE).map_err(|e| (true, format!("read: {e}")))?;
        self.auth.open_reply(&payload, counter).map_err(|e| (true, e.to_string()))
    }

    /// Connects to `name`, checks the server is `helper_pid`, and pings it.
    pub fn connect(name: &str, key: [u8; KEY_LEN], helper: Owned, deadline: Instant) -> Result<Session, String> {
        let helper_pid = unsafe { GetProcessId(helper.0) };
        let pipe = loop {
            match Pipe::open_client(name) {
                Ok(p) => break p,
                Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() || e.code() == ERROR_PIPE_BUSY.to_hresult() => {}
                Err(e) => return Err(format!("open the pipe: {e}")),
            }
            // SAFETY: a process handle with SYNCHRONIZE.
            if !helper.0.is_invalid() && unsafe { WaitForSingleObject(helper.0, 0) } == WAIT_OBJECT_0 {
                return Err("the helper exited before opening its pipe".into());
            }
            if Instant::now() >= deadline {
                return Err("the helper did not open its pipe".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let server = pipe.server_pid()?;
        if server != helper_pid {
            return Err(format!("the pipe is served by pid {server}, not the helper {helper_pid}"));
        }
        let mut s = Session { pipe, auth: ClientAuth::new(key), _helper: helper };
        match s.request(&Action::Ping {}, Duration::from_secs(10)) {
            Ok(Reply { status: Status::Ran, .. }) => Ok(s),
            Ok(r) => Err(format!("ping: {:?} {}", r.status, r.message)),
            Err((_, e)) => Err(format!("ping: {e}")),
        }
    }
}

/// A random key and pipe token, written into a fresh anonymous pipe whose read end only the
/// helper takes (by handle number, out of this process).
pub fn boot_pipe() -> Result<([u8; KEY_LEN], String, HANDLE), String> {
    let mut key = [0u8; KEY_LEN];
    let mut tok = [0u8; 16];
    rand::rngs::OsRng.try_fill_bytes(&mut key).map_err(|e| format!("random: {e}"))?;
    rand::rngs::OsRng.try_fill_bytes(&mut tok).map_err(|e| format!("random: {e}"))?;
    let token = proto::hex(&tok);
    let mut payload = Vec::with_capacity(BOOT_LEN);
    payload.extend_from_slice(&key);
    payload.extend_from_slice(token.as_bytes());
    let (mut r, mut w) = (HANDLE::default(), HANDLE::default());
    // SAFETY: not inheritable (no security attributes); the write end is closed below.
    unsafe { CreatePipe(&mut r, &mut w, None, BOOT_LEN as u32) }.map_err(|e| format!("CreatePipe: {e}"))?;
    let w = Owned(w);
    let mut n = 0u32;
    // SAFETY: a fresh pipe with room for the payload.
    if let Err(e) = unsafe { WriteFile(w.0, Some(&payload), Some(&mut n), None) } {
        drop(Owned(r));
        return Err(format!("write the boot pipe: {e}"));
    }
    if n as usize != BOOT_LEN {
        drop(Owned(r));
        return Err("short write to the boot pipe".into());
    }
    Ok((key, token, r))
}

/// The one prompt. `Ok(None)`: declined.
fn launch() -> Result<Option<Session>, String> {
    let (key, token, boot) = boot_pipe()?;
    let args = vec![
        crate::TOOL_ARG.to_string(),
        super::VERB.to_string(),
        "--parent".to_string(),
        std::process::id().to_string(),
        "--boot".to_string(),
        (boot.0 as usize).to_string(),
    ];
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this exe: {e}"));
    let started = exe.and_then(|exe| tetherly_windows::elevate::start_elevated(&exe, &args));
    let helper = match started {
        Ok(Some(h)) => Owned(h),
        Ok(None) => {
            drop(Owned(boot));
            return Ok(None);
        }
        Err(e) => {
            drop(Owned(boot));
            return Err(e);
        }
    };
    // the boot handle now belongs to the helper (it closes it here when it takes it): never
    // closed on this side, as its number may be reused once the helper took it
    note(&format!("helper {} started", unsafe { GetProcessId(helper.0) }));
    Session::connect(&proto::pipe_name(&token), key, helper, Instant::now() + CONNECT).map(Some)
}
