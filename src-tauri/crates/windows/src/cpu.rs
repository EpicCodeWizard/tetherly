//! The CPU plan: which CPU sets each latency-critical thread role gets, so no two hot threads
//! share a core. An empty set means no restriction.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;

/// One logical processor as `GetSystemCpuSetInformation` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogicalCpu {
    /// CPU set ID (what `SetThreadSelectedCpuSets` takes).
    pub id: u32,
    pub group: u16,
    /// Logical processor index within the group.
    pub lp: u8,
    /// Physical core index: logical processors with the same `(group, core)` are SMT siblings.
    pub core: u8,
    pub llc: u8,
    /// Higher is faster.
    pub efficiency_class: u8,
    /// Parked when read. Ignored by the plan: Windows parks and unparks cores all the time.
    pub parked: bool,
}

/// Every role the plan knows. `name()` is the stable string form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    MirrorIngest,
    MirrorUsbOut,
    MirrorPresent,
    MirrorAudio,
    CameraReceive,
    CameraMapper,
    CameraDecode,
    CameraAssembler,
    CameraSideband,
    MicIngest,
    UsbipPacing,
    General,
    WebView,
    FileCrawl,
    ClipboardConvert,
    Logging,
}

impl Role {
    pub const ALL: [Role; 16] = [
        Role::MirrorIngest,
        Role::MirrorUsbOut,
        Role::MirrorPresent,
        Role::MirrorAudio,
        Role::CameraReceive,
        Role::CameraMapper,
        Role::CameraDecode,
        Role::CameraAssembler,
        Role::CameraSideband,
        Role::MicIngest,
        Role::UsbipPacing,
        Role::General,
        Role::WebView,
        Role::FileCrawl,
        Role::ClipboardConvert,
        Role::Logging,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Role::MirrorIngest => "mirror-ingest",
            Role::MirrorUsbOut => "mirror-usb-out",
            Role::MirrorPresent => "mirror-present",
            Role::MirrorAudio => "mirror-audio",
            Role::CameraReceive => "camera-receive",
            Role::CameraMapper => "camera-mapper",
            Role::CameraDecode => "camera-decode",
            Role::CameraAssembler => "camera-assembler",
            Role::CameraSideband => "camera-sideband",
            Role::MicIngest => "mic-ingest",
            Role::UsbipPacing => "usbip-pacing",
            Role::General => "general",
            Role::WebView => "webview",
            Role::FileCrawl => "file-crawl",
            Role::ClipboardConvert => "clipboard-convert",
            Role::Logging => "logging",
        }
    }

    pub fn from_name(s: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.name() == s)
    }

    /// Background roles run on efficiency cores.
    pub fn is_background(self) -> bool {
        matches!(
            self,
            Role::WebView | Role::FileCrawl | Role::ClipboardConvert | Role::Logging
        )
    }
}

/// Role name to CPU set IDs. Cheap to clone; hand it to a feature as is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuPlan {
    pub roles: BTreeMap<Role, Vec<u32>>,
    /// CPU set IDs no role got on purpose (the ingest core's sibling).
    pub idle: Vec<u32>,
    /// One line on what was found and decided, for the log.
    pub report: String,
}

/// Fewer logical processors than this: nothing is pinned.
pub const MIN_LOGICAL_FOR_PINNING: usize = 4;

#[derive(Clone, Debug)]
struct Core {
    lps: Vec<u32>,
    has_lp0: bool,
    llc: u8,
    key: (u16, u8),
}

impl CpuPlan {
    /// CPU set IDs for `role`; empty means no restriction.
    pub fn cpus(&self, role: Role) -> &[u32] {
        self.roles.get(&role).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Same, by role name (unknown names get no restriction).
    pub fn cpus_by_name(&self, role: &str) -> &[u32] {
        Role::from_name(role).map(|r| self.cpus(r)).unwrap_or(&[])
    }

    /// `role=1,2;role=3` lines, one per role with a restriction. Stable, for logs and tests.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for (r, ids) in &self.roles {
            if ids.is_empty() {
                continue;
            }
            let _ = write!(
                s,
                "{}={}; ",
                r.name(),
                ids.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
            );
        }
        s.trim_end_matches("; ").to_string()
    }

    /// Builds the plan for a topology. Deterministic: the same input gives the same plan.
    pub fn build(cpus: &[LogicalCpu]) -> CpuPlan {
        let mut plan = CpuPlan::default();
        let usable: Vec<&LogicalCpu> = cpus.iter().collect();
        if usable.len() < MIN_LOGICAL_FOR_PINNING {
            plan.report = format!("{} logical processor(s): nothing pinned", usable.len());
            return plan;
        }
        let max_eff = usable.iter().map(|c| c.efficiency_class).max().unwrap_or(0);
        let mut cores: BTreeMap<(u16, u8), Core> = BTreeMap::new();
        for c in &usable {
            let e = cores.entry((c.group, c.core)).or_insert(Core {
                lps: Vec::new(),
                has_lp0: false,
                llc: c.llc,
                key: (c.group, c.core),
            });
            e.lps.push(c.id);
            e.has_lp0 |= c.group == 0 && c.lp == 0;
        }
        for c in cores.values_mut() {
            c.lps.sort_unstable();
        }
        let eff_of = |k: &(u16, u8)| {
            usable
                .iter()
                .find(|c| (c.group, c.core) == *k)
                .map(|c| c.efficiency_class)
                .unwrap_or(0)
        };
        let (mut perf, eff): (Vec<Core>, Vec<Core>) =
            cores.into_values().partition(|c| eff_of(&c.key) == max_eff);
        // largest LLC domain first; the core of logical processor 0 (interrupts, DPCs) last
        let mut llc_size: BTreeMap<u8, usize> = BTreeMap::new();
        for c in &perf {
            *llc_size.entry(c.llc).or_default() += 1;
        }
        let best_llc = llc_size
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
            .map(|(l, _)| *l)
            .unwrap_or(0);
        perf.sort_by_key(|c| (c.llc != best_llc, c.has_lp0, c.key));
        let smt = perf.iter().any(|c| c.lps.len() > 1);

        // priority order; `true`: both roles share the whole core
        let needs: [(&[Role], bool); 6] = [
            (&[Role::MirrorIngest], false),
            (&[Role::MirrorUsbOut], false),
            (&[Role::CameraReceive], false),
            (&[Role::CameraMapper], false),
            (&[Role::MicIngest, Role::UsbipPacing], true),
            (&[Role::MirrorPresent], false),
        ];
        let mut free = perf.clone();
        free.reverse(); // pop() takes the best core
        let mut spare_siblings: Vec<u32> = Vec::new();
        let mut assigned: Vec<(Role, Vec<u32>)> = Vec::new();
        let mut decisions: Vec<String> = Vec::new();
        for (i, (roles, share_core)) in needs.iter().enumerate() {
            let is_ingest = i == 0;
            let optional = roles[0] == Role::MirrorPresent;
            let set: Vec<u32> = if let Some(core) = free.pop() {
                let (first, rest) = core
                    .lps
                    .split_first()
                    .expect("a core has a logical processor");
                if is_ingest {
                    plan.idle.extend_from_slice(rest);
                    vec![*first]
                } else if *share_core {
                    core.lps.clone()
                } else {
                    spare_siblings.extend_from_slice(rest);
                    vec![*first]
                }
            } else if optional {
                break;
            } else if let Some(lp) = spare_siblings.pop() {
                vec![lp]
            } else if let Some(lp) = plan.idle.pop() {
                vec![lp]
            } else {
                // out of cores: share with the least critical need, never the ingest if avoidable
                let pick = assigned
                    .iter()
                    .rev()
                    .find(|(r, _)| *r != Role::MirrorIngest)
                    .or(assigned.first());
                pick.map(|(_, s)| s.clone()).unwrap_or_default()
            };
            for r in *roles {
                decisions.push(format!(
                    "{}->{}",
                    r.name(),
                    set.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
                ));
                assigned.push((*r, set.clone()));
            }
        }
        for (r, s) in assigned {
            plan.roles.insert(r, s);
        }

        let mut general: Vec<u32> = free.iter().flat_map(|c| c.lps.iter().copied()).collect();
        general.extend(spare_siblings.iter().copied());
        general.sort_unstable();
        for r in [
            Role::General,
            Role::CameraDecode,
            Role::CameraAssembler,
            Role::CameraSideband,
            Role::MirrorAudio,
        ] {
            plan.roles.insert(r, general.clone());
        }
        plan.roles
            .entry(Role::MirrorPresent)
            .or_insert_with(|| general.clone());

        let mut background: Vec<u32> = eff.iter().flat_map(|c| c.lps.iter().copied()).collect();
        background.sort_unstable();
        if background.is_empty() {
            background = general.clone();
        }
        for r in Role::ALL.into_iter().filter(|r| r.is_background()) {
            plan.roles.insert(r, background.clone());
        }

        plan.report = format!(
            "{} logical processor(s): {} performance core(s){} in LLC {}, {} efficiency core(s); {}",
            usable.len(),
            perf.len(),
            if smt { " with SMT" } else { "" },
            best_llc,
            eff.len(),
            decisions.join(" ")
        );
        plan
    }
}

#[cfg(windows)]
mod os {
    use super::LogicalCpu;
    use windows::Win32::System::SystemInformation::{
        CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    /// The CPU sets of this machine (empty when the call fails).
    pub fn topology() -> Vec<LogicalCpu> {
        let mut out = Vec::new();
        unsafe {
            let mut len = 0u32;
            let _ = GetSystemCpuSetInformation(None, 0, &mut len, Some(GetCurrentProcess()), None);
            if len == 0 {
                return out;
            }
            // u64 storage keeps the entries 8-byte aligned
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let p = buf.as_mut_ptr() as *mut SYSTEM_CPU_SET_INFORMATION;
            if !GetSystemCpuSetInformation(Some(p), len, &mut len, Some(GetCurrentProcess()), None)
                .as_bool()
            {
                return out;
            }
            let base = buf.as_ptr() as *const u8;
            let mut o = 0usize;
            while o + std::mem::size_of::<u32>() * 2 <= len as usize {
                let e = &*(base.add(o) as *const SYSTEM_CPU_SET_INFORMATION);
                if e.Size == 0 {
                    break;
                }
                if e.Type == CpuSetInformation {
                    let c = &e.Anonymous.CpuSet;
                    out.push(LogicalCpu {
                        id: c.Id,
                        group: c.Group,
                        lp: c.LogicalProcessorIndex,
                        core: c.CoreIndex,
                        llc: c.LastLevelCacheIndex,
                        efficiency_class: c.EfficiencyClass,
                        parked: c.Anonymous1.AllFlags & 1 != 0,
                    });
                }
                o += e.Size as usize;
            }
        }
        out
    }
}

/// This machine's logical processors (empty off Windows or when the call fails).
pub fn topology() -> Vec<LogicalCpu> {
    #[cfg(windows)]
    {
        os::topology()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

static PLAN: OnceLock<CpuPlan> = OnceLock::new();

/// The plan for this machine, built on first use and shared by every feature in the process.
pub fn plan() -> &'static CpuPlan {
    PLAN.get_or_init(|| CpuPlan::build(&topology()))
}

/// Installs a plan before anyone asked for one. False if the plan was already fixed.
pub fn set_plan(p: CpuPlan) -> bool {
    PLAN.set(p).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cores` of (efficiency class, SMT threads); ids count up from 256 like real CPU set IDs.
    fn topo(cores: &[(u8, u8)]) -> Vec<LogicalCpu> {
        let mut out = Vec::new();
        let mut lp = 0u8;
        for (core, &(eff, threads)) in cores.iter().enumerate() {
            for _ in 0..threads {
                out.push(LogicalCpu {
                    id: 256 + lp as u32,
                    group: 0,
                    lp,
                    core: core as u8,
                    llc: 0,
                    efficiency_class: eff,
                    parked: false,
                });
                lp += 1;
            }
        }
        out
    }

    fn core_of(t: &[LogicalCpu], id: u32) -> u8 {
        t.iter().find(|c| c.id == id).unwrap().core
    }

    fn hot() -> [Role; 6] {
        [
            Role::MirrorIngest,
            Role::MirrorUsbOut,
            Role::CameraReceive,
            Role::CameraMapper,
            Role::MicIngest,
            Role::MirrorPresent,
        ]
    }

    #[test]
    fn i7_12650h_six_smt_performance_cores_four_efficiency_cores() {
        let mut cores = vec![(1, 2); 6];
        cores.extend([(0, 1); 4]);
        let t = topo(&cores);
        let p = CpuPlan::build(&t);
        let ingest = p.cpus(Role::MirrorIngest);
        assert_eq!(ingest.len(), 1);
        let ingest_core = core_of(&t, ingest[0]);
        let sibling: Vec<u32> = t
            .iter()
            .filter(|c| c.core == ingest_core && c.id != ingest[0])
            .map(|c| c.id)
            .collect();
        assert_eq!(p.idle, sibling);
        for ids in p.roles.values() {
            assert!(!ids.iter().any(|i| sibling.contains(i)));
        }
        assert_ne!(ingest_core, 0);
        let mut seen = std::collections::HashSet::new();
        for r in [
            Role::MirrorIngest,
            Role::MirrorUsbOut,
            Role::CameraReceive,
            Role::CameraMapper,
            Role::MicIngest,
            Role::MirrorPresent,
        ] {
            let cores: std::collections::BTreeSet<u8> =
                p.cpus(r).iter().map(|&i| core_of(&t, i)).collect();
            assert_eq!(cores.len(), 1, "{r:?}");
            assert!(
                seen.insert(*cores.iter().next().unwrap()),
                "{r:?} shares a core"
            );
        }
        assert_eq!(p.cpus(Role::MicIngest), p.cpus(Role::UsbipPacing));
        assert_eq!(p.cpus(Role::MicIngest).len(), 2);
        assert_eq!(p.cpus(Role::Logging), &[268, 269, 270, 271]);
        assert_eq!(p.cpus(Role::WebView), p.cpus(Role::Logging));
        assert!(!p.cpus(Role::General).is_empty());
        for id in p.cpus(Role::General) {
            for r in hot() {
                assert!(!p.cpus(r).contains(id), "{r:?} overlaps the general pool");
            }
        }
        assert!(
            p.report.contains("6 performance core(s) with SMT"),
            "{}",
            p.report
        );
    }

    #[test]
    fn four_smt_cores_no_efficiency_cores() {
        let t = topo(&[(0, 2); 4]);
        let p = CpuPlan::build(&t);
        let cores: Vec<u8> = [
            Role::MirrorIngest,
            Role::MirrorUsbOut,
            Role::CameraReceive,
            Role::CameraMapper,
        ]
        .iter()
        .map(|r| core_of(&t, p.cpus(*r)[0]))
        .collect();
        let mut u = cores.clone();
        u.sort();
        u.dedup();
        assert_eq!(u.len(), 4);
        assert_eq!(p.idle.len(), 1);
        let mic = p.cpus(Role::MicIngest);
        assert_eq!(mic.len(), 1);
        assert!(!p.idle.contains(&mic[0]));
        assert_ne!(mic[0], p.cpus(Role::MirrorIngest)[0]);
        assert_eq!(p.cpus(Role::Logging), p.cpus(Role::General));
    }

    #[test]
    fn four_cores_without_smt_degrade_to_sharing_but_spare_the_ingest() {
        let t = topo(&[(0, 1); 4]);
        let p = CpuPlan::build(&t);
        let ingest = p.cpus(Role::MirrorIngest).to_vec();
        assert_eq!(ingest.len(), 1);
        assert!(p.idle.is_empty(), "no SMT, no idle sibling");
        for r in [
            Role::MirrorUsbOut,
            Role::CameraReceive,
            Role::CameraMapper,
            Role::MicIngest,
        ] {
            assert_eq!(p.cpus(r).len(), 1);
            assert_ne!(
                p.cpus(r),
                ingest.as_slice(),
                "{r:?} must not share the ingest core"
            );
        }
        assert!(p.cpus(Role::General).is_empty());
        assert!(p.cpus(Role::Logging).is_empty());
    }

    #[test]
    fn tiny_machines_pin_nothing() {
        for t in [topo(&[(0, 1)]), topo(&[(0, 2)]), topo(&[(0, 1); 3])] {
            let p = CpuPlan::build(&t);
            assert!(p.roles.is_empty(), "{}", p.report);
            for r in Role::ALL {
                assert!(p.cpus(r).is_empty());
            }
        }
        assert!(CpuPlan::build(&[]).roles.is_empty());
    }

    #[test]
    fn second_llc_cores_go_last_and_parking_is_ignored() {
        let mut t = topo(&[(0, 2); 8]);
        for c in t.iter_mut() {
            if c.core >= 6 {
                c.llc = 1; // a smaller second cache domain
            }
            if c.core == 1 {
                c.parked = true;
            }
        }
        let p = CpuPlan::build(&t);
        assert_eq!(core_of(&t, p.cpus(Role::MirrorIngest)[0]), 1);
        // six cores in LLC 0 cover all six needs, core 0 last, LLC 1 unused
        assert_eq!(core_of(&t, p.cpus(Role::MirrorPresent)[0]), 0);
        let used: Vec<u8> = hot()
            .iter()
            .flat_map(|r| p.cpus(*r).iter().map(|&i| core_of(&t, i)))
            .collect();
        assert!(used.iter().all(|&c| c < 6), "{used:?}");
    }

    #[test]
    fn names_round_trip_and_text_is_stable() {
        for r in Role::ALL {
            assert_eq!(Role::from_name(r.name()), Some(r));
        }
        let t = topo(&[
            (1, 2),
            (1, 2),
            (1, 2),
            (1, 2),
            (1, 2),
            (1, 2),
            (0, 1),
            (0, 1),
            (0, 1),
            (0, 1),
        ]);
        let a = CpuPlan::build(&t);
        assert_eq!(a, CpuPlan::build(&t));
        assert!(a.to_text().contains("mirror-ingest=258"), "{}", a.to_text());
        assert_eq!(a.cpus_by_name("logging"), a.cpus(Role::Logging));
        assert!(a.cpus_by_name("nope").is_empty());
    }

    #[test]
    fn this_machine_builds_a_plan() {
        let p = plan();
        eprintln!("{}\n{}", p.report, p.to_text());
    }
}
