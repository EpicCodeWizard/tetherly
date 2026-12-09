//! Hot thread tuning: MMCSS, thread power throttling and CPU sets, undone by a guard that must be
//! dropped on the thread that made it.
//!
//! ```ignore
//! use tetherly_feature::{cpu::Role, thread::{self, HotThread}};
//! // on the thread itself, for as long as it runs its loop:
//! let _hot = thread::hot(&HotThread::pro_audio().role(Role::CameraReceive));
//! ```

use std::marker::PhantomData;

use crate::cpu::{self, Role};

/// Which MMCSS task the thread joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mmcss {
    /// No MMCSS: for threads that spin (MMCSS demotes a thread that uses up its period).
    None,
    /// "Pro Audio": short periodic work, audio and frame receive paths.
    ProAudio,
    /// "Games": longer bursts, presenters.
    Games,
}

#[derive(Clone, Debug)]
pub struct HotThread {
    pub mmcss: Mmcss,
    /// MMCSS priority CRITICAL instead of HIGH.
    pub critical: bool,
    /// Win32 thread priority used when MMCSS is off or fails. None leaves the priority alone.
    pub fallback_priority: Option<i32>,
    /// Turn thread power throttling (EcoQoS) off.
    pub power_throttling_off: bool,
    /// CPU set IDs; empty leaves the thread unrestricted.
    pub cpus: Vec<u32>,
}

pub const THREAD_PRIORITY_HIGHEST: i32 = 2;
pub const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;

impl HotThread {
    /// MMCSS "Pro Audio" at CRITICAL, HIGHEST if MMCSS fails, EcoQoS off.
    pub fn pro_audio() -> Self {
        HotThread {
            mmcss: Mmcss::ProAudio,
            critical: true,
            fallback_priority: Some(THREAD_PRIORITY_HIGHEST),
            power_throttling_off: true,
            cpus: Vec::new(),
        }
    }

    /// MMCSS "Games" at HIGH, HIGHEST if MMCSS fails, EcoQoS off.
    pub fn games() -> Self {
        HotThread {
            mmcss: Mmcss::Games,
            critical: false,
            ..Self::pro_audio()
        }
    }

    /// A spinning thread: no MMCSS, HIGHEST, EcoQoS off.
    pub fn spinning() -> Self {
        HotThread {
            mmcss: Mmcss::None,
            critical: false,
            ..Self::pro_audio()
        }
    }

    pub fn cpus(mut self, ids: &[u32]) -> Self {
        self.cpus = ids.to_vec();
        self
    }

    /// The CPU sets the process plan gives `role` (see [`cpu::plan`]).
    pub fn role(self, role: Role) -> Self {
        self.cpus(cpu::plan().cpus(role))
    }

    pub fn fallback_priority(mut self, p: Option<i32>) -> Self {
        self.fallback_priority = p;
        self
    }
}

/// Undoes what [`hot`] did, on the same thread, when dropped.
pub struct HotGuard {
    #[cfg(windows)]
    mmcss: Option<windows::Win32::Foundation::HANDLE>,
    old_priority: Option<i32>,
    cpus_set: bool,
    throttling_set: bool,
    report: String,
    _thread_bound: PhantomData<*const ()>,
}

impl HotGuard {
    /// One line on what was applied, for the feature's log.
    pub fn report(&self) -> &str {
        &self.report
    }

    pub fn has_mmcss(&self) -> bool {
        #[cfg(windows)]
        {
            self.mmcss.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

/// Registers the calling thread as a hot thread. Never fails; see [`HotGuard::report`].
pub fn hot(cfg: &HotThread) -> HotGuard {
    #[cfg(windows)]
    {
        os::apply(cfg)
    }
    #[cfg(not(windows))]
    {
        let _ = cfg;
        HotGuard {
            old_priority: None,
            cpus_set: false,
            throttling_set: false,
            report: String::new(),
            _thread_bound: PhantomData,
        }
    }
}

/// Puts the calling thread on `ids` (empty clears it). False if Windows refused.
pub fn set_cpus(ids: &[u32]) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
        SetThreadSelectedCpuSets(GetCurrentThread(), ids).as_bool()
    }
    #[cfg(not(windows))]
    {
        let _ = ids;
        false
    }
}

/// Lowers the calling thread to THREAD_PRIORITY_LOWEST.
pub fn set_low_priority() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST).is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::ffi::c_void;
    use windows::core::w;
    use windows::Win32::System::Threading::*;

    fn set_throttling(off: bool) -> bool {
        let st = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: if off {
                THREAD_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
            StateMask: 0,
        };
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                &st as *const _ as *const c_void,
                std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            )
            .is_ok()
        }
    }

    pub(super) fn apply(cfg: &HotThread) -> HotGuard {
        let mut g = HotGuard {
            mmcss: None,
            old_priority: None,
            cpus_set: false,
            throttling_set: false,
            report: String::new(),
            _thread_bound: PhantomData,
        };
        let mut parts: Vec<String> = Vec::new();
        unsafe {
            if !cfg.cpus.is_empty() {
                g.cpus_set = SetThreadSelectedCpuSets(GetCurrentThread(), &cfg.cpus).as_bool();
                parts.push(if g.cpus_set {
                    format!(
                        "cpu sets {}",
                        cfg.cpus
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                } else {
                    "cpu sets refused".into()
                });
            }
            if cfg.power_throttling_off {
                g.throttling_set = set_throttling(true);
                if g.throttling_set {
                    parts.push("power throttling off".into());
                }
            }
            let task = match cfg.mmcss {
                Mmcss::None => None,
                Mmcss::ProAudio => Some((w!("Pro Audio"), "Pro Audio")),
                Mmcss::Games => Some((w!("Games"), "Games")),
            };
            if let Some((name, label)) = task {
                let mut idx = 0u32;
                match AvSetMmThreadCharacteristicsW(name, &mut idx) {
                    Ok(h) => {
                        let prio = if cfg.critical {
                            AVRT_PRIORITY_CRITICAL
                        } else {
                            AVRT_PRIORITY_HIGH
                        };
                        let _ = AvSetMmThreadPriority(h, prio);
                        g.mmcss = Some(h);
                        parts.push(format!(
                            "MMCSS {label}{}",
                            if cfg.critical { " critical" } else { "" }
                        ));
                    }
                    Err(e) => parts.push(format!("MMCSS {label} failed ({})", e.code().0 & 0xFFFF)),
                }
            }
            if let (None, Some(p)) = (g.mmcss, cfg.fallback_priority) {
                let old = GetThreadPriority(GetCurrentThread());
                if SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(p)).is_ok() {
                    g.old_priority = Some(old);
                    parts.push(format!("thread priority {p}"));
                }
            }
        }
        g.report = parts.join(", ");
        g
    }

    impl Drop for HotGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(h) = self.mmcss.take() {
                    let _ = AvRevertMmThreadCharacteristics(h);
                }
                if let Some(p) = self.old_priority.take() {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(p));
                }
                if self.cpus_set {
                    let _ = SetThreadSelectedCpuSets(GetCurrentThread(), &[]);
                }
                if self.throttling_set {
                    set_throttling(false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_thread_applies_and_undoes_on_its_own_thread() {
        std::thread::spawn(|| {
            let ids: Vec<u32> = cpu::topology().iter().take(1).map(|c| c.id).collect();
            let g = hot(&HotThread::pro_audio().cpus(&ids));
            eprintln!("{}", g.report());
            #[cfg(windows)]
            assert!(
                g.report().contains("power throttling off") || g.report().contains("MMCSS"),
                "{}",
                g.report()
            );
            drop(g);
            let s = hot(&HotThread::spinning());
            assert!(!s.has_mmcss());
            drop(s);
            assert!(set_cpus(&[]) || !cfg!(windows));
            assert!(set_low_priority() || !cfg!(windows));
        })
        .join()
        .unwrap();
    }
}
