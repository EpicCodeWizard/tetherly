//! cf_test_reader: a standalone shared-memory reader reporting publish to copied latency.
//!   cf_test_reader [--mf] [--frames N] [--dump file.nv12] [--spin-us N] [--threads N]

use super::windows;
use camera_ipc::{self as ipc, ParallelCopier, names, qpc};
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::*;
use windows::core::PCWSTR;

pub struct Args {
    pub mf: bool,
    pub frames: i32,
    pub dump: Option<String>,
    pub spin_us: i32,
    pub threads: u32,
}

pub fn parse(args: &[String]) -> Option<Args> {
    let mut a = Args {
        mf: false,
        frames: 600,
        dump: None,
        spin_us: -1,
        threads: 1,
    };
    let mut i = 0;
    while i < args.len() {
        let next = |i: &mut usize| {
            *i += 1;
            args.get(*i).cloned()
        };
        match args[i].as_str() {
            "--mf" => a.mf = true,
            "--frames" => a.frames = next(&mut i)?.parse().ok()?,
            "--dump" => a.dump = Some(next(&mut i)?),
            "--spin-us" => a.spin_us = next(&mut i)?.parse().ok()?,
            "--threads" => a.threads = next(&mut i)?.parse().ok()?,
            _ => return None,
        }
        i += 1;
    }
    Some(a)
}

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let k = ((p * v.len() as f64) as usize).min(v.len() - 1);
    v[k]
}

pub fn run(a: &Args) -> i32 {
    let sec_name = if a.mf {
        names::mf_section()
    } else {
        names::ds_section()
    };
    let wn = names::wide(&sec_name);
    let mut sec = None;
    for _ in 0..100 {
        sec = unsafe {
            OpenFileMappingW(
                (FILE_MAP_READ | FILE_MAP_WRITE).0,
                false,
                PCWSTR(wn.as_ptr()),
            )
        }
        .ok();
        if sec.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let Some(sec) = sec else {
        eprintln!("cannot open {sec_name} (is the receiver running?)");
        return 1;
    };
    let v = unsafe { MapViewOfFile(sec, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0) };
    let base = v.Value as *mut u8;
    if base.is_null() || !unsafe { ipc::valid_region(base) } {
        eprintln!("bad region");
        return 1;
    }
    let h = unsafe { ipc::header(base) };
    if a.spin_us >= 0 {
        h.reader_spin_us.store(a.spin_us as u32, Ordering::Relaxed);
    }
    let idx = ipc::claim_reader(h, ipc::KIND_TOOL);
    if idx < 0 {
        eprintln!("no free reader slot");
        return 1;
    }
    let en = if a.mf {
        names::mf_event(idx as u32)
    } else {
        names::ds_event(idx as u32)
    };
    let ew = names::wide(&en);
    let evt = unsafe {
        OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE,
            false,
            PCWSTR(ew.as_ptr()),
        )
        .or_else(|_| CreateEventW(None, false, false, PCWSTR(ew.as_ptr())))
        .unwrap_or_default()
    };
    ipc::raise_camera_thread();
    println!(
        "attached to {sec_name} as reader {idx} (spin {} us); waiting for {} frames",
        h.reader_spin_us.load(Ordering::Relaxed),
        a.frames
    );
    let mut buf = vec![0u8; ipc::PAYLOAD_CAPACITY as usize];
    let mut copier = ParallelCopier::new();
    copier.start(a.threads);
    println!("copy threads: {}", copier.threads());
    let (mut wake_us, mut copy_us) = (Vec::new(), Vec::new());
    let mut last = h.publish_count.load(Ordering::SeqCst);
    let (mut retries, mut last_frame_id, mut gaps) = (0u64, 0u64, 0u64);
    let mut dump = Vec::new();
    let mut n = 0;
    while n < a.frames {
        let r = ipc::wait_for_frame(h, idx, last, evt, 2000, || copier.prepare(), None);
        if r != ipc::WaitResult::Frame {
            println!("timeout waiting for frame ({n} received)");
            ipc::heartbeat(h, idx);
            if camera_windows::log::quit() {
                break;
            }
            continue;
        }
        let woke = qpc::now();
        last = h.publish_count.load(Ordering::Acquire);
        let mut fi = ipc::FrameInfo::default();
        let (mut w, mut hh) = (0, 0);
        let bp = buf.as_mut_ptr();
        let ok = unsafe {
            ipc::read_latest(
                h,
                base,
                &mut fi,
                |src, s| {
                    w = s.width;
                    hh = s.height;
                    copier.copy_nv12(
                        src,
                        s,
                        bp,
                        s.width,
                        bp.add(s.width as usize * s.height as usize),
                        s.width,
                        s.width,
                        s.height,
                    );
                },
                Some(&mut retries),
            )
        };
        let done = qpc::now();
        if !ok {
            continue;
        }
        ipc::record_consumed(h, idx, &fi, retries);
        if last_frame_id != 0 && fi.frame_id != last_frame_id + 1 {
            gaps += 1;
        }
        last_frame_id = fi.frame_id;
        wake_us.push(qpc::ticks_to_us(woke as i64 - fi.win_published_qpc as i64));
        copy_us.push(qpc::ticks_to_us(done as i64 - fi.win_published_qpc as i64));
        if a.dump.is_some() && n == a.frames - 1 {
            dump = buf[..(w as usize * hh as usize * 3 / 2)].to_vec();
        }
        n += 1;
    }
    if let Some(p) = &a.dump {
        let _ = std::fs::write(p, &dump);
    }
    ipc::release_reader(h, idx);
    if wake_us.len() > 240 {
        wake_us.drain(..120);
        copy_us.drain(..120);
    }
    println!(
        "publish->wake   p50 {:8.1}  p95 {:8.1}  p99 {:8.1}  max {:8.1} us",
        pct(wake_us.clone(), 0.5),
        pct(wake_us.clone(), 0.95),
        pct(wake_us.clone(), 0.99),
        pct(wake_us.clone(), 1.0)
    );
    println!(
        "publish->copied p50 {:8.1}  p95 {:8.1}  p99 {:8.1}  max {:8.1} us",
        pct(copy_us.clone(), 0.5),
        pct(copy_us.clone(), 0.95),
        pct(copy_us.clone(), 0.99),
        pct(copy_us.clone(), 1.0)
    );
    println!("seqlock retries {retries}, frame-id gaps {gaps}");
    copier.stop();
    unsafe {
        let _ = UnmapViewOfFile(v);
        let _ = CloseHandle(sec);
        let _ = CloseHandle(evt);
    }
    0
}
