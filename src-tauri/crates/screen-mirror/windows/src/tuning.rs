//! Scheduling and memory tuning. The power plan and power mode are never changed, and
//! REALTIME priority is never used (`--realtime-unsafe` is capped at HIGH). Everything is
//! per process or restored on exit.

use crate::options::Options;
use tetherly_windows::cpu::{self, Role};
use tetherly_windows::process::{self, Shared, service_pid};
use tetherly_windows::thread::{HotThread, Mmcss, THREAD_PRIORITY_TIME_CRITICAL};
use usb::amds::{AMDS_BOOST, Boost, BoostRules, FRAME_SERVER_BOOST, amds_pid};
use windows::Win32::System::Memory::{QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_DISABLE};
use windows::core::w;

pub use screen_mirror_ios::tuning::{hot_usb_out, log_hot, with_options};
pub use tetherly_windows::process::{active_scheme_name, have_lock_memory_privilege};

pub fn hot_ingest(o: &Options) -> HotThread {
    with_options(
        HotThread::spinning()
            .role(Role::MirrorIngest)
            .fallback_priority(Some(THREAD_PRIORITY_TIME_CRITICAL)),
        o,
        true,
    )
}

/// Present: HIGHEST; MMCSS (`--present-mmcss`) delayed the camera's GPU readback.
pub fn hot_present(o: &Options) -> HotThread {
    let mut h = with_options(HotThread::pro_audio().role(Role::MirrorPresent), o, true);
    if !o.present_mmcss {
        h.mmcss = Mmcss::None;
    }
    h
}

/// Audio threads: MMCSS Pro Audio at HIGH, not affected by `--no-mmcss`.
pub fn hot_audio(o: &Options) -> HotThread {
    with_options(
        HotThread {
            critical: false,
            ..HotThread::pro_audio()
        }
        .role(Role::MirrorAudio),
        o,
        false,
    )
}

pub fn plan_report(o: &Options) -> String {
    if !o.pin_threads {
        return "thread pinning disabled (--no-pin)".into();
    }
    let p = cpu::plan();
    let ids = |r: Role| {
        let v = p.cpus(r);
        if v.is_empty() {
            "any".to_string()
        } else {
            v.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
        }
    };
    format!(
        "process CPU plan: ingest {}, present {}, usb-out {}, audio {} ({})",
        ids(Role::MirrorIngest),
        ids(Role::MirrorPresent),
        ids(Role::MirrorUsbOut),
        ids(Role::MirrorAudio),
        p.report
    )
}


/// The usbmux service (AMDS or csmuxd) and the Frame Server at HIGH (and GPU HIGH) while we run;
/// it relays our lockdown traffic. A refusal is reported once.
const BOOST: BoostRules = BoostRules {
    gpu: true,
    elevate_hint: "run elevated to boost it",
    keep_key_when_denied: false,
    reassert: false,
    task: None,
};

#[derive(Default)]
pub struct Boosts {
    amds: Boost,
    fs: Boost,
}

impl Boosts {
    pub fn refresh(&mut self, amds: bool, frame_server: bool) -> Vec<String> {
        let mut out = Vec::new();
        if amds {
            out.extend(self.amds.refresh(
                AMDS_BOOST,
                amds_pid(),
                "usbmux service on 127.0.0.1:27015 (Apple Mobile Device Service or csmuxd)",
                &BOOST,
            ));
        }
        if frame_server {
            out.extend(self.fs.refresh(
                FRAME_SERVER_BOOST,
                service_pid(w!("FrameServer")),
                "Windows Camera Frame Server",
                &BOOST,
            ));
        }
        out
    }

    pub fn restore_all(&mut self) {
        self.amds.release();
        self.fs.release();
    }
}

/// What the mirror holds while it runs.
pub struct ProcessTuning {
    _guards: Vec<Shared>,
}

/// HIGH class, GPU priority HIGH, EcoQoS off, system and display awake, a 96 MB soft
/// working-set floor (VirtualLock of the rings); never REALTIME.
pub fn acquire_process(o: &Options) -> (ProcessTuning, String) {
    let mut guards = Vec::new();
    let mut r = String::new();
    let (g, high) = process::priority_class_guard();
    guards.push(g);
    if high {
        r += "HIGH priority class";
        if o.realtime_unsafe {
            r += " (--realtime-unsafe is capped at HIGH in this build)";
        }
    }
    let (g, gpu) = process::gpu_priority_guard();
    guards.push(g);
    r += if gpu == 4 {
        ", GPU priority HIGH"
    } else {
        ", GPU priority unchanged"
    };
    let (g, thr) = process::throttling_guard();
    guards.push(g);
    if thr {
        r += ", power throttling off";
    }
    guards.push(process::keep_awake_guard("Tetherly screen mirror", true).0);
    r += ", system/display kept awake";
    let (g, ws) = process::working_set_guard(
        96 << 20,
        512 << 20,
        (QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE).0,
    );
    guards.push(g);
    match ws {
        Ok(()) => r += ", working set min 96 MB (soft)",
        Err(e) => r += &format!(", working-set raise failed ({e})"),
    }
    r += if have_lock_memory_privilege() {
        ", SeLockMemoryPrivilege available"
    } else {
        ", no SeLockMemoryPrivilege (large pages unavailable)"
    };
    (ProcessTuning { _guards: guards }, r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_threads_follow_the_plan_and_the_switches() {
        let o = Options::default();
        assert!(!plan_report(&o).is_empty());
        let i = hot_ingest(&o);
        assert_eq!(i.mmcss, Mmcss::None);
        assert_eq!(i.fallback_priority, Some(THREAD_PRIORITY_TIME_CRITICAL));
        assert_eq!(i.cpus, cpu::plan().cpus(Role::MirrorIngest));
        assert_eq!(hot_present(&o).mmcss, Mmcss::None);
        assert_eq!(
            hot_present(&o).fallback_priority,
            Some(tetherly_windows::thread::THREAD_PRIORITY_HIGHEST)
        );
        assert_eq!(
            hot_present(&Options {
                present_mmcss: true,
                ..Options::default()
            })
            .mmcss,
            Mmcss::ProAudio
        );
        assert!(!hot_audio(&o).critical);
        let off = Options {
            pin_threads: false,
            mmcss: false,
            ..Options::default()
        };
        assert!(
            hot_ingest(&off).cpus.is_empty()
                && hot_present(&off).cpus.is_empty()
                && hot_usb_out(&off).cpus.is_empty()
        );
        assert_eq!(hot_present(&off).mmcss, Mmcss::None);
        assert_eq!(hot_audio(&off).mmcss, Mmcss::ProAudio);
    }
}
