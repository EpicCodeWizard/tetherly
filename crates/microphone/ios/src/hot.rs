//! Audio thread setup: MMCSS "Pro Audio", throttling off, and the CPU sets of the thread's role
//! (`mic-ingest` or `usbip-pacing`) from the host's plan. Never REALTIME priority.

use std::sync::Mutex;

use tetherly_windows::cpu::Role;
use tetherly_windows::thread::{self, HotGuard, HotThread, Mmcss, THREAD_PRIORITY_TIME_CRITICAL};

use crate::options::Options;

pub fn config(mmcss: bool, pin_cpus: bool, role: Role) -> HotThread {
    let mut c = HotThread::pro_audio().fallback_priority(Some(THREAD_PRIORITY_TIME_CRITICAL));
    if pin_cpus {
        c = c.role(role);
    }
    if !mmcss {
        c.mmcss = Mmcss::None;
    }
    c
}

/// Drop the guard on the same thread.
#[must_use]
pub fn raise_audio_thread(o: &Options, role: Role, name: &str) -> HotGuard {
    let g = thread::hot(&config(o.mmcss, o.pin_cpus, role));
    if o.mmcss && !g.has_mmcss() {
        crate::log_warn!(
            "MMCSS registration failed for the {name} thread ({}); using plain priority",
            g.report()
        );
    } else {
        crate::log_verbose!("{name} thread: {}", g.report());
    }
    record(name, selected_cpu_sets());
    g
}

/// Sorted; empty when unrestricted.
pub fn selected_cpu_sets() -> Vec<u32> {
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadSelectedCpuSets};
    let mut n = 0u32;
    unsafe {
        let _ = GetThreadSelectedCpuSets(GetCurrentThread(), None, &mut n);
        let mut ids = vec![0u32; n as usize];
        if n > 0 && !GetThreadSelectedCpuSets(GetCurrentThread(), Some(&mut ids), &mut n).as_bool()
        {
            return Vec::new();
        }
        ids.truncate(n as usize);
        ids.sort_unstable();
        ids
    }
}

/// Test hook.
static APPLIED: Mutex<Vec<(String, Vec<u32>)>> = Mutex::new(Vec::new());

fn record(name: &str, ids: Vec<u32>) {
    let mut a = APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    a.retain(|(n, _)| n != name);
    a.push((name.to_string(), ids));
}

/// CPU sets of the last thread named `name`, as Windows reported them after it raised itself.
pub fn applied_cpu_sets(name: &str) -> Option<Vec<u32>> {
    APPLIED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.clone())
}

pub fn forget_applied(name: &str) {
    APPLIED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(n, _)| n != name);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetherly_windows::cpu;

    fn sorted(ids: &[u32]) -> Vec<u32> {
        let mut v = ids.to_vec();
        v.sort_unstable();
        v
    }

    #[test]
    fn options_map_to_the_hot_thread() {
        let on = config(true, true, Role::MicIngest);
        assert_eq!(on.mmcss, Mmcss::ProAudio);
        assert_eq!(on.cpus, cpu::plan().cpus(Role::MicIngest));
        assert_eq!(on.fallback_priority, Some(THREAD_PRIORITY_TIME_CRITICAL));
        assert!(on.power_throttling_off);
        assert_eq!(config(false, true, Role::MicIngest).mmcss, Mmcss::None);
        assert!(config(true, false, Role::UsbipPacing).cpus.is_empty());
    }

    #[test]
    fn hw_output_thread_lands_on_the_usbip_pacing_cpus() {
        let o = Options {
            mmcss: false,
            ..Options::default()
        };
        let got = std::thread::Builder::new()
            .name("unit hw output".into())
            .spawn(move || {
                let g = raise_audio_thread(&o, Role::UsbipPacing, "unit hw output");
                let during = selected_cpu_sets();
                drop(g);
                (during, selected_cpu_sets())
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(got.0, sorted(cpu::plan().cpus(Role::UsbipPacing)));
        assert_eq!(applied_cpu_sets("unit hw output"), Some(got.0.clone()));
        assert!(got.1.is_empty(), "the guard clears the CPU sets");

        let o = Options {
            mmcss: false,
            pin_cpus: false,
            ..Options::default()
        };
        std::thread::spawn(move || {
            let _g = raise_audio_thread(&o, Role::UsbipPacing, "unit unpinned");
        })
        .join()
        .unwrap();
        assert_eq!(applied_cpu_sets("unit unpinned"), Some(Vec::new()));
    }
}
