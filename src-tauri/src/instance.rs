//! One app instance per user session, signalled through named kernel objects (no listener).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::{PCWSTR, w};

const MUTEX: PCWSTR = w!("Local\\Tetherly.App.v1");
const SHOW: PCWSTR = w!("Local\\Tetherly.Show.v1");
const QUIT: PCWSTR = w!("Local\\Tetherly.Quit.v1");
/// A phone link: the number waits in telurl's request file.
const DIAL: PCWSTR = w!("Local\\Tetherly.Dial.v1");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Show,
    Quit,
    Dial,
}

/// Never closed: they live as long as the process.
pub struct Signals {
    _mutex: isize,
    show: isize,
    quit: isize,
    dial: isize,
}

pub enum Claim {
    Primary(Signals),
    Secondary,
}

fn h(v: isize) -> HANDLE {
    HANDLE(v as *mut core::ffi::c_void)
}

pub fn claim() -> Claim {
    unsafe {
        let m = match CreateMutexW(None, false, MUTEX) {
            Ok(m) => m,
            // cannot tell: behave as the only instance
            Err(_) => {
                return Claim::Primary(Signals {
                    _mutex: 0,
                    show: 0,
                    quit: 0,
                    dial: 0,
                });
            }
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(m);
            return Claim::Secondary;
        }
        let show = CreateEventW(None, false, false, SHOW)
            .map(|e| e.0 as isize)
            .unwrap_or(0);
        let quit = CreateEventW(None, false, false, QUIT)
            .map(|e| e.0 as isize)
            .unwrap_or(0);
        let dial = CreateEventW(None, false, false, DIAL)
            .map(|e| e.0 as isize)
            .unwrap_or(0);
        Claim::Primary(Signals {
            _mutex: m.0 as isize,
            show,
            quit,
            dial,
        })
    }
}

fn signal(name: PCWSTR) -> bool {
    // the first instance creates its events just after the mutex
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        unsafe {
            if let Ok(e) = OpenEventW(EVENT_MODIFY_STATE, false, name) {
                let ok = SetEvent(e).is_ok();
                let _ = CloseHandle(e);
                return ok;
            }
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn signal_show() -> bool {
    signal(SHOW)
}

pub fn signal_quit() -> bool {
    signal(QUIT)
}

pub fn signal_dial() -> bool {
    signal(DIAL)
}

pub fn spawn_listener(signals: Signals, f: impl Fn(Request) + Send + 'static) {
    if signals.show == 0 || signals.quit == 0 {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("instance".into())
        .spawn(move || {
            let mut handles = vec![h(signals.show), h(signals.quit)];
            if signals.dial != 0 {
                handles.push(h(signals.dial));
            }
            loop {
                let r = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                match r.0.wrapping_sub(WAIT_OBJECT_0.0) {
                    0 => f(Request::Show),
                    1 => f(Request::Quit),
                    2 => f(Request::Dial),
                    _ => break,
                }
            }
        });
}

/// `%LOCALAPPDATA%\Tetherly\background.txt`: rows `--background` starts without `--start`.
pub fn background_list_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("background.txt")
}

/// One row id per line; blank lines and lines starting with `#` are skipped.
pub fn load_background_list(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save_background_list(path: &Path, rows: &[String]) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut text = String::from("# Rows tetherly.exe --background starts, one per line.\n");
        for r in rows {
            text.push_str(r);
            text.push('\n');
        }
        std::fs::write(path, text)
    }

    #[test]
    fn background_list_round_trips() {
        let p = std::env::temp_dir().join(format!("tetherly-bg-{}.txt", std::process::id()));
        save_background_list(&p, &["camera".into(), "microphone".into()]).unwrap();
        assert_eq!(
            load_background_list(&p),
            vec!["camera".to_string(), "microphone".to_string()]
        );
        let _ = std::fs::remove_file(&p);
        assert!(load_background_list(&p).is_empty());
    }
}
