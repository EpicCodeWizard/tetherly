//! Process and thread tuning for the forwarding path, held for the life of a run.

use std::sync::Mutex;

use tetherly_windows::cpu::Role;
use tetherly_windows::{process, thread};

/// HIGH priority class and power throttling off, shared with other features in the process.
pub struct ProcessTuning {
    _guards: Vec<process::Shared>,
    pub summary: String,
}

pub fn acquire_process() -> ProcessTuning {
    let (g1, high) = process::priority_class_guard();
    let (g2, thr) = process::throttling_guard();
    let guards = vec![g1, g2];
    let mut parts = Vec::new();
    if high {
        parts.push("high priority class");
    }
    if thr {
        parts.push("power throttling off");
    }
    ProcessTuning { _guards: guards, summary: parts.join(", ") }
}

/// MMCSS "Games": these threads block between short bursts (not spinning), and the input is bursty,
/// not periodic, so CRITICAL (pro audio) would only compete with audio threads.
pub fn hot_config() -> thread::HotThread {
    thread::HotThread::games().role(Role::General)
}

/// Undone when the guard drops on the same thread. `None` when `on` is false.
pub fn hot_thread(on: bool) -> Option<thread::HotGuard> {
    on.then(|| {
        let g = thread::hot(&hot_config());
        tracing::debug!("{} thread: {}", std::thread::current().name().unwrap_or("?"), g.report());
        record(selected_cpu_sets());
        g
    })
}

/// The hook and signal relay threads: TIME_CRITICAL (they only wake for input), EcoQoS off, no
/// MMCSS, any CPU. At HIGHEST the hook still went uncalled in a live run with the mirror open
/// (2026-12-14: keys passed it and it was reinstalled every second). Under MMCSS
/// "Games" on the General CPU set (shared with the mirror's presenter and audio and the camera
/// decoder) the hook thread went unscheduled past `LowLevelHooksTimeout` while the mirror ran,
/// and Windows passed keys on and then dropped the hooks.
pub fn input_thread() -> thread::HotGuard {
    let g = thread::hot(&thread::HotThread::spinning().fallback_priority(Some(thread::THREAD_PRIORITY_TIME_CRITICAL)));
    tracing::debug!("{} thread: {}", std::thread::current().name().unwrap_or("?"), g.report());
    g
}

/// The CPU set IDs the calling thread is restricted to (empty: none), sorted.
pub fn selected_cpu_sets() -> Vec<u32> {
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadSelectedCpuSets};
    let mut n = 0u32;
    unsafe {
        let _ = GetThreadSelectedCpuSets(GetCurrentThread(), None, &mut n);
        let mut ids = vec![0u32; n as usize];
        if n > 0 && !GetThreadSelectedCpuSets(GetCurrentThread(), Some(&mut ids), &mut n).as_bool() {
            return Vec::new();
        }
        ids.truncate(n as usize);
        ids.sort_unstable();
        ids
    }
}

static APPLIED: Mutex<Vec<(String, Vec<u32>)>> = Mutex::new(Vec::new());

fn record(ids: Vec<u32>) {
    let name = std::thread::current().name().unwrap_or("").to_string();
    let mut a = APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    a.retain(|(n, _)| *n != name);
    a.push((name, ids));
}

/// Test hook: the CPU sets Windows reported for the last thread named `name`.
pub fn applied_cpu_sets(name: &str) -> Option<Vec<u32>> {
    APPLIED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetherly_windows::cpu;

    #[test]
    fn forwarding_threads_get_games_and_the_general_cpus() {
        let c = hot_config();
        assert_eq!(c.mmcss, thread::Mmcss::Games);
        assert_eq!(c.cpus, cpu::plan().cpus(Role::General));
        let mut want = cpu::plan().cpus(Role::General).to_vec();
        want.sort_unstable();
        let (during, after) = std::thread::Builder::new()
            .name("unit blehid-capture".into())
            .spawn(|| {
                let g = hot_thread(true);
                let during = selected_cpu_sets();
                drop(g);
                (during, selected_cpu_sets())
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(during, want);
        assert_eq!(applied_cpu_sets("unit blehid-capture"), Some(want));
        assert!(after.is_empty(), "the guard clears the CPU sets");
        assert!(hot_thread(false).is_none());
    }
}
