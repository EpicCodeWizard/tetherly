//! Sleeping until a QPC deadline on a high-resolution waitable timer, then polling. The timer
//! wakes 300-550 us late (p50) and up to ~1 ms (p99), so the sleeper measures its own lateness
//! and `margin_us` says how early to aim.

use crate::qpc::{qpc, ticks_to_us};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimerEx,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

pub struct PreciseSleeper {
    timer: Option<HANDLE>,
    late: [f32; 64],
    n: u32,
    dirty: bool,
    margin: f64,
}

unsafe impl Send for PreciseSleeper {}

impl Default for PreciseSleeper {
    fn default() -> Self {
        Self::new()
    }
}

impl PreciseSleeper {
    pub fn new() -> Self {
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()
        };
        PreciseSleeper {
            timer,
            late: [0.0; 64],
            n: 0,
            dirty: false,
            margin: 500.0,
        }
    }

    pub fn high_resolution(&self) -> bool {
        self.timer.is_some()
    }

    /// Blocks until about `deadline`. Returns at once if it is under 60 us away.
    pub fn sleep_until(&mut self, deadline: u64) {
        self.sleep_until_min(deadline, 60.0)
    }

    /// Blocks until about `deadline`. Returns at once when it is under `min_us` away.
    pub fn sleep_until_min(&mut self, deadline: u64, min_us: f64) {
        let Some(t) = self.timer else { return };
        let now = qpc();
        if deadline <= now {
            return;
        }
        let us = ticks_to_us((deadline - now) as i64);
        if us < min_us {
            return;
        }
        let due = -((us * 10.0) as i64); // relative, 100 ns units
        unsafe {
            if SetWaitableTimerEx(t, &due, 0, None, None, None, 0).is_err() {
                return;
            }
            WaitForSingleObject(t, INFINITE);
        }
        let late = qpc() as i64 - deadline as i64;
        self.late[(self.n & 63) as usize] = if late > 0 {
            ticks_to_us(late) as f32
        } else {
            0.0
        };
        self.n = self.n.wrapping_add(1);
        self.dirty = true;
    }

    /// How early to stop sleeping, in us: p90 of recent wake lateness + 50, clamped to
    /// [100, 2000] (500 until 16 samples).
    pub fn margin_us(&mut self) -> f64 {
        if self.n < 16 {
            return 500.0;
        }
        if self.dirty {
            let k = self.n.min(64) as usize;
            let mut tmp = self.late;
            let idx = k * 9 / 10;
            tmp[..k].select_nth_unstable_by(idx, |a, b| a.total_cmp(b));
            self.margin = (tmp[idx] as f64 + 50.0).clamp(100.0, 2000.0);
            self.dirty = false;
        }
        self.margin
    }
}

impl Drop for PreciseSleeper {
    fn drop(&mut self) {
        if let Some(t) = self.timer.take() {
            unsafe {
                let _ = CloseHandle(t);
            }
        }
    }
}
