//! The protocol vectors shared with the iPhone app live in the tetherly-ios repo
//! (`protocol/test-vectors`). `TETHERLY_IOS_DIR` points at that checkout; by default it is a
//! sibling of this repo (`../tetherly-ios`). Tests that need them skip when it is missing.

use std::path::PathBuf;

pub fn vectors_dir() -> Option<PathBuf> {
    let ios = match std::env::var_os("TETHERLY_IOS_DIR") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../tetherly-ios"),
    };
    let dir = ios.join("protocol").join("test-vectors");
    if dir.is_dir() {
        Some(dir)
    } else {
        eprintln!(
            "skipped: no tetherly-ios test vectors at {} (check out tetherly-ios next to this repo or set TETHERLY_IOS_DIR)",
            dir.display()
        );
        None
    }
}
