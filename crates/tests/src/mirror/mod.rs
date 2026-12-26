//! screen-mirror: the self test, the preflight checks and the guided phone test (library code,
//! called from the host adapter).

pub mod phone_test;
pub mod selftest;

use screen_mirror_windows::api::captured;
use screen_mirror_windows::options::Options;

/// `--selftest` report, one line per check; Ok when nothing failed.
pub fn selftest(opts: &Options) -> Result<String, String> {
    let (code, text) = captured(|| selftest::run_selftest(opts));
    if code == 0 { Ok(text) } else { Err(text) }
}

/// The preflight checks as JSON, shared with `Check setup`; Ok if none failed.
pub fn preflight(install_only: bool) -> Result<String, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_default();
    let checks = phone_test::preflight_checks(&exe_dir, "");
    let keep = |id: &str| !install_only || matches!(id, "libusb0.dll" | "libusb0 bound to phone");
    let mut ok = true;
    let items: Vec<String> = checks
        .iter()
        .filter(|c| keep(c.id))
        .map(|c| {
            if !c.ok && !c.info {
                ok = false;
            }
            phone_test::check_json(c)
        })
        .collect();
    let json = format!("[{}]", items.join(","));
    if ok { Ok(json) } else { Err(json) }
}

/// `phone-test` (without the program name): the interactive guided test on the console.
pub fn phone_test_main(args: &[String]) -> i32 {
    phone_test::main(args)
}
