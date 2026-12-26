// The section and the instance mutex have session-wide names: tests that create either hold
// `section()`.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use windows_mic::Win32::Foundation::{CloseHandle, HANDLE};
use windows_mic::Win32::System::Threading::{
    CreateMutexW, INFINITE, ReleaseMutex, WaitForSingleObject,
};
use windows_mic::core::w;

static SECTION: Mutex<()> = Mutex::new(());

/// In-process lock plus a named mutex for the other test binaries running side by side.
pub struct Section {
    mutex: HANDLE,
    _local: MutexGuard<'static, ()>,
}

pub fn section() -> Section {
    let local = SECTION.lock().unwrap_or_else(|e| e.into_inner());
    let mutex = unsafe { CreateMutexW(None, false, w!("Local\\ContinuityMicrophone.Tests")) }
        .expect("test mutex");
    // WAIT_ABANDONED (a test process died holding it) still hands us ownership
    unsafe { WaitForSingleObject(mutex, INFINITE) };
    Section {
        mutex,
        _local: local,
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.mutex);
            let _ = CloseHandle(self.mutex);
        }
    }
}

/// A file of microphone-windows' native DirectShow build (native/ds_filter/build.cmd).
pub fn native(arch: &str, file: &str) -> Option<PathBuf> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../microphone/windows/native/ds_filter/build")
        .join(arch)
        .join("Release")
        .join(file);
    p.exists().then_some(p)
}
