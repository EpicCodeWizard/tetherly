//! The CPU path ("Hardware acceleration: CPU"): the mirror's decoder front on the CPU backend
//! through `gpu::bridge`, the presenter uploading host-memory pictures. The last picture read
//! back must equal the GPU path's, byte for byte. Skips without the sample or a GPU path.

use screen_mirror_windows::options::{Keepalive, Options, PresentThread, Sync};

fn sample() -> Option<Vec<u8>> {
    let p = std::path::Path::new(r"C:\Users\<user>\Downloads\camerafywin\testdata\1080p60_cbp_1slice_aud.h264");
    match std::fs::read(p) {
        Ok(v) => Some(v[..v.len().min(8 << 20)].to_vec()),
        Err(_) => {
            eprintln!("skipped: {} not found", p.display());
            None
        }
    }
}

fn options(sync: Sync) -> Options {
    Options {
        show_window: false,
        present_thread: PresentThread::Inline,
        keepalive: Keepalive::Off,
        sync,
        ..Options::default()
    }
}

#[test]
fn cpu_pictures_equal_gpu_pictures() {
    let Some(es) = sample() else { return };
    gpu::set_pref(gpu::Pref::Gpu);
    let gpu_run = tetherly_tests::mirror::selftest::decode_and_readback(&options(Sync::CpuWait), &es);
    let Ok((gp, _, Some((gpx, w, h)))) = gpu_run else {
        eprintln!("skipped: no GPU path here ({:?})", gpu_run.err());
        gpu::set_pref(gpu::Pref::Auto);
        return;
    };
    gpu::set_pref(gpu::Pref::Cpu);
    for sync in [Sync::CpuWait, Sync::Fence] {
        let t = std::time::Instant::now();
        let (cp, errors, rb) = tetherly_tests::mirror::selftest::decode_and_readback(&options(sync), &es)
            .unwrap_or_else(|e| panic!("CPU path ({sync:?}): {e}"));
        let (cpx, cw, ch) = rb.unwrap_or_else(|| panic!("CPU path ({sync:?}): no picture read back"));
        eprintln!("CPU ({sync:?}): {cp} presented in {:.0} ms, GPU: {gp}", t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(errors, 0);
        assert_eq!(cp, gp, "pictures presented");
        assert_eq!((cw, ch), (w, h));
        assert!(cpx == gpx, "the last picture differs between the CPU and the GPU path ({sync:?})");
    }
    gpu::set_pref(gpu::Pref::Auto);
}
