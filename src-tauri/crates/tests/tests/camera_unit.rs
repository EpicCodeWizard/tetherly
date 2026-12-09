//! The unit self-tests (no GPU, no phone), IPC layout checks and CLI parsing.

#[test]
fn selftest_unit_suite() {
    tetherly_tests::camera::selftest::unit_all();
    let f = tetherly_tests::camera::selftest::failures();
    assert!(f.is_empty(), "{f:#?}");
}

#[test]
fn ipc_layout_matches_msvc() {
    use camera_windows::ipc::*;
    use std::mem::{offset_of, size_of};
    // values printed by an MSVC x64 build of ipc.h (offsetof / sizeof)
    assert_eq!(size_of::<SlotHeader>(), 192);
    assert_eq!(offset_of!(SlotHeader, readers), 128);
    assert_eq!(size_of::<ReaderSlot>(), 64);
    assert_eq!(size_of::<RegionHeader>(), 9408);
    assert_eq!(offset_of!(RegionHeader, publish_count), 136);
    assert_eq!(offset_of!(RegionHeader, readers), 192);
    assert_eq!(offset_of!(RegionHeader, consume), 704);
    assert_eq!(REGION_BYTES, 134_250_496);
}

#[test]
fn options_order_sensitive_flags() {
    use camera_windows::options::{GpuWait, Parsed, parse_from};
    let run = |a: &[&str]| match parse_from(
        std::iter::once("camera")
            .chain(a.iter().copied())
            .map(String::from),
    )
    .unwrap()
    {
        Parsed::Run(o) => o,
        _ => panic!("expected run"),
    };
    let o = run(&["--spin", "--block"]);
    assert!(!o.spin_stages && !o.inline_decode);
    let o = run(&["--no-boost", "--realtime-unsafe"]);
    assert!(o.realtime_class && !o.amds_boost);
    let o = run(&["--realtime-unsafe", "--no-boost"]);
    assert!(!o.realtime_class);
    let o = run(&["--no-poll-status", "--gpu-wait", "spin"]);
    assert_eq!(o.gpu_wait, GpuWait::Spin);
    let o = run(&["--gpu-wait", "spin", "--no-poll-status"]);
    assert_eq!(o.gpu_wait, GpuWait::Block);
    let o = run(&["--cams", "ds", "--no-ds"]);
    assert!(o.no_ds && o.no_mf);
    let o = run(&["--replay", "x.h264", "--dump", "d", "5"]);
    assert_eq!(o.name_override, "iPhone-Sim");
    assert_eq!((o.dump_dir.as_str(), o.dump_frames), ("d", 5));
    assert!(matches!(
        parse_from(["camera", "install", "--dry-run"].map(String::from)).unwrap(),
        Parsed::Install(a) if a.dry_run
    ));
    // Latency options: shared slot on, zero copy off, no profile request, events on by default.
    use camera_windows::options::{CopyMode, PhoneProfile};
    let o = run(&[]);
    assert!(o.shared_slot && !o.ds_zero_copy && o.latency_events);
    assert_eq!(
        (o.phone_profile, o.copy_mode),
        (PhoneProfile::None, CopyMode::Linear)
    );
    assert_eq!(o.phone_profile.wire(), None);
    let o = run(&[
        "--shared-slot",
        "off",
        "--ds-zero-copy",
        "--profile",
        "low-latency",
        "--no-latency-events",
    ]);
    assert!(!o.shared_slot && o.ds_zero_copy && !o.latency_events);
    assert_eq!(
        (o.phone_profile.wire(), o.copy_mode),
        (Some(1), CopyMode::TwoPlane2D)
    );
    assert_eq!(
        run(&["--profile", "standard"]).phone_profile.wire(),
        Some(3)
    );
    assert_eq!(run(&["--profile", "phone"]).phone_profile.wire(), Some(0));
    assert_eq!(
        run(&["--profile", "low-latency-hevc"]).phone_profile.wire(),
        Some(2)
    );
}

#[test]
fn mapper_skips_mmcss_unless_asked() {
    use camera_windows::options::{Parsed, parse_from};
    use camera_windows::tuning::{Role, hot};
    use tetherly_windows::thread::{Mmcss, THREAD_PRIORITY_TIME_CRITICAL};
    let run = |a: &[&str]| match parse_from(
        std::iter::once("camera")
            .chain(a.iter().copied())
            .map(String::from),
    )
    .unwrap()
    {
        Parsed::Run(o) => o,
        _ => panic!("expected run"),
    };
    let d = run(&[]);
    assert_eq!(hot(Role::CameraMapper, false, &d).mmcss, Mmcss::None);
    assert_eq!(
        hot(Role::CameraMapper, false, &d).fallback_priority,
        Some(THREAD_PRIORITY_TIME_CRITICAL)
    );
    assert_eq!(hot(Role::CameraReceive, false, &d).mmcss, Mmcss::ProAudio);
    assert_eq!(
        hot(Role::CameraMapper, false, &run(&["--mapper-mmcss"])).mmcss,
        Mmcss::ProAudio
    );
    assert_eq!(
        hot(
            Role::CameraMapper,
            false,
            &run(&["--mapper-mmcss", "--no-mmcss"])
        )
        .mmcss,
        Mmcss::None
    );
}
