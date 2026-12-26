//! --bench / --bench-micro: micro-benchmarks, then pipeline variants in two interleaved rounds.

use super::windows;
use camera_ios::{error, info};
use camera_windows::nal_scan::*;
use camera_windows::options::{CopyMode, GpuWait, Keepalive, Options};
use camera_windows::pipeline::Pipeline;
use camera_windows::precise_sleep::PreciseSleeper;
use crate::camera::selftest::find_test_data;
use camera_ipc::{self as ipc, names, qpc};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::time::Duration;

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn pctl(mut v: Vec<f64>, p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((p * v.len() as f64) as usize).min(v.len() - 1)]
}

fn us_since(t0: u64) -> f64 {
    qpc::ticks_to_us((qpc::now() - t0) as i64)
}

#[target_feature(enable = "avx2")]
unsafe fn nt_copy(d: *mut u8, s: *const u8, n: usize) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    let mut i = 0;
    unsafe {
        while i + 128 <= n {
            _mm_prefetch::<_MM_HINT_NTA>(s.add(i + 1024) as *const i8);
            let a = _mm256_load_si256(s.add(i) as *const __m256i);
            let b = _mm256_load_si256(s.add(i + 32) as *const __m256i);
            let c = _mm256_load_si256(s.add(i + 64) as *const __m256i);
            let e = _mm256_load_si256(s.add(i + 96) as *const __m256i);
            _mm256_stream_si256(d.add(i) as *mut __m256i, a);
            _mm256_stream_si256(d.add(i + 32) as *mut __m256i, b);
            _mm256_stream_si256(d.add(i + 64) as *mut __m256i, c);
            _mm256_stream_si256(d.add(i + 96) as *mut __m256i, e);
            i += 128;
        }
        _mm_sfence();
        std::ptr::copy_nonoverlapping(s.add(i), d.add(i), n - i);
    }
}

struct P(*mut u8);
unsafe impl Send for P {}
unsafe impl Sync for P {}
impl P {
    fn get(&self) -> *mut u8 {
        self.0
    }
}

fn micro_benchmarks(file: Option<&std::path::Path>) {
    info!("Micro-benchmarks:");
    {
        let n = 1_000_000;
        let t0 = qpc::now();
        let mut sink = 0u64;
        for _ in 0..n {
            sink = sink.wrapping_add(qpc::now());
        }
        std::hint::black_box(sink);
        info!(
            "  QueryPerformanceCounter: {:.1} ns per call (frequency {} Hz)",
            us_since(t0) * 1000.0 / n as f64,
            qpc::freq()
        );
    }
    if let Some(f) = file {
        let mut b = std::fs::read(f).unwrap_or_default();
        b.truncate(16 << 20);
        let n = b.len();
        let mut scanners = vec![
            ("scalar", find_start_code_scalar as FindStartCodeFn),
            ("AVX2", pick_scanner()),
        ];
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("bmi1")
        {
            scanners.push(("AVX2/30", find_start_code_avx2_step30 as FindStartCodeFn));
        }
        for (name, fnp) in scanners {
            let mut runs = Vec::new();
            let mut codes = 0;
            for _ in 0..5 {
                let t0 = qpc::now();
                let mut i = 0;
                codes = 0;
                loop {
                    let k = unsafe { fnp(b.as_ptr(), i, n) };
                    if k >= n {
                        break;
                    }
                    codes += 1;
                    i = k + 3;
                }
                runs.push(us_since(t0));
            }
            let us = median(runs);
            info!(
                "  start-code scan {name:<6}: {:6.2} GB/s ({} MB, {codes} start codes, {us:.0} us; a 1 MB IDR scans in {:.1} us)",
                n as f64 / us / 1000.0,
                n >> 20,
                us * 1048576.0 / n as f64
            );
        }
    }
    {
        let sz = 1920 * 1080 * 3 / 2;
        let mut a = vec![1u8; sz];
        let mut c = vec![2u8; sz];
        let mut runs = Vec::new();
        for r in 0..200 {
            let t0 = qpc::now();
            c.copy_from_slice(&a);
            runs.push(us_since(t0));
            a[r] = r as u8;
        }
        std::hint::black_box(&c);
        info!(
            "  memcpy 1080p NV12 (3.1 MB): p50 {:.0} us, p95 {:.0} us",
            median(runs.clone()),
            pctl(runs, 0.95)
        );
    }
    // consumer copy, cold in DRAM after the DMA: memcpy vs NT stores, 1/2/4 threads
    {
        let sz = 1920 * 1080 * 3 / 2;
        let mut src = vec![3u8; sz + 64];
        let mut dst = vec![4u8; sz + 64];
        let mut evict = vec![5u8; 64 << 20];
        let s = P(((src.as_mut_ptr() as usize + 63) & !63) as *mut u8);
        let d = P(((dst.as_mut_ptr() as usize + 63) & !63) as *mut u8);
        let avx2 = std::arch::is_x86_feature_detected!("avx2");
        for th in [1usize, 2, 4] {
            for nt in [false, true] {
                if nt && !avx2 {
                    continue;
                }
                let chunk = (sz / th + 127) & !127;
                let go = AtomicU64::new(0);
                let done = AtomicU32::new(0);
                let stop = AtomicBool::new(false);
                let copy = |off: usize| {
                    let n = if off < sz { chunk.min(sz - off) } else { 0 };
                    unsafe {
                        if nt {
                            nt_copy(d.get().add(off), s.get().add(off), n);
                        } else {
                            std::ptr::copy_nonoverlapping(s.get().add(off), d.get().add(off), n);
                        }
                    }
                };
                let mut runs = Vec::new();
                std::thread::scope(|sc| {
                    for t in 1..th {
                        let (go, done, stop, copy) = (&go, &done, &stop, &copy);
                        sc.spawn(move || {
                            let mut seen = 0;
                            while !stop.load(Relaxed) {
                                let g = go.load(Acquire);
                                if g == seen {
                                    std::hint::spin_loop();
                                    continue;
                                }
                                seen = g;
                                copy(chunk * t);
                                done.fetch_add(1, Release);
                            }
                        });
                    }
                    for _ in 0..60 {
                        for i in (0..evict.len()).step_by(64) {
                            evict[i] = evict[i].wrapping_add(1);
                        }
                        unsafe {
                            #[cfg(target_arch = "x86")]
                            use std::arch::x86::*;
                            #[cfg(target_arch = "x86_64")]
                            use std::arch::x86_64::*;
                            for i in (0..sz).step_by(64) {
                                _mm_clflush(s.0.add(i));
                            }
                            _mm_sfence();
                        }
                        done.store(0, Relaxed);
                        let t0 = qpc::now();
                        go.fetch_add(1, Release);
                        copy(0);
                        while done.load(Acquire) < th as u32 - 1 {
                            std::hint::spin_loop();
                        }
                        runs.push(us_since(t0));
                    }
                    stop.store(true, SeqCst);
                });
                info!(
                    "  cold-source frame copy, {th} thread(s), {:<9}: p50 {:4.0} us, p95 {:4.0} us",
                    if nt { "NT stores" } else { "memcpy" },
                    median(runs.clone()),
                    pctl(runs, 0.95)
                );
            }
        }
    }
    for (name, mode) in [("spin", 0), ("SetEvent/Wait", 1), ("WaitOnAddress", 2)] {
        use windows::Win32::System::Threading::*;
        let stamp = AtomicU64::new(0);
        let word = AtomicU32::new(0);
        let stop = AtomicBool::new(false);
        let ev = unsafe { CreateEventW(None, false, false, None).unwrap() };
        let evp = ev.0 as usize;
        let lat = std::sync::Mutex::new(Vec::with_capacity(2000));
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let ev = windows::Win32::Foundation::HANDLE(evp as *mut _);
                let mut seen = 0;
                while !stop.load(Relaxed) {
                    match mode {
                        0 => {
                            while word.load(Acquire) == seen && !stop.load(Relaxed) {
                                std::hint::spin_loop();
                            }
                        }
                        1 => unsafe {
                            WaitForSingleObject(ev, 100);
                        },
                        _ => {
                            let s = seen;
                            while word.load(Acquire) == seen && !stop.load(Relaxed) {
                                unsafe {
                                    let _ = WaitOnAddress(
                                        &word as *const _ as *const _,
                                        &s as *const u32 as *const _,
                                        4,
                                        Some(100),
                                    );
                                }
                            }
                        }
                    }
                    let now = qpc::now();
                    let w = word.load(Acquire);
                    if w != seen {
                        seen = w;
                        lat.lock()
                            .unwrap()
                            .push(qpc::ticks_to_us((now - stamp.load(SeqCst)) as i64));
                    }
                }
            });
            std::thread::sleep(Duration::from_millis(50));
            for _ in 0..1000 {
                stamp.store(qpc::now(), SeqCst);
                word.fetch_add(1, Release);
                unsafe {
                    if mode == 1 {
                        let _ = SetEvent(ev);
                    }
                    if mode == 2 {
                        WakeByAddressSingle(&word as *const _ as *const _);
                    }
                }
                qpc::spin_until(qpc::now() + qpc::us_to_ticks(1000.0) as u64);
            }
            stop.store(true, SeqCst);
            word.fetch_add(1, SeqCst);
            unsafe {
                let _ = SetEvent(ev);
                WakeByAddressSingle(&word as *const _ as *const _);
            }
        });
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(ev);
        }
        let l = lat.into_inner().unwrap();
        info!(
            "  wake {name:<14}: p50 {:6.2} us, p99 {:7.2} us",
            median(l.clone()),
            pctl(l, 0.99)
        );
    }
    for mode in 0..3 {
        use windows::Win32::System::Threading::*;
        unsafe {
            if mode == 1 {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }
            if mode == 2 {
                windows::Win32::Media::timeBeginPeriod(1);
            }
        }
        info!(
            "  -- timer mode: {}",
            [
                "normal thread",
                "time-critical thread",
                "time-critical + timeBeginPeriod(1)"
            ][mode]
        );
        let mut sl = PreciseSleeper::new();
        for target in [250.0, 1000.0] {
            let mut late = Vec::new();
            for _ in 0..200 {
                let d = qpc::now() + qpc::us_to_ticks(target) as u64;
                sl.sleep_until_min(d, 0.0);
                late.push(qpc::ticks_to_us(qpc::now() as i64 - d as i64));
            }
            let mx = late.iter().cloned().fold(f64::MIN, f64::max);
            info!(
                "  hi-res timer sleep {target:4.0} us{}: wakes late by p50 {:6.1} us, p99 {:6.1} us, max {mx:6.1} us",
                if sl.high_resolution() {
                    ""
                } else {
                    " (NO hi-res timer)"
                },
                median(late.clone()),
                pctl(late, 0.99)
            );
        }
        if mode == 2 {
            unsafe { windows::Win32::Media::timeEndPeriod(1) };
        }
    }
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    }
}

#[derive(Default)]
struct Measured {
    ours50: Vec<f64>,
    ours95: Vec<f64>,
    ours99: Vec<f64>,
    dec50: Vec<f64>,
    dma50: Vec<f64>,
    cons50: Vec<f64>,
}

type Apply = fn(&mut Options);

fn run_variant(
    base: &Options,
    file: &std::path::Path,
    label: &str,
    apply: Apply,
    seconds: f64,
    m: &mut Measured,
) -> bool {
    let mut o = base.clone();
    o.replay_path = file.to_string_lossy().into_owned();
    o.replay_loop = true;
    o.no_mf = true;
    o.no_ds = false;
    apply(&mut o);
    let p = match Pipeline::new(&o) {
        Ok(p) => p,
        Err(e) => {
            error!("variant {label}: {e}");
            return false;
        }
    };
    if let Err(e) = p.start_replay() {
        error!("variant {label}: {e}");
        p.stop();
        return false;
    }
    let sps = p.replay_sps();
    p.publisher
        .set_format(sps.width, sps.height, p.replay_fps() as u32, 1);
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        sc.spawn(|| {
            use windows::Win32::System::Memory::*;
            use windows::Win32::System::Threading::*;
            let wn = names::wide(&names::ds_section());
            let Ok(sec) = (unsafe {
                OpenFileMappingW(
                    FILE_MAP_ALL_ACCESS.0,
                    false,
                    windows::core::PCWSTR(wn.as_ptr()),
                )
            }) else {
                return;
            };
            let v = unsafe { MapViewOfFile(sec, FILE_MAP_ALL_ACCESS, 0, 0, 0) };
            let b = v.Value as *mut u8;
            let h = unsafe { ipc::header(b) };
            let idx = ipc::claim_reader(h, ipc::KIND_TOOL);
            let en = names::wide(&names::ds_event(idx as u32));
            let ev = unsafe {
                OpenEventW(
                    SYNCHRONIZATION_SYNCHRONIZE,
                    false,
                    windows::core::PCWSTR(en.as_ptr()),
                )
            }
            .unwrap_or_default();
            let mut buf = vec![0u8; ipc::PAYLOAD_CAPACITY as usize];
            let mut last = h.publish_count.load(SeqCst);
            let mut retries = 0u64;
            while !stop.load(Relaxed) {
                if ipc::wait_for_frame(h, idx, last, ev, 50, || {}, None) != ipc::WaitResult::Frame
                {
                    continue;
                }
                last = h.publish_count.load(SeqCst);
                let mut fi = ipc::FrameInfo::default();
                let bp = buf.as_mut_ptr();
                let ok = unsafe {
                    ipc::read_latest(
                        h,
                        b,
                        &mut fi,
                        |src, s| {
                            ipc::copy_nv12(
                                src,
                                s,
                                bp,
                                s.width,
                                bp.add((s.width * s.height) as usize),
                                s.width,
                                s.width,
                                s.height,
                            )
                        },
                        Some(&mut retries),
                    )
                };
                if ok {
                    ipc::record_consumed(h, idx, &fi, retries);
                }
            }
            ipc::release_reader(h, idx);
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(ev);
                let _ = UnmapViewOfFile(v);
                let _ = windows::Win32::Foundation::CloseHandle(sec);
            }
        });
        std::thread::sleep(Duration::from_secs_f64(seconds));
        stop.store(true, SeqCst);
    });
    p.stop();
    for s in p.telemetry.summaries() {
        match s.name {
            "OURS last byte->publish" => {
                m.ours50.push(s.p50);
                m.ours95.push(s.p95);
                m.ours99.push(s.p99);
            }
            "decode completion" => m.dec50.push(s.p50),
            "DMA (cpu)" => m.dma50.push(s.p50),
            "published -> DS consumed" => m.cons50.push(s.p50),
            _ => {}
        }
    }
    true
}

pub fn run(base: &Options) -> i32 {
    let file = if base.replay_path.is_empty() {
        find_test_data("1080p60_4slice_aud.h264")
    } else {
        Some(std::path::PathBuf::from(&base.replay_path))
    };
    micro_benchmarks(file.as_deref());
    if base.bench_micro_only {
        return 0;
    }
    let Some(file) = file else {
        error!(
            "pipeline variants need a canned stream: pass --replay <file.h264> or generate testdata (README)"
        );
        return 1;
    };
    let variants: [(&str, &str, Apply); 11] = [
        ("default", "", |_| {}),
        ("pinned staging + memcpy", "--no-host-register", |o| {
            o.host_register = false
        }),
        ("two 2D DMAs", "--copy 2d", |o| {
            o.copy_mode = CopyMode::TwoPlane2D
        }),
        ("spinning hand-offs", "--spin", |o| {
            o.spin_stages = true;
            o.inline_decode = false;
        }),
        ("GPU wait: spin", "--gpu-wait spin", |o| {
            o.gpu_wait = GpuWait::Spin
        }),
        ("GPU wait: block", "--gpu-wait block", |o| {
            o.gpu_wait = GpuWait::Block
        }),
        ("decode on its own thread", "--decode-thread", |o| {
            o.inline_decode = false
        }),
        ("no core pinning", "--no-pin", |o| o.pin_threads = false),
        ("no MMCSS", "--no-mmcss", |o| o.mmcss = false),
        ("memset keepalive", "--keepalive memset", |o| {
            o.keepalive = Keepalive::Memset
        }),
        ("no GPU keepalive", "--keepalive off", |o| {
            o.keepalive = Keepalive::Off
        }),
    ];
    // CAMERAFY_BENCH_VARIANTS=0,1,... runs a subset
    let only: Option<Vec<usize>> = std::env::var("CAMERAFY_BENCH_VARIANTS")
        .ok()
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect());
    let seconds = std::env::var("CAMERAFY_BENCH_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8.0);
    let idx: Vec<usize> = (0..variants.len())
        .filter(|i| only.as_ref().is_none_or(|o| o.contains(i)))
        .collect();
    let mut m: Vec<Measured> = (0..variants.len()).map(|_| Measured::default()).collect();
    info!(
        "\nPipeline variants: {} x 2 rounds x {seconds:.0} s each, replaying {} (first 120 frames of each run discarded)",
        idx.len(),
        file.display()
    );
    for round in 0..2 {
        let order: Vec<usize> = if round == 0 {
            idx.clone()
        } else {
            idx.iter().rev().cloned().collect()
        };
        for i in order {
            let (label, flag, apply) = variants[i];
            info!("  round {}: {label} {flag}", round + 1);
            run_variant(base, &file, label, apply, seconds, &mut m[i]);
            if camera_windows::log::quit() {
                return 1;
            }
        }
    }
    info!(
        "\n{:<26} {:<22} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "variant", "flag", "OURS p50", "p95", "p99", "decode", "DMA", "consumed"
    );
    let mut best = idx[0];
    for &i in &idx {
        let x = &m[i];
        info!(
            "{:<26} {:<22} {:9.0} {:9.0} {:9.0} {:9.0} {:9.0} {:9.1}",
            variants[i].0,
            variants[i].1,
            median(x.ours50.clone()),
            median(x.ours95.clone()),
            median(x.ours99.clone()),
            median(x.dec50.clone()),
            median(x.dma50.clone()),
            median(x.cons50.clone())
        );
        if median(x.ours50.clone()) < median(m[best].ours50.clone()) {
            best = i;
        }
    }
    info!(
        "(microseconds; OURS = last byte received -> published to shared memory; each cell is the median of 2 runs)"
    );
    info!(
        "\nFastest by OURS p50: {} {}. Differences under ~100 us are within run-to-run noise.",
        variants[best].0, variants[best].1
    );
    0
}
