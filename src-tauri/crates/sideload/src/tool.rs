//! `tetherly.exe --tool sideload <verb>`: developer and CI steps that make the IPA. They are not
//! part of the user's setup.
//!
//! | Verb | Does |
//! |---|---|
//! | `make-ipa [--app <Tetherly.app>] [--ios <tetherly-ios>] [--out <ipa>]` | Packs the xtool build into the IPA and writes `<ipa>.json` (the stamp) |
//! | `stamp [--ios <tetherly-ios>] [--ipa <ipa>]` | Writes the stamp of an IPA that was made elsewhere |
//! | `hash [--ios <tetherly-ios>]` | Logs the hash of the iOS sources |
//! | `check [--ios <tetherly-ios>] [--ipa <ipa>]` | Exit 0 when the IPA matches the sources |
//!
//! The exe has no console: every result line goes to `sideload.log` and the exit code is 0 (ok),
//! 1 (failed) or 2 (bad options). Defaults point into the source tree (the iOS sources in
//! `TETHERLY_IOS_DIR` or `../tetherly-ios`) and only work in a developer build.

use crate::ipa;
use std::path::PathBuf;

fn flag(args: &[String], name: &str) -> Option<PathBuf> {
    args.windows(2).find(|w| w[0] == name).map(|w| PathBuf::from(&w[1]))
}

/// The desktop repo's root.
fn tree() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("..")
}

pub fn run(args: &[String]) -> i32 {
    let logger = crate::log::Logger::system();
    let say = |s: String| logger.write_line(&format!("[tool] {s}"));
    let Some((verb, rest)) = args.split_first() else {
        say("usage: --tool sideload make-ipa|stamp|hash|check".into());
        return 2;
    };
    let ios = flag(rest, "--ios").unwrap_or_else(|| ipa_stamp::ios_root(&tree()));
    let ipa_path = flag(rest, "--ipa").or_else(|| flag(rest, "--out")).unwrap_or_else(|| tree().join("src-tauri").join("resources").join("ios").join("Tetherly.ipa"));
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let result: Result<String, String> = match verb.as_str() {
        "make-ipa" => {
            let app = flag(rest, "--app").unwrap_or_else(|| ios.join("xtool").join("Tetherly.app"));
            ipa::pack_app(&app, &ipa_path).and_then(|info| {
                let s = ipa_stamp::write_stamp(&ios, &ipa_path, info.version.as_deref().unwrap_or(""), &now)?;
                Ok(format!("{} with {} bundle ids, hash {}", ipa_path.display(), info.app_id_count(), s.hash))
            })
        }
        "stamp" => ipa::read_info(&ipa_path).and_then(|info| ipa_stamp::write_stamp(&ios, &ipa_path, info.version.as_deref().unwrap_or(""), &now).map(|s| format!("stamped {}: {}", ipa_path.display(), s.hash))),
        "hash" => ipa_stamp::hash_sources(&ios),
        "check" => ipa_stamp::check(&ios, &ipa_path).and_then(|v| match v {
            ipa_stamp::Verdict::Fresh(s) => Ok(format!("fresh: {}", s.hash)),
            other => Err(format!("{other:?}")),
        }),
        _ => {
            say(format!("no such verb: {verb}"));
            return 2;
        }
    };
    match result {
        Ok(m) => {
            say(format!("{verb}: {m}"));
            0
        }
        Err(e) => {
            say(format!("{verb} failed: {e}"));
            1
        }
    }
}
