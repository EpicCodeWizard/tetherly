//! cf_contention: shared-memory consumer latency under timed CPU, memory, GPU and PCIe load.
//!   run(&["--seconds", N, "--phases", "idle,cpu,mem,gpu,gpumem,pcie,all,idle", "--threads", N, "--high"])
//! The GPU loads are gpu_nvidia::load.

use super::windows;
use gpu_nvidia::load::{self, Ctx, GPU, GPUMEM, GPU_KERNELS, GPU_MEM_BYTES, PCIE, PCIE_BYTES};
use camera_ipc::{self as ipc, ParallelCopier, names, qpc};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::time::Duration;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::*;
use windows::core::PCWSTR;

const CPU: u32 = 1;
const MEM: u32 = 2;

static LOADS: AtomicU32 = AtomicU32::new(0);
static QUIT: AtomicBool = AtomicBool::new(false);
static CPU_WORK: AtomicU64 = AtomicU64::new(0);
static MEM_BYTES: AtomicU64 = AtomicU64::new(0);

fn quit() -> bool {
    QUIT.load(Relaxed) || camera_windows::log::quit()
}

fn cpu_load() {
    let mut x = 1.0001f64;
    let mut n = 0u64;
    while !quit() {
        if LOADS.load(Relaxed) & CPU == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        for _ in 0..100_000 {
            x = (x * 1.000_000_1 + 0.5).sqrt();
        }
        n += 100_000;
        if (n & 0xFFFFF) < 100_000 {
            CPU_WORK.fetch_add(1, Relaxed);
        }
    }
    std::hint::black_box(x);
}

fn mem_load() {
    let bytes = 128usize << 20;
    let mut a = vec![1u8; bytes];
    let mut b = vec![2u8; bytes];
    while !quit() {
        if LOADS.load(Relaxed) & MEM == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        b.copy_from_slice(&a);
        a.copy_from_slice(&b);
        MEM_BYTES.fetch_add(2 * bytes as u64, Relaxed);
    }
}

fn report(line: &str) {
    eprintln!("{line}");
}

static CONTROL: load::Control = load::Control {
    loads: &LOADS,
    quit,
    report,
};

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let k = ((p * (v.len() - 1) as f64 + 0.5) as usize).min(v.len() - 1);
    v.select_nth_unstable_by(k, |a, b| a.total_cmp(b));
    v[k]
}

pub fn run(args: &[String]) -> i32 {
    let mut seconds = 15.0f64;
    let mut phase_list = "idle,cpu,mem,gpu,gpumem,pcie,all,idle".to_string();
    let mut threads = 0u32;
    let mut high = false;
    let mut i = 0;
    let usage = || {
        eprintln!(
            "usage: cf_contention [--seconds N] [--phases idle,cpu,mem,gpu,gpumem,pcie,all,idle] [--threads N] [--high]"
        );
        2
    };
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" if i + 1 < args.len() => {
                i += 1;
                seconds = args[i].parse().unwrap_or(0.0);
            }
            "--phases" if i + 1 < args.len() => {
                i += 1;
                phase_list = args[i].clone();
            }
            "--threads" if i + 1 < args.len() => {
                i += 1;
                threads = args[i].parse().unwrap_or(0);
            }
            "--high" => high = true,
            _ => return usage(),
        }
        i += 1;
    }
    let mut phases = Vec::new();
    for n in phase_list.split(',').filter(|s| !s.is_empty()) {
        let l = match n {
            "idle" => 0,
            "cpu" => CPU,
            "mem" => MEM,
            "gpu" => GPU,
            "gpumem" => GPUMEM,
            "pcie" => PCIE,
            "all" => CPU | MEM | GPU | GPUMEM | PCIE,
            _ => {
                eprintln!("unknown phase {n}");
                return 2;
            }
        };
        phases.push((n.to_string(), l));
    }

    let sec_name = names::ds_section();
    let wn = names::wide(&sec_name);
    let Ok(sec) = (unsafe {
        OpenFileMappingW(
            (FILE_MAP_READ | FILE_MAP_WRITE).0,
            false,
            PCWSTR(wn.as_ptr()),
        )
    }) else {
        eprintln!("cannot open {sec_name} (is the receiver running?)");
        return 1;
    };
    let base =
        unsafe { MapViewOfFile(sec, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0) }.Value as *mut u8;
    if base.is_null() || !unsafe { ipc::valid_region(base) } {
        eprintln!("shared memory has a different layout (receiver from another build?)");
        return 1;
    }
    let h = unsafe { ipc::header(base) };
    let idx = ipc::claim_reader(h, ipc::KIND_TOOL);
    if idx < 0 {
        eprintln!("no free reader slot");
        return 1;
    }
    let ew = names::wide(&names::ds_event(idx as u32));
    let Ok(evt) = (unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(ew.as_ptr())) })
    else {
        eprintln!("cannot open the reader event");
        return 1;
    };
    // real-time band, like the filter's streaming thread
    ipc::raise_camera_thread();
    let mut copier = ParallelCopier::new();
    copier.start(0);
    let mut buf = vec![0u8; ipc::PAYLOAD_CAPACITY as usize];

    let mut si = Default::default();
    unsafe { windows::Win32::System::SystemInformation::GetSystemInfo(&mut si) };
    let ncpu = if threads != 0 {
        threads
    } else {
        si.dwNumberOfProcessors
    };
    if high {
        unsafe {
            let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
        }
    }
    // normal priority, like the apps that compete with a webcam
    let mut pool = Vec::new();
    for _ in 0..ncpu {
        pool.push(std::thread::spawn(cpu_load));
    }
    for _ in 0..(ncpu / 2).max(1) {
        pool.push(std::thread::spawn(mem_load));
    }
    let gpu = load::create_context();
    let ctx = *gpu.as_ref().unwrap_or(&std::ptr::null_mut());
    let gpu_ok = gpu.map(|_| ());
    match &gpu_ok {
        Ok(()) => {
            pool.push(std::thread::spawn({
                let c = Ctx(ctx);
                move || load::gpu_compute_load(c, &CONTROL)
            }));
            pool.push(std::thread::spawn({
                let c = Ctx(ctx);
                move || load::gpu_mem_load(c, &CONTROL)
            }));
            pool.push(std::thread::spawn({
                let c = Ctx(ctx);
                move || load::pcie_load(c, &CONTROL)
            }));
        }
        Err(e) => eprintln!("GPU loads disabled: {e}"),
    }
    println!(
        "cf_contention: {ncpu} CPU load threads, {} memory threads, GPU loads {}, {seconds:.0} s per phase, consumer reader {idx}",
        (ncpu / 2).max(1),
        if gpu_ok.is_ok() { "on" } else { "off" }
    );
    println!(
        "{:<7} {:>5} {:>5} | {:<21} | {:<21} | {:<21} | {:<17} | load achieved",
        "phase",
        "fps",
        "drops",
        "pipeline p50/p95/p99",
        "consumer p50/p95/p99",
        "total p50/p95/p99",
        "interval p50/p99"
    );
    let mut last = h.publish_count.load(Acquire);
    let (mut last_frame_id, mut retries) = (0u64, 0u64);
    for (name, loads) in &phases {
        if quit() {
            break;
        }
        LOADS.store(*loads, SeqCst);
        let (mut pipeline, mut consumer, mut total, mut interval) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut frames, mut gaps) = (0u64, 0u64);
        let c0 = (
            CPU_WORK.load(Relaxed),
            MEM_BYTES.load(Relaxed),
            GPU_KERNELS.load(Relaxed),
            GPU_MEM_BYTES.load(Relaxed),
            PCIE_BYTES.load(Relaxed),
        );
        // the first 1.5 s let the load ramp up: consumed, not counted
        let ramp_end = qpc::now() + qpc::us_to_ticks(1.5e6) as u64;
        let t0 = ramp_end;
        let end = t0 + qpc::us_to_ticks(seconds * 1e6) as u64;
        let mut last_copied = 0u64;
        while qpc::now() < end && !quit() {
            if ipc::wait_for_frame(h, idx, last, evt, 200, || copier.prepare(), None)
                != ipc::WaitResult::Frame
            {
                ipc::heartbeat(h, idx);
                continue;
            }
            last = h.publish_count.load(Acquire);
            let mut fi = ipc::FrameInfo::default();
            let bp = buf.as_mut_ptr();
            let ok = unsafe {
                ipc::read_latest(
                    h,
                    base,
                    &mut fi,
                    |src, s| {
                        copier.copy_nv12(
                            src,
                            s,
                            bp,
                            s.width,
                            bp.add(s.width as usize * s.height as usize),
                            s.width,
                            s.width,
                            s.height,
                        )
                    },
                    Some(&mut retries),
                )
            };
            if !ok {
                continue;
            }
            let now = qpc::now();
            let (au, pubq) = (fi.win_au_complete_qpc, fi.win_published_qpc);
            ipc::record_consumed(h, idx, &fi, retries);
            if now < ramp_end {
                last_frame_id = fi.frame_id;
                continue;
            }
            frames += 1;
            if last_frame_id != 0 && fi.frame_id > last_frame_id + 1 {
                gaps += fi.frame_id - last_frame_id - 1;
            }
            last_frame_id = fi.frame_id;
            if au != 0 && pubq >= au {
                pipeline.push(qpc::ticks_to_us((pubq - au) as i64));
            }
            if pubq != 0 && now >= pubq {
                consumer.push(qpc::ticks_to_us((now - pubq) as i64));
            }
            if au != 0 && now >= au {
                total.push(qpc::ticks_to_us((now - au) as i64));
            }
            if last_copied != 0 {
                interval.push(qpc::ticks_to_us((now - last_copied) as i64) / 1000.0);
            }
            last_copied = now;
        }
        let secs = qpc::ticks_to_us((qpc::now() - t0) as i64) / 1e6;
        let ls = secs + 1.5;
        let mut load = String::new();
        if loads & CPU != 0 {
            load += &format!(
                "cpu {:.0} Mops/s ",
                (CPU_WORK.load(Relaxed) - c0.0) as f64 * 1.048576 / ls
            );
        }
        if loads & MEM != 0 {
            load += &format!(
                "dram {:.1} GB/s ",
                (MEM_BYTES.load(Relaxed) - c0.1) as f64 / ls / 1e9
            );
        }
        if loads & GPU != 0 {
            load += &format!(
                "gpu {:.0} kernels/s ",
                (GPU_KERNELS.load(Relaxed) - c0.2) as f64 / ls
            );
        }
        if loads & GPUMEM != 0 {
            load += &format!(
                "vram {:.0} GB/s ",
                (GPU_MEM_BYTES.load(Relaxed) - c0.3) as f64 / ls / 1e9
            );
        }
        if loads & PCIE != 0 {
            load += &format!(
                "pcie {:.1} GB/s ",
                (PCIE_BYTES.load(Relaxed) - c0.4) as f64 / ls / 1e9
            );
        }
        if *loads == 0 {
            load = "-".into();
        }
        println!(
            "{:<7} {:5.1} {:5} | {:6.0} {:6.0} {:7.0} | {:6.0} {:6.0} {:7.0} | {:6.0} {:6.0} {:7.0} | {:6.1} {:8.1} ms | {load}",
            name,
            frames as f64 / secs,
            gaps,
            pct(pipeline.clone(), 0.5),
            pct(pipeline.clone(), 0.95),
            pct(pipeline, 0.99),
            pct(consumer.clone(), 0.5),
            pct(consumer.clone(), 0.95),
            pct(consumer, 0.99),
            pct(total.clone(), 0.5),
            pct(total.clone(), 0.95),
            pct(total, 0.99),
            pct(interval.clone(), 0.5),
            pct(interval, 0.99)
        );
    }
    println!(
        "(latencies in microseconds; pipeline = receiver, consumer = this app's wake + copy; total = what an app sees.\n The phone, USB and the app's own rendering are outside these numbers.)"
    );
    LOADS.store(0, SeqCst);
    QUIT.store(true, SeqCst);
    for t in pool {
        let _ = t.join();
    }
    ipc::release_reader(h, idx);
    if !ctx.is_null() {
        unsafe { load::destroy_context(ctx) };
    }
    0
}
