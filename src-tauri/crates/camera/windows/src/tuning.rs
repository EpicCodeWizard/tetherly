//! Scheduling and memory tuning. Each knob is switchable and nothing is system-wide: the power
//! plan and power mode are never changed. REALTIME is never set: `--realtime-unsafe` is capped
//! at HIGH here.

use crate::options::Options;
pub use tetherly_windows::cpu::Role;
pub use tetherly_windows::process::{have_lock_memory_privilege, set_gpu_priority};
use tetherly_windows::process::{self, service_pid};
use tetherly_windows::thread::{HotGuard, HotThread, Mmcss, THREAD_PRIORITY_TIME_CRITICAL};
use usb::amds::{AMDS_BOOST, Boost, BoostRules, FRAME_SERVER_BOOST, muxd_pid};
use windows::Win32::System::Memory::{QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_DISABLE};
use windows::core::w;

/// A hot thread from the process CPU plan: MMCSS Pro Audio when blocking (the mapper only with
/// `--mapper-mmcss`), none when spinning, TIME_CRITICAL as the fallback.
pub fn hot(role: Role, spins: bool, o: &Options) -> HotThread {
    let base = if spins {
        HotThread::spinning()
    } else {
        HotThread::pro_audio()
    };
    let mut h = base
        .role(role)
        .fallback_priority(Some(THREAD_PRIORITY_TIME_CRITICAL));
    if !o.pin_threads {
        h.cpus.clear();
    }
    // the mapper spins on the GPU; as MMCSS it delayed its own copies 2 to 21 ms on an idle CPU
    if !o.mmcss || (role == Role::CameraMapper && !o.mapper_mmcss) {
        h.mmcss = Mmcss::None;
    }
    h
}

pub fn enter_hot(name: &str, role: Role, spins: bool, o: &Options) -> HotGuard {
    let g = tetherly_windows::thread::hot(&hot(role, spins, o));
    let r = g.report();
    if r.contains("failed") || r.contains("refused") {
        warn!("{name} thread: {r}");
    }
    g
}

pub fn plan_report(o: &Options) -> String {
    if !o.pin_threads {
        return "thread pinning disabled (--no-pin)".into();
    }
    let p = tetherly_windows::cpu::plan();
    let ids = |r: Role| {
        let v = p.cpus(r);
        if v.is_empty() {
            "any".to_string()
        } else {
            v.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
        }
    };
    format!(
        "process CPU plan: recv {}, mapper {}, decode {}, assembler {}, sideband {}",
        ids(Role::CameraReceive),
        ids(Role::CameraMapper),
        ids(Role::CameraDecode),
        ids(Role::CameraAssembler),
        ids(Role::CameraSideband)
    )
}

pub type ProcessGuards = Vec<process::Shared>;

/// HIGH class, GPU priority HIGH, EcoQoS off, kept awake, working-set floor; never REALTIME.
pub fn setup_process(o: &Options) -> (ProcessGuards, String) {
    let mut guards = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    if o.realtime_class {
        info!("--realtime-unsafe: REALTIME is never used by this port; capped at HIGH");
    }
    let (g, v) = process::priority_class_guard();
    guards.push(g);
    if v {
        parts.push("HIGH priority class".into());
    }
    let (g, v) = process::gpu_priority_guard();
    guards.push(g);
    parts.push(if v == 4 { "GPU priority HIGH".into() } else { "GPU priority unchanged".into() });
    let (g, v) = process::throttling_guard();
    guards.push(g);
    if v {
        parts.push("power throttling off".into());
    }
    let (g, v) = process::keep_awake_guard("Camera streaming", true);
    guards.push(g);
    if v {
        parts.push("system/display kept awake".into());
    }
    let (g, v) = process::working_set_guard(
        48 << 20,
        256 << 20,
        (QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE).0,
    );
    guards.push(g);
    parts.push(match v {
        Ok(()) => "working set min 48 MB (soft)".to_string(),
        Err(e) => format!("working-set raise failed ({e})"),
    });
    parts.push(
        if have_lock_memory_privilege() {
            "SeLockMemoryPrivilege available"
        } else {
            "no SeLockMemoryPrivilege (large pages unavailable)"
        }
        .into(),
    );
    (guards, parts.join(", "))
}

/// Reads the active plan for the log; the power plan and power mode are never changed.
pub fn power_advisory() -> String {
    let r = process::active_scheme_name()
        .map(|n| format!("power plan: {n} (never changed by the camera)"))
        .unwrap_or_default();
    r + "\n  GPU clocks: held up by the process's shared GPU keepalive (no driver setting needed)"
}

/// With CAMERAFY_MEMTRACE set: private working set / commit at a startup checkpoint.
pub use crate::log::mem_checkpoint;

/// The usbmux service (csmuxd) and the Frame Server at HIGH (and GPU HIGH) while the camera streams; a refusal is
/// reported once and the key kept.
const BOOST: BoostRules = BoostRules {
    gpu: true,
    elevate_hint: "run camera elevated to boost it",
    keep_key_when_denied: true,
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
            out.extend(self.amds.refresh(AMDS_BOOST, muxd_pid(), "usbmux service (csmuxd)", &BOOST));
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
