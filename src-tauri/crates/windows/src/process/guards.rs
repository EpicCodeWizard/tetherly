//! The process-wide settings features share, each behind its key in the reference-counted table:
//! HIGH priority class (never REALTIME, never restored to it), power throttling (EcoQoS) off,
//! the D3DKMT GPU scheduling class HIGH, a power request that keeps the system (and display)
//! awake, a 1 ms timer and a working-set floor. The power plan and power mode are never changed;
//! the active plan is only read.
//!
//! The raw setters take a process handle, so the same code serves this process and another one
//! boosted on our behalf (Apple's usbmux service, the Frame Server).

use super::{GPU_PRIORITY, KEEP_AWAKE, POWER_THROTTLING, PRIORITY_CLASS, Shared, WORKING_SET, shared};
use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HLOCAL, LocalFree};
use windows::Win32::System::Threading::*;
use windows::core::{GUID, PCSTR, PCWSTR, w};

struct SendHandle(isize);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

/// EcoQoS execution speed and timer coalescing off (`off`), or control back to Windows.
pub fn set_throttling(h: HANDLE, off: bool) -> bool {
    set_throttling_mask(
        h,
        if off {
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
        } else {
            0
        },
    )
}

/// The control bits given, state bits clear: those kinds of throttling never apply.
pub fn set_throttling_mask(h: HANDLE, control: u32) -> bool {
    let st = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control,
        StateMask: 0,
    };
    unsafe {
        SetProcessInformation(
            h,
            ProcessPowerThrottling,
            &st as *const _ as *const c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok()
    }
}

/// A class worth restoring: a run killed before it restored can leave REALTIME behind, and 0 is
/// a failed read; both become NORMAL.
pub fn restorable_class(old: u32) -> u32 {
    if old == REALTIME_PRIORITY_CLASS.0 || old == 0 {
        NORMAL_PRIORITY_CLASS.0
    } else {
        old
    }
}

pub(super) fn high_priority() -> (bool, impl FnOnce() + Send + 'static) {
    unsafe {
        let old = restorable_class(GetPriorityClass(GetCurrentProcess()));
        // HIGH is the ceiling; REALTIME is never used
        let ok = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS).is_ok();
        (ok, move || {
            let _ = SetPriorityClass(GetCurrentProcess(), PROCESS_CREATION_FLAGS(old));
        })
    }
}

pub(super) fn throttling_off() -> (bool, impl FnOnce() + Send + 'static) {
    let me = || unsafe { GetCurrentProcess() };
    (set_throttling(me(), true), move || {
        set_throttling(me(), false);
    })
}

pub(super) fn timer_1ms() -> (bool, impl FnOnce() + Send + 'static) {
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    let ok = unsafe { timeBeginPeriod(1) } == 0;
    (ok, move || {
        if ok {
            unsafe { timeEndPeriod(1) };
        }
    })
}

/// A power request with `why` as its reason; the display too with `display`. It belongs to the
/// process, not the thread that took the key.
pub(super) fn keep_awake(why: &str, display: bool) -> (bool, impl FnOnce() + Send + 'static) {
    use windows::Win32::System::Power::*;
    let mut text: Vec<u16> = why.encode_utf16().chain(std::iter::once(0)).collect();
    let ctx = REASON_CONTEXT {
        Version: 0,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 {
            SimpleReasonString: windows::core::PWSTR(text.as_mut_ptr()),
        },
    };
    let h = unsafe { PowerCreateRequest(&ctx) }.ok();
    let ok = h.is_some_and(|h| unsafe {
        PowerSetRequest(h, PowerRequestSystemRequired).is_ok()
            && (!display || PowerSetRequest(h, PowerRequestDisplayRequired).is_ok())
    });
    let hh = SendHandle(h.map(|h| h.0 as isize).unwrap_or(0));
    (ok, move || {
        let hh = hh;
        if hh.0 != 0 {
            let h = HANDLE(hh.0 as *mut c_void);
            unsafe {
                let _ = PowerClearRequest(h, PowerRequestSystemRequired);
                if display {
                    let _ = PowerClearRequest(h, PowerRequestDisplayRequired);
                }
                let _ = CloseHandle(h);
            }
        }
    })
}

/// HIGH priority class for this process while held. Value: whether it was applied.
pub fn priority_class_guard() -> (Shared, bool) {
    let (g, v) = shared(PRIORITY_CLASS, high_priority);
    (g, *v)
}

/// Power throttling off for this process while held.
pub fn throttling_guard() -> (Shared, bool) {
    let (g, v) = shared(POWER_THROTTLING, throttling_off);
    (g, *v)
}

/// The system (and with `display` the display) kept awake while held.
pub fn keep_awake_guard(why: &str, display: bool) -> (Shared, bool) {
    let why = why.to_string();
    let (g, v) = shared(KEEP_AWAKE, move || keep_awake(&why, display));
    (g, *v)
}

/// A soft working-set floor (`flags`: the QUOTA_LIMITS_HARDWS_* bits); the old limits come back
/// when the last holder goes. Value: Err(Win32 error) when it was refused.
pub fn working_set_guard(min: usize, max: usize, flags: u32) -> (Shared, Result<(), u32>) {
    let (g, v) = shared(WORKING_SET, move || unsafe {
        use windows::Win32::System::Memory::*;
        let (mut mn, mut mx, mut fl) = (0usize, 0usize, 0u32);
        let had = GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut mn, &mut mx, &mut fl).as_bool();
        let r = SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, max, SETPROCESSWORKINGSETSIZEEX_FLAGS(flags))
            .map_err(|_| GetLastError().0);
        (r, move || {
            if had {
                let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), mn, mx, SETPROCESSWORKINGSETSIZEEX_FLAGS(fl));
            }
        })
    });
    (g, *v)
}

type SetGpuPri = unsafe extern "system" fn(HANDLE, i32) -> i32;
type GetGpuPri = unsafe extern "system" fn(HANDLE, *mut i32) -> i32;

fn gdi_proc(name: &'static [u8]) -> Option<usize> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    unsafe {
        let m = LoadLibraryExW(w!("gdi32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        GetProcAddress(m, PCSTR(name.as_ptr())).map(|f| f as usize)
    }
}

fn gpu_set_fn() -> Option<SetGpuPri> {
    static F: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    F.get_or_init(|| gdi_proc(b"D3DKMTSetProcessSchedulingPriorityClass\0"))
        .map(|p| unsafe { std::mem::transmute::<usize, SetGpuPri>(p) })
}

fn gpu_get_fn() -> Option<GetGpuPri> {
    static F: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    F.get_or_init(|| gdi_proc(b"D3DKMTGetProcessSchedulingPriorityClass\0"))
        .map(|p| unsafe { std::mem::transmute::<usize, GetGpuPri>(p) })
}

/// The process's D3DKMT scheduling class (0 IDLE .. 5 REALTIME), None if it cannot be read.
pub fn gpu_priority_of(process: HANDLE) -> Option<i32> {
    let f = gpu_get_fn()?;
    let mut c = -1;
    (unsafe { f(process, &mut c) } >= 0).then_some(c)
}

pub fn set_gpu_class(process: HANDLE, class: i32) -> bool {
    gpu_set_fn().is_some_and(|f| unsafe { f(process, class) } >= 0)
}

/// D3DKMT scheduling class HIGH (4): 4, or -1 when refused. REALTIME (5) is never requested.
pub fn set_gpu_priority(process: HANDLE) -> i32 {
    if set_gpu_class(process, 4) { 4 } else { -1 }
}

/// A class worth restoring later (REALTIME becomes NORMAL), -1 if unknown.
pub fn restorable_gpu_class(process: HANDLE) -> i32 {
    match gpu_priority_of(process) {
        Some(5) => 2,
        Some(c) => c,
        None => -1,
    }
}

pub fn gpu_class_name(c: i32) -> &'static str {
    ["IDLE", "BELOW_NORMAL", "NORMAL", "ABOVE_NORMAL", "HIGH", "REALTIME"]
        .get(c as usize)
        .copied()
        .unwrap_or("unchanged")
}

/// GPU scheduling class HIGH for this process while held. Value: 4, or -1 when refused.
pub fn gpu_priority_guard() -> (Shared, i32) {
    let (g, v) = shared(GPU_PRIORITY, || unsafe {
        let old = restorable_gpu_class(GetCurrentProcess());
        let set = set_gpu_priority(GetCurrentProcess());
        (set, move || {
            if old >= 0 {
                set_gpu_class(GetCurrentProcess(), old);
            }
        })
    });
    (g, *v)
}

/// Whether SeLockMemoryPrivilege could be enabled (large pages).
pub fn have_lock_memory_privilege() -> bool {
    use windows::Win32::Foundation::LUID;
    use windows::Win32::Security::*;
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        let mut luid = LUID::default();
        let ok = LookupPrivilegeValueW(None, SE_LOCK_MEMORY_NAME, &mut luid).is_ok() && {
            tp.Privileges[0].Luid = luid;
            AdjustTokenPrivileges(tok, false, Some(&tp), 0, None, None).is_ok() && GetLastError().0 == 0
        };
        let _ = CloseHandle(tok);
        ok
    }
}

/// The pid of a running service, 0 when it is not running.
pub fn service_pid(name: PCWSTR) -> u32 {
    use windows::Win32::System::Services::*;
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return 0;
        };
        let mut pid = 0;
        if let Ok(svc) = OpenServiceW(scm, name, SERVICE_QUERY_STATUS) {
            let mut st = SERVICE_STATUS_PROCESS::default();
            let mut need = 0u32;
            let buf = std::slice::from_raw_parts_mut(
                &mut st as *mut _ as *mut u8,
                std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
            );
            if QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(buf), &mut need).is_ok()
                && st.dwCurrentState == SERVICE_RUNNING
            {
                pid = st.dwProcessId;
            }
            let _ = CloseServiceHandle(svc);
        }
        let _ = CloseServiceHandle(scm);
        pid
    }
}

/// The active power plan, read only: it is never switched.
pub fn active_scheme() -> Option<GUID> {
    use windows::Win32::System::Power::PowerGetActiveScheme;
    unsafe {
        let mut p: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut p).0 != 0 || p.is_null() {
            return None;
        }
        let g = *p;
        let _ = LocalFree(Some(HLOCAL(p as *mut c_void)));
        Some(g)
    }
}

/// The active plan's name, for logs.
pub fn active_scheme_name() -> Option<String> {
    use windows::Win32::System::Power::PowerReadFriendlyName;
    let g = active_scheme()?;
    let mut name = [0u16; 256];
    let mut sz = std::mem::size_of_val(&name) as u32;
    unsafe {
        let _ = PowerReadFriendlyName(None, Some(&g), None, None, Some(name.as_mut_ptr() as *mut u8), &mut sz);
    }
    Some(String::from_utf16_lossy(&name).trim_end_matches('\0').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_restores_realtime() {
        assert_eq!(restorable_class(REALTIME_PRIORITY_CLASS.0), NORMAL_PRIORITY_CLASS.0);
        assert_eq!(restorable_class(0), NORMAL_PRIORITY_CLASS.0);
        assert_eq!(restorable_class(HIGH_PRIORITY_CLASS.0), HIGH_PRIORITY_CLASS.0);
        assert_eq!(gpu_class_name(4), "HIGH");
        assert_eq!(gpu_class_name(-1), "unchanged");
    }

    #[test]
    fn reads_without_changing() {
        let _ = active_scheme();
        let _ = service_pid(w!("SurelyNotAServiceName"));
    }
}
