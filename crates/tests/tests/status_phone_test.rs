//! Drives the device-status phone test (in process, with a line sink) against the loopback fake
//! phone. No WSL, no real phone.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tetherly_tests::status::fake as common;
use tetherly_tests::status::phone_test_lines;

/// `LOCALAPPDATA` is process-wide: the runs take turns.
static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn tmpdir(name: &str, log_dir: bool) -> PathBuf {
    let d = std::env::temp_dir().join(format!("device-status-pt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    if log_dir {
        std::fs::create_dir_all(d.join("StatusMirror")).unwrap();
    }
    d
}

/// The phone test's lines, one per entry.
fn sink() -> (tetherly_tests::status::Sink, Arc<Mutex<Vec<String>>>) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let l2 = lines.clone();
    (Arc::new(move |l: &str| l2.lock().unwrap().push(l.to_owned())), lines)
}

async fn run(addr: &str, args: &[&str], input: &str, tmp: &Path) -> Run {
    let _env = ENV.lock().await;
    let saved = std::env::var_os("LOCALAPPDATA");
    std::env::set_var("LOCALAPPDATA", tmp);
    let mut a: Vec<String> = vec!["--usbmux".into(), addr.into()];
    a.extend(args.iter().map(|s| s.to_string()));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    for l in input.lines() {
        tx.send(l.to_owned()).unwrap();
    }
    drop(tx);
    let (out, lines) = sink();
    let code = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        tokio::task::spawn_blocking(move || phone_test_lines(&a, out, Some(rx))),
    )
    .await
    .unwrap()
    .unwrap();
    if let Some(v) = saved {
        std::env::set_var("LOCALAPPDATA", v);
    }
    let mut stdout = lines.lock().unwrap().join("\n");
    stdout.push('\n');
    Run {
        code: Some(code),
        stdout,
        stderr: String::new(),
    }
}

fn report(tmp: &Path) -> Value {
    let dir = tmp.join("Tetherly").join("phone-test");
    let f = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let name = f.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("device-status-")
            && name.ends_with(".json")
            && name.len() == "device-status-20261110-120000.json".len(),
        "{name}"
    );
    serde_json::from_slice(&std::fs::read(f).unwrap()).unwrap()
}

fn results(r: &Value) -> Vec<(u64, String)> {
    r["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["step"].as_u64().unwrap(), s["result"].as_str().unwrap().to_owned()))
        .collect()
}

fn expect(list: &[(u64, &str)]) -> Vec<(u64, String)> {
    list.iter().map(|(n, r)| (*n, r.to_string())).collect()
}

#[tokio::test]
async fn non_interactive_json_run() {
    let fake = common::start(common::Opts::default()).await;
    let tmp = tmpdir("ni", true);
    let r = run(&fake.addr, &["--non-interactive", "--json"], "", &tmp).await;
    assert_eq!(r.code, Some(0), "{}\n{}", r.stdout, r.stderr);
    let lines: Vec<Value> = r.stdout.lines().map(|l| serde_json::from_str(l).expect(l)).collect();
    let pre: Vec<&Value> = lines.iter().filter(|l| l["event"] == "preflight").collect();
    assert_eq!(pre.len(), 6);
    assert!(
        pre.iter()
            .any(|p| p["check"] == "Apple Mobile Device Support" && p["result"] == "skip")
    );
    assert!(
        pre.iter()
            .filter(|p| p["check"] != "Apple Mobile Device Support")
            .all(|p| p["result"] == "pass"),
        "{pre:?}"
    );
    let summary = lines.last().unwrap();
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["passed"], true);
    let rep = report(&tmp);
    assert_eq!(
        results(&rep),
        expect(&[
            (1, "pass"),
            (2, "pass"),
            (3, "pass"),
            (4, "pass"),
            (5, "skip"),
            (6, "skip")
        ])
    );
    let steps = rep["steps"].as_array().unwrap();
    assert_eq!(steps[2]["measured"]["percent"], 83);
    assert!(steps[1]["measured"]["medianGapMs"].as_u64().unwrap() <= 1500);
    assert_eq!(steps[3]["measured"]["externalConnected"], true);
    // the cable: every field from lockdown, though the app answered on the link
    assert_eq!(steps[2]["measured"]["via"], "usb");
    assert!(steps[2]["measured"]["sources"].as_object().unwrap().values().all(|v| v == "lockdown"), "{}", steps[2]);
    assert_eq!(steps[3]["measured"]["pluggedInSource"], "lockdown");
    // The pairing record never shows up anywhere.
    for text in [&r.stdout, &r.stderr, &rep.to_string()] {
        assert!(!text.contains("PRIVATE KEY") && !text.contains("FAKE-HOST-ID") && !text.contains("FAKE-BUID"));
    }
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn interactive_run_on_the_cable() {
    let fake = common::start(common::Opts::default()).await;
    let tmp = tmpdir("int", true);
    // Step 3: status bar matches. Steps 5 and 6 skip: Low Power Mode and the app need Wi-Fi.
    let r = run(&fake.addr, &[], "y\n", &tmp).await;
    assert_eq!(r.code, Some(0), "{}\n{}", r.stdout, r.stderr);
    assert!(
        r.stdout.contains("Does the iPhone's status bar show 83%? [y/n]"),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("needs Wi-Fi as the phone's link"), "{}", r.stdout);
    let rep = report(&tmp);
    assert_eq!(
        results(&rep),
        expect(&[
            (1, "pass"),
            (2, "pass"),
            (3, "pass"),
            (4, "pass"),
            (5, "skip"),
            (6, "skip")
        ])
    );
    assert_eq!(rep["steps"][2]["measured"]["confirmedByEye"], true);
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn low_power_toggle_on_wifi() {
    // no cable: the preflight's usbmux checks fail, the step itself runs on the app's lines
    let fake = common::start(common::Opts {
        cycle: true,
        ..common::Opts::wifi_only()
    })
    .await;
    let tmp = tmpdir("lp", true);
    let r = run(&fake.addr, &["--step", "5"], "y\n", &tmp).await;
    assert!(r.stdout.contains("Seen: Low Power Mode"), "{}\n{}", r.stdout, r.stderr);
    let rep = report(&tmp);
    assert_eq!(results(&rep), expect(&[(5, "pass")]));
    assert!(rep["steps"][0]["measured"]["msToChangeBack"].is_u64());
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn reconnect_step_alone() {
    // Wi-Fi only: the app is the source there. With no phone on the cable the preflight skips its
    // app check, so channel 1 is the step's watch link; the run as a whole fails preflight.
    let fake = common::start(common::Opts {
        drop_conn: Some(1),
        ..common::Opts::wifi_only()
    })
    .await;
    let tmp = tmpdir("rc", true);
    let r = run(&fake.addr, &["--step", "6"], "y\n", &tmp).await;
    let rep = report(&tmp);
    assert_eq!(results(&rep), expect(&[(6, "pass")]), "{}", r.stdout);
    let m = &rep["steps"][0]["measured"];
    assert!(m["msToNoticeClose"].is_u64() && m["msToReconnect"].is_u64(), "{m}");
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn status_bar_mismatch_fails() {
    let fake = common::start(common::Opts::default()).await;
    let tmp = tmpdir("mm", true);
    let r = run(&fake.addr, &["--step", "3"], "n\n", &tmp).await;
    assert_eq!(r.code, Some(1));
    assert!(
        r.stdout.contains("FAIL: lockdown and the status bar disagree"),
        "{}",
        r.stdout
    );
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn no_phone_fails_with_hints() {
    let fake = common::start(common::Opts::no_phone())
    .await;
    let tmp = tmpdir("np", true);
    let r = run(&fake.addr, &["--non-interactive", "--from", "3"], "", &tmp).await;
    assert_eq!(r.code, Some(1));
    assert!(
        r.stdout
            .contains("connect the iPhone with the cable, unlock it and tap Trust"),
        "{}",
        r.stdout
    );
    let rep = report(&tmp);
    // 3 and 4 need the phone on the cable; 5 and 6 need a person
    assert_eq!(results(&rep), expect(&[(3, "fail"), (4, "fail"), (5, "skip"), (6, "skip")]));
    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn preflight_only_reports_install_state() {
    let fake = common::start(common::Opts::default()).await;
    let tmp = tmpdir("pf", false);
    let r = run(&fake.addr, &["--preflight-only", "--json"], "", &tmp).await;
    assert_eq!(r.code, Some(1));
    let log = r
        .stdout
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["check"] == "Log folder")
        .unwrap();
    assert_eq!(log["kind"], "install");
    assert_eq!(log["result"], "fail");
    assert!(log["hint"].as_str().unwrap().contains("Set up"));
    assert!(!tmp.join("Tetherly").exists(), "preflight-only must not write a report");
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn step_and_from_conflict() {
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let (out, _) = sink();
    assert_eq!(phone_test_lines(&args(&["--step", "1", "--from", "2"]), out.clone(), None), 2);
    assert_eq!(phone_test_lines(&args(&["--step", "9"]), out, None), 2);
}
