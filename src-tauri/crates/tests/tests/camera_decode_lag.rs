//! A lagging decoder outputs only correct frames and recovers; skips without an NVIDIA GPU.
//! One test per binary run at a time: the pipeline is process-global.

fn setup() -> bool {
    // own kernel object names, so a live receiver on this machine is never touched
    std::env::set_var("CAMERAFY_TEST_NAMESPACE", format!("CamDecLag{}", std::process::id()));
    if gpu_nvidia::nvdec::load().is_err() {
        eprintln!("no NVIDIA driver: skipped");
        return false;
    }
    true
}

#[test]
fn lagging_decoder_never_outputs_a_wrong_frame() {
    if !setup() {
        return;
    }
    let o = camera_windows::options::Options::default();
    for own in [true, false] {
        match tetherly_tests::camera::selftest::decoder_lag_check(&o, own, true) {
            Ok(d) => eprintln!("{}: {d}", if own { "own parser" } else { "CUVID parser" }),
            Err(e) => panic!("{e}"),
        }
    }
}

/// The same scenarios with the surface check off: frames must differ (run with `--ignored`).
#[test]
#[ignore]
fn without_the_surface_check_frames_differ() {
    if !setup() {
        return;
    }
    let o = camera_windows::options::Options::default();
    for own in [true, false] {
        let r = tetherly_tests::camera::selftest::decoder_lag_check(&o, own, false);
        eprintln!("{}: {r:?}", if own { "own parser" } else { "CUVID parser" });
        assert!(matches!(&r, Err(e) if e.contains("differ")), "{r:?}");
    }
}
