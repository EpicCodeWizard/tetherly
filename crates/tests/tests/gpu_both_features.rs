//! Camera and screen mirror in one process: one shared context, no decode errors, clean stop in
//! either order, and `--mf-gpu` texture interop that leaves the mirror's pictures unchanged.
//! Replays and in-process fakes only.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tetherly_windows::{Controller, Ctx, Host, Stream};

static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct Cap {
    lines: Mutex<Vec<String>>,
    ready: Mutex<bool>,
}

impl Host for Cap {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, _d: &str) {
        *self.ready.lock().unwrap() = true;
    }
}

struct Running {
    name: &'static str,
    cap: Arc<Cap>,
    ctl: Controller,
    t: std::thread::JoinHandle<i32>,
}

impl Running {
    fn wait_ready(&self) {
        let end = Instant::now() + Duration::from_secs(40);
        while !*self.cap.ready.lock().unwrap() {
            assert!(
                !self.t.is_finished(),
                "{} returned before ready: {:#?}",
                self.name,
                self.cap.lines.lock().unwrap()
            );
            assert!(Instant::now() < end, "{}: no ready", self.name);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn lines(&self) -> usize {
        self.cap.lines.lock().unwrap().len()
    }
    fn stop(self) -> (i32, Vec<String>, Duration) {
        let t0 = Instant::now();
        self.ctl.stop.stop();
        while !self.t.is_finished() {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "{} did not stop within 10 s",
                self.name
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let code = self.t.join().unwrap();
        let took = t0.elapsed();
        (code, self.cap.lines.lock().unwrap().clone(), took)
    }
}

fn camera_file() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(r"data\camera\1080p60_4slice_aud.h264")
}

fn mirror_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(r"..\..\..\..\screen-mirror\testdata\captures")
        .join(name)
}

fn test_env() {
    // test process only: kernel object names moved, no cameras registered
    std::env::set_var("CAMERAFY_TEST_NAMESPACE", format!("GpuSharedBoth{}", std::process::id()));
    std::env::set_var("CAMERAFY_TEST_NO_CAMERAS", "1");
}

fn start_camera() -> Running {
    let o = camera_windows::api::Options {
        replay_path: camera_file().display().to_string(),
        replay_loop: true,
        amds_boost: false,
        frame_server_boost: false,
        stats: true,
        abort_on_foreign_sockets: false,
        ..Default::default()
    };
    let cap = Arc::new(Cap::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let t = std::thread::spawn(move || camera_windows::api::run(o, ctx));
    Running {
        name: "camera",
        cap,
        ctl,
        t,
    }
}

fn start_mirror() -> Running {
    let mut o = screen_mirror_windows::api::Options::from_args(&[
        "--replay".into(),
        mirror_file("live18.vrec").display().to_string(),
        "--no-window".into(),
        "--stats".into(),
    ])
    .unwrap();
    o.boost = false;
    o.mmcss = false;
    o.pin_threads = false;
    let cap = Arc::new(Cap::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let t = std::thread::spawn(move || screen_mirror_windows::api::run(o, ctx));
    Running {
        name: "screen-mirror",
        cap,
        ctl,
        t,
    }
}

fn has(lines: &[String], s: &str) -> bool {
    lines.iter().any(|l| l.contains(s))
}

fn check_camera(lines: &[String]) {
    let d = lines
        .iter()
        .find(|l| l.starts_with("Decoder: "))
        .unwrap_or_else(|| panic!("camera: no decoder summary: {lines:#?}"));
    assert!(
        d.contains("parse errors 0, decode errors 0 (submit) 0 (status), map errors 0"),
        "camera: {d}"
    );
    assert!(has(lines, " fps | OURS"), "camera: no frames");
}

fn check_mirror(lines: &[String]) {
    let s = lines
        .iter()
        .find(|l| l.starts_with("presented "))
        .unwrap_or_else(|| panic!("mirror: no summary: {lines:#?}"));
    assert!(
        s.contains("map errors 0, copy errors 0")
            && s.contains("decode errors 0, decode status errors 0, parse errors 0"),
        "mirror: {s}"
    );
    assert!(
        !s.contains("presented 0,"),
        "mirror: nothing presented: {s}"
    );
}

#[test]
fn camera_and_mirror_share_one_context_and_stop_in_either_order() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if gpu_nvidia::Gpu::acquire(&Default::default()).is_err()
        || gpu_nvidia::nvdec::probe(0, gpu_nvidia::nvdec::ProbeContext::Shared).is_err()
    {
        eprintln!("skipped: no NVIDIA driver");
        return;
    }
    if !camera_file().exists() || !mirror_file("live18.vrec").exists() {
        eprintln!("skipped: recordings missing");
        return;
    }
    test_env();
    assert!(gpu_nvidia::wait_released(Duration::from_secs(5)));
    for camera_first in [true, false] {
        let created = gpu_nvidia::contexts_created();
        let cam = start_camera();
        cam.wait_ready();
        let mir = start_mirror();
        mir.wait_ready();
        std::thread::sleep(Duration::from_secs(5)); // both past their warm-up
        assert_eq!(
            gpu_nvidia::live_contexts(),
            1,
            "two contexts while both run"
        );
        assert_eq!(
            gpu_nvidia::contexts_created(),
            created + 1,
            "the second feature created its own context"
        );
        let (first, second) = if camera_first { (cam, mir) } else { (mir, cam) };
        let (n1, n2) = (first.name, second.name);
        let (code, lines1, took) = first.stop();
        assert_eq!(code, 0, "{n1}: {lines1:#?}");
        eprintln!("{n1} stopped first in {took:?}");
        assert!(took < Duration::from_secs(5), "{n1}: stop took {took:?}");
        let before = second.lines();
        std::thread::sleep(Duration::from_secs(2));
        assert!(second.lines() > before, "{n2} stalled after {n1} stopped");
        assert_eq!(gpu_nvidia::live_contexts(), 1);
        let (code, lines2, took) = second.stop();
        assert_eq!(code, 0, "{n2}: {lines2:#?}");
        eprintln!("{n2} stopped second in {took:?}");
        assert!(took < Duration::from_secs(5), "{n2}: stop took {took:?}");
        let (cl, ml) = if camera_first {
            (&lines1, &lines2)
        } else {
            (&lines2, &lines1)
        };
        check_camera(cl);
        check_mirror(ml);
        for l in cl
            .iter()
            .chain(ml.iter())
            .filter(|l| l.contains("GPU keepalive"))
        {
            eprintln!("  {l}");
        }
        assert!(
            gpu_nvidia::wait_released(Duration::from_secs(3)),
            "context left behind"
        );
        assert_eq!(gpu_nvidia::live_contexts(), 0);
    }
}

/// Hash of every mirror NVDEC picture of live19 (own parser) on the shared context.
fn mirror_hashes() -> Vec<u64> {
    let o = screen_mirror_windows::options::Options::default();
    let r = tetherly_tests::mirror::selftest::decode_checksums(
        &o,
        &mirror_file("live19.csrec"),
        screen_mirror_windows::options::H264Parser::Own,
        screen_mirror_windows::options::DecoderBackend::Vendor,
    )
    .unwrap();
    assert_eq!(r.errors(), 0);
    r.checksums
}

#[test]
fn mf_gpu_texture_and_mirror_interop_do_not_disturb_each_other() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if gpu_nvidia::interop::device_luid(0).is_none() || gpu_nvidia::nvdec::probe(0, gpu_nvidia::nvdec::ProbeContext::Shared).is_err() {
        eprintln!("skipped: no CUDA interop");
        return;
    }
    if !camera_file().exists() || !mirror_file("live19.csrec").exists() {
        eprintln!("skipped: recordings missing");
        return;
    }
    // the camera's MF self-test loads camerafy_mf.dll from next to this exe
    let exe_dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let dll = exe_dir.join("camerafy_mf.dll");
    if !dll.exists() {
        let built = exe_dir.parent().unwrap().join("camerafy_mf.dll");
        if !built.exists() || std::fs::copy(&built, &dll).is_err() {
            eprintln!("skipped: camerafy_mf.dll not built (cargo build -p camerafy_mf)");
            return;
        }
    }
    test_env();
    let o = camera_windows::options::Options {
        amds_boost: false,
        frame_server_boost: false,
        ..Default::default()
    };

    // each alone first: the reference pictures
    let reference = mirror_hashes();
    tetherly_tests::camera::selftest::test_mf_gpu_in_process(&o);
    assert!(
        tetherly_tests::camera::selftest::failures().is_empty(),
        "--mf-gpu alone: {:#?}",
        tetherly_tests::camera::selftest::failures()
    );

    // together, with a hold so both share one context the whole time
    let hold = gpu_nvidia::Gpu::acquire(&Default::default()).unwrap();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d2 = done.clone();
    let mirror = std::thread::spawn(move || {
        let mut runs = Vec::new();
        while !d2.load(std::sync::atomic::Ordering::SeqCst) || runs.is_empty() {
            runs.push(mirror_hashes());
        }
        runs
    });
    std::thread::sleep(Duration::from_millis(300)); // the mirror's textures are imported first
    tetherly_tests::camera::selftest::test_mf_gpu_in_process(&o);
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let runs = mirror.join().unwrap();
    let cam_fail = tetherly_tests::camera::selftest::failures();
    let mut bad = 0;
    for (i, r) in runs.iter().enumerate() {
        let first = (0..r.len().max(reference.len())).find(|&k| r.get(k) != reference.get(k));
        if let Some(k) = first {
            bad += 1;
            eprintln!("mirror run {i}: differs from picture {k}");
        }
    }
    eprintln!(
        "{} mirror decode(s) alongside --mf-gpu, {bad} differing; camera: {:?}",
        runs.len(),
        cam_fail
    );
    drop(hold);
    assert!(
        cam_fail.is_empty(),
        "--mf-gpu beside the mirror: {cam_fail:#?}"
    );
    assert_eq!(bad, 0, "the mirror's pictures changed while --mf-gpu ran");
    assert!(gpu_nvidia::wait_released(Duration::from_secs(3)));
}
