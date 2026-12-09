//! `phone-test --non-interactive --json` against the loopback usbmux fake, in this process (the
//! receiver too); no cameras created.

use tetherly_tests::camera::fake;

#[test]
fn phone_test_against_loopback_fake() {
    let Some(td) = fake::testdata() else {
        eprintln!("testdata missing; skipped");
        return;
    };
    let file = std::fs::read(td).unwrap();
    let port = fake::start(file, Default::default());
    let appdata = std::env::temp_dir().join(format!("camera-phone-test-{}", std::process::id()));
    std::env::set_var("CAMERAFY_TEST_AMDS_PORT", port.to_string());
    std::env::set_var("CAMERAFY_TEST_NAMESPACE", format!("CamerafyPt{}", std::process::id()));
    std::env::set_var("CAMERAFY_TEST_NO_CAMERAS", "1");
    std::env::set_var("LOCALAPPDATA", &appdata);
    let lines = std::sync::Mutex::new(Vec::<String>::new());
    let code = tetherly_tests::camera::api::phone_test_main(
        &["--non-interactive", "--json", "--seconds", "8"].map(String::from),
        Some(&|l: &str| lines.lock().unwrap().push(l.to_string())),
    );
    let text = lines.into_inner().unwrap().join("\n");
    eprintln!("{text}");
    let result = |id: &str| {
        text.lines()
            .find(|l| l.contains(&format!("\"id\":\"{id}\"")))
            .and_then(|l| l.split("\"result\":\"").nth(1))
            .map(|r| r[..4].to_string())
            .unwrap_or_default()
    };
    for id in ["pre:amds", "pre:phone", "pre:instance", "pre:app"] {
        assert_eq!(result(id), "PASS", "{id}");
    }
    for id in ["1", "2", "6", "7", "8"] {
        assert_eq!(result(id), "PASS", "step {id}");
    }
    for id in ["3", "4", "5"] {
        assert_eq!(result(id), "SKIP", "step {id}");
    }
    let any_fail = text.lines().any(|l| l.contains("\"result\":\"FAIL\""));
    assert_eq!(code, if any_fail { 1 } else { 0 });
    let dir = appdata.join("Tetherly").join("phone-test");
    let report = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .next()
        .expect("report written")
        .path();
    let body = std::fs::read_to_string(&report).unwrap();
    assert!(
        report
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("camera-")
    );
    assert!(body.contains("\"feature\":\"camera\"") && body.contains("\"id\":\"8\""));
    let _ = std::fs::remove_dir_all(&appdata);
}
