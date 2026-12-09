//! `ipa-stamp hash <ios-root>` prints the source hash.
//! `ipa-stamp write <ios-root> <ipa> [bundle-version]` writes `<ipa>.json`.
//! `ipa-stamp check <ios-root> <ipa>` exits 0 when fresh, 1 when missing, unstamped or stale.
//! CI: `cargo run -p ipa-stamp -- write ios-app app/src-tauri/resources/ios/Tetherly.ipa 1.0`.
//! A build and CI tool: it is not part of tetherly.exe and never shipped.

use ipa_stamp::*;
use std::path::Path;

fn now() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    // civil date from days since 1970 (Howard Hinnant's algorithm), no date crate needed
    let (days, rem) = (s.div_euclid(86400), s.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let code = match a.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["hash", root] => match hash_sources(Path::new(root)) {
            Ok(h) => {
                println!("{h}");
                0
            }
            Err(e) => fail(&e),
        },
        ["write", root, ipa, rest @ ..] => match write_stamp(Path::new(root), Path::new(ipa), rest.first().copied().unwrap_or(""), &now()) {
            Ok(s) => {
                println!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
                0
            }
            Err(e) => fail(&e),
        },
        ["check", root, ipa] => match check(Path::new(root), Path::new(ipa)) {
            Ok(Verdict::Fresh(_)) => {
                println!("fresh");
                0
            }
            Ok(v) => {
                println!("{v:?}");
                1
            }
            Err(e) => fail(&e),
        },
        _ => fail("usage: ipa-stamp hash <ios-root> | write <ios-root> <ipa> [version] | check <ios-root> <ipa>"),
    };
    std::process::exit(code);
}

fn fail(m: &str) -> i32 {
    eprintln!("{m}");
    2
}
