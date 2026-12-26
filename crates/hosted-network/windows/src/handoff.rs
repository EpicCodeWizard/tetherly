//! How the name and passphrase reach the elevated netsh step without a command line: a file in
//! `%LOCALAPPDATA%\Tetherly\handoff`, named `hosted-network-<pid>-<token>.key`. The step's
//! arguments carry only the token (32 lowercase hex digits, checked on both sides and by the
//! elevated helper's allowlist); the child finds the file by it, reads it and deletes it. The
//! parent's guard deletes it in any case once its wait is over.
//!
//! The directory is per user (user, SYSTEM and Administrators only), and goes with the
//! uninstaller. With no `%LOCALAPPDATA%` the hand-over is refused: there is no fallback to the
//! shared temporary directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::Credentials;

const PREFIX: &str = "hosted-network-";
const SUFFIX: &str = ".key";

/// A file whose owner may still be waiting at its elevation prompt is never swept; one this old
/// is swept whatever its name says, in case its owner's process id has been reused.
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

pub fn dir() -> Option<PathBuf> {
    crate::data_dir().map(|d| d.join("handoff"))
}

/// Exactly 32 lowercase hex digits: the only thing about the hand-over on a command line.
pub fn valid_token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn new_token() -> String {
    rand::random::<[u8; 16]>().iter().map(|b| format!("{b:02x}")).collect()
}

/// The hand-over file, deleted when this is dropped: after the parent's wait whatever came of it,
/// on every early return, and on a panic.
pub struct HandoffFile {
    path: PathBuf,
    token: String,
}

impl HandoffFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for HandoffFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Write the credentials where the elevated child can read them and nobody else's command-line
/// listing can, under a name nothing else guesses that also names the process waiting on it.
pub fn write(dir: &Path, c: &Credentials) -> std::io::Result<HandoffFile> {
    std::fs::create_dir_all(dir)?;
    let token = new_token();
    let path = dir.join(format!("{PREFIX}{}-{token}{SUFFIX}", std::process::id()));
    let guard = HandoffFile { path, token };
    std::fs::write(guard.path(), serde_json::to_vec(c).map_err(std::io::Error::other)?)?;
    Ok(guard)
}

/// Find, read and delete the file [`write`] made for `token`. Deleted even when unreadable.
pub fn take(dir: &Path, token: &str) -> Result<Credentials, String> {
    if !valid_token(token) {
        return Err("not a hand-over token".into());
    }
    let want = format!("-{token}{SUFFIX}");
    let entries = std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let path = entries
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(PREFIX) && n.ends_with(&want) && owner(n).is_some())
        })
        .ok_or_else(|| format!("no hand-over file for this step in {}", dir.display()))?;
    let read = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    let bytes = read.map_err(|e| format!("could not read the hand-over file {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("the hand-over file is not valid: {e}"))
}

/// Delete hand-over files a crashed run left behind. A file whose owner is still running (an
/// elevation prompt still open) is left alone. Blocking; called at the feature's start and before
/// every hand-over.
pub fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = owner(&name.to_string_lossy()) else {
            continue;
        };
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE);
        if stale || !process_alive(pid) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The process a hand-over file belongs to, from its name.
fn owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    let (pid, token) = rest.split_once('-')?;
    valid_token(token).then_some(())?;
    pid.parse().ok()
}

fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    if pid == std::process::id() {
        return true;
    }
    // SAFETY: a query-only open of a process id; the handle is closed below.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut code = 0u32;
    // SAFETY: `handle` is the open process handle from above.
    let alive = unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok() && code == STILL_ACTIVE;
    // SAFETY: closed once, here.
    let _ = unsafe { CloseHandle(handle) };
    alive
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own for each test; the real one is under `%LOCALAPPDATA%\Tetherly`.
    fn test_dir() -> PathBuf {
        std::env::temp_dir().join(format!("tetherly-handoff-{}", new_token()))
    }

    fn creds() -> Credentials {
        Credentials { name: "Living Room".into(), password: "correct horse battery".into() }
    }

    #[test]
    fn tokens_are_32_lowercase_hex() {
        assert!(valid_token(&new_token()));
        assert!(!valid_token("ABABABABABABABABABABABABABABABAB"));
        assert!(!valid_token(r"..\..\..\..\..\..\..\..\..\..\.."));
        assert!(!valid_token(&"a".repeat(31)));
        assert!(!valid_token(&"a".repeat(33)));
        assert!(!valid_token(""));
    }

    #[test]
    fn the_credentials_travel_in_a_file_that_is_gone_once_read() {
        let dir = test_dir();
        let key = write(&dir, &creds()).expect("writable");
        let path = key.path().to_path_buf();
        // what goes on the command line names neither the passphrase nor the network
        assert!(!key.token().contains("correct") && !key.token().contains("Living"));
        assert!(valid_token(key.token()));
        assert_eq!(take(&dir, key.token()), Ok(creds()));
        assert!(!path.exists());
        assert!(take(&dir, key.token()).is_err());
        // another token finds nothing; a token that is not one is refused before any lookup
        let other = write(&dir, &creds()).expect("writable");
        assert!(take(&dir, &new_token()).is_err());
        assert!(take(&dir, "..\\x").is_err());
        assert!(other.path().exists());
        drop(other);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The parent's guard deletes the file whatever happened to the child: it never ran (UAC
    /// dismissed, launch failed), timed out, or died before reading.
    #[test]
    fn the_handoff_file_is_gone_once_the_parent_is_done_with_it() {
        let dir = test_dir();
        let key = write(&dir, &creds()).expect("writable");
        let path = key.path().to_path_buf();
        assert!(path.exists());
        assert!(path.starts_with(&dir));
        assert_eq!(owner(&path.file_name().unwrap().to_string_lossy()), Some(std::process::id()));
        drop(key);
        assert!(!path.exists());

        // an early return or a panic between write and launch drops it the same way
        let d = dir.clone();
        let path = std::panic::catch_unwind(move || {
            let key = write(&d, &creds()).expect("writable");
            let path = key.path().to_path_buf();
            std::panic::panic_any(path);
        })
        .unwrap_err()
        .downcast::<PathBuf>()
        .expect("the path");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A run that was killed before its guard could run leaves a file and the next sweep takes
    /// it; a file whose owner is still running (waiting at its elevation prompt) is left alone.
    #[test]
    fn the_sweep_takes_only_files_whose_owner_has_gone() {
        let dir = test_dir();
        std::fs::create_dir_all(&dir).expect("writable");
        let file_of = |pid: u32| {
            let f = dir.join(format!("{PREFIX}{pid}-{}{SUFFIX}", new_token()));
            std::fs::write(&f, "secret").expect("writable");
            f
        };
        let mut gone = std::process::Command::new("cmd").args(["/c", "exit"]).spawn().expect("cmd");
        let gone_pid = gone.id();
        gone.wait().expect("exited");
        drop(gone);
        let mut waiting =
            std::process::Command::new("cmd").args(["/c", "ping -n 30 127.0.0.1 >nul"]).spawn().expect("cmd");

        let crashed = file_of(gone_pid);
        let in_flight = file_of(waiting.id());
        let own = file_of(std::process::id());
        let other = dir.join("unrelated.txt");
        std::fs::write(&other, "keep").expect("writable");
        sweep(&dir);
        let _ = waiting.kill();
        let _ = waiting.wait();

        assert!(!crashed.exists(), "its owner is gone");
        assert!(in_flight.exists(), "its owner is still waiting on it");
        assert!(own.exists());
        assert!(other.exists(), "nothing but hand-over files is touched");
        let _ = std::fs::remove_dir_all(dir);
    }
}
