//! TetherFS's log (`logging::file::TETHERFS`): stderr or a host sink, plus, once a path is set,
//! the log file (%LOCALAPPDATA%\Tether\cache\logs\tetherfs.log). The volume DLL logs through it.

use logging::file::TETHERFS;

/// Where log lines go instead of stderr while a host runs the feature in process.
pub use logging::file::Sink;

/// Routes log lines to `sink` until `clear_sink` with the returned token. The most recent caller
/// wins (the sink is process-wide, like the log file).
pub fn set_sink(sink: Sink) -> u64 {
    TETHERFS.set_sink(sink)
}

/// Back to stderr, unless someone else set a sink since.
pub fn clear_sink(token: u64) {
    TETHERFS.clear_sink(token);
}

pub fn set_log_file(path: &str) {
    TETHERFS.set_log_file(path);
}

pub fn log_line(line: &str) {
    TETHERFS.log_line(line);
}

/// TetherFS's `logf!`: one timestamped line.
#[macro_export]
macro_rules! logf {
    ($($arg:tt)*) => { $crate::log::log_line(&format!($($arg)*)) };
}
