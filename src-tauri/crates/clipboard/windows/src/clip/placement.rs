//! Background clipboard work (eager captures, image conversion) runs on the host plan's `clipboard-convert` cores.

use std::sync::Mutex;

use tetherly_windows::cpu::{self, Role};
use tetherly_windows::thread;

pub fn background() -> Vec<u32> {
    cpu::plan().cpus(Role::ClipboardConvert).to_vec()
}

/// Records the placement under `name`. Drop the guard on the same thread.
#[must_use]
pub fn enter(name: &str, ids: &[u32]) -> Placed {
    let set = !ids.is_empty() && thread::set_cpus(ids);
    record(name, selected());
    Placed { set, _thread_bound: std::marker::PhantomData }
}

/// Clears the CPU sets on drop: a pooled thread runs other work afterwards.
pub struct Placed {
    set: bool,
    _thread_bound: std::marker::PhantomData<*const ()>,
}

impl Drop for Placed {
    fn drop(&mut self) {
        if self.set {
            thread::set_cpus(&[]);
        }
    }
}

pub fn selected() -> Vec<u32> {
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

fn record(name: &str, ids: Vec<u32>) {
    let mut a = APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    a.retain(|(n, _)| n != name);
    a.push((name.to_string(), ids));
}

pub fn last(name: &str) -> Option<Vec<u32>> {
    APPLIED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
}

pub fn forget(name: &str) {
    APPLIED.lock().unwrap_or_else(|e| e.into_inner()).retain(|(n, _)| n != name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_applies_and_leave_clears() {
        let mut want = background();
        want.sort_unstable();
        let after = std::thread::spawn(move || {
            let g = enter("unit", &background());
            let during = selected();
            drop(g);
            (during, selected())
        })
        .join()
        .unwrap();
        assert_eq!(after.0, want);
        assert_eq!(last("unit"), Some(want));
        assert!(after.1.is_empty());
    }
}
