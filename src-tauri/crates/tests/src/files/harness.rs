//! The integration tests' child mount. A WinFsp volume must not be touched from the
//! process that serves it, so a test starts its own test binary again with only the
//! ignored `child_mount_host` test, which serves the mount as `--tool files-windows mount`
//! does in tetherly.exe.

use std::process::Command;
use std::sync::Arc;

use tetherly_windows::{Ctx, StdioHost};

/// Carries the mount arguments to the child, separated by U+001F.
pub const ARGS_ENV: &str = "TETHERLY_TEST_CHILD_MOUNT";

/// A `Command` for this test binary as the child mount; add pipes and env, then spawn.
pub fn child_mount(args: &[String]) -> Command {
    let me = std::env::current_exe().expect("test exe path");
    let mut c = Command::new(me);
    c.args(["child_mount_host", "--exact", "--ignored", "--nocapture", "--test-threads=1"]);
    c.env(ARGS_ENV, args.join("\u{1f}"));
    c
}

/// The body of each test file's ignored `child_mount_host`: a no-op unless started by
/// `child_mount`; then it serves the mount and ends the process with its code.
pub fn child_mount_host() {
    let Ok(joined) = std::env::var(ARGS_ENV) else { return };
    let args: Vec<String> = joined.split('\u{1f}').map(str::to_string).collect();
    let (ctx, _ctl) = Ctx::new(Arc::new(StdioHost));
    let rc = files_windows::child::mount_main(&args, ctx);
    std::process::exit(rc);
}
