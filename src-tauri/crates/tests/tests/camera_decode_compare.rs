//! Own and CUVID H.264 parsers decode every test stream identically, and Direct3D 11 video (an
//! AMD or Intel GPU's camera path) matches the vendor decoder; skips without an NVIDIA GPU.

#[test]
fn own_parser_matches_cuvid() {
    // own kernel object names, so a live receiver on this machine is never touched
    std::env::set_var("CAMERAFY_TEST_NAMESPACE", format!("CamDecCmp{}", std::process::id()));
    if gpu_nvidia::nvdec::load().is_err() {
        eprintln!("no NVIDIA driver: skipped");
        return;
    }
    let o = camera_windows::options::Options::default();
    tetherly_tests::camera::selftest::test_own_parser_vs_cuvid(&o);
    tetherly_tests::camera::selftest::test_dxva_vs_vendor(&o);
    let f = tetherly_tests::camera::selftest::failures();
    assert!(f.is_empty(), "{f:#?}");
}

