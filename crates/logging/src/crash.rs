//! Last-chance record of a hard fault: the exception code and address go to a [`StampedLog`]
//! and a minidump goes next to it (`<dump_dir>\<prefix>-crash-YYYYMMDD-HHMMSS.dmp`). One per
//! process.

use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE};
use windows::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, MINIDUMP_EXCEPTION_INFORMATION, MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithThreadInfo,
    MiniDumpWriteDump, SetUnhandledExceptionFilter,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId};
use windows::core::HSTRING;

use crate::file::StampedLog;

static DUMP_DIR: OnceLock<String> = OnceLock::new();
static PREFIX: OnceLock<String> = OnceLock::new();
static LOG: OnceLock<&'static StampedLog> = OnceLock::new();
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

unsafe extern "system" fn crash_filter(ep: *const EXCEPTION_POINTERS) -> i32 {
    let t = unsafe { GetLocalTime() };
    let path = format!(
        "{}\\{}-crash-{:04}{:02}{:02}-{:02}{:02}{:02}.dmp",
        DUMP_DIR.get().map(String::as_str).unwrap_or("."),
        PREFIX.get().map(String::as_str).unwrap_or("crash"),
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond
    );
    unsafe {
        if let Ok(f) = CreateFileW(
            &HSTRING::from(path.as_str()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let mei = MINIDUMP_EXCEPTION_INFORMATION {
                ThreadId: GetCurrentThreadId(),
                ExceptionPointers: ep as *mut _,
                ClientPointers: false.into(),
            };
            let _ = MiniDumpWriteDump(
                GetCurrentProcess(),
                GetCurrentProcessId(),
                f,
                MiniDumpWithThreadInfo | MiniDumpWithIndirectlyReferencedMemory,
                Some(&mei),
                None,
                None,
            );
            let _ = CloseHandle(f);
        }
        let rec = &*(*ep).ExceptionRecord;
        if let Some(log) = LOG.get() {
            crate::logf!(log; "CRASH: exception 0x{:08X} at {:p}, dump {}", rec.ExceptionCode.0 as u32, rec.ExceptionAddress, path);
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// Writes `log`'s CRASH lines and `<prefix>-crash-*.dmp` dumps into `dump_dir`.
pub fn install(dump_dir: &str, prefix: &str, log: &'static StampedLog) {
    let _ = DUMP_DIR.set(dump_dir.to_string());
    let _ = PREFIX.set(prefix.to_string());
    let _ = LOG.set(log);
    unsafe {
        SetUnhandledExceptionFilter(Some(crash_filter));
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crate::logf!(log; "CRASH: panic: {info}");
        prev(info);
    }));
}
