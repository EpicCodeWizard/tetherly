//! Injects a short git sha (`BLUESINK_GIT_SHA`) for the speaker's `version()` (doctor); builds fine without git.

use std::process::Command;

fn main() {
    let sha = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=BLUESINK_GIT_SHA={sha}");
    println!("cargo:rerun-if-changed=build.rs");
}
