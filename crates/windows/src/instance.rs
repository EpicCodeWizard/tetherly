//! Test-only side-by-side copies: `TETHERLY_INSTANCE=<id>` (`[A-Za-z0-9_-]{1,32}`) keeps every
//! named kernel object, pipe, fixed port, temp file name and shared registry value of one copy
//! apart from the others in the same session. Unset (or invalid), every helper here returns its
//! input unchanged, so a normal run is exactly what it was.
//!
//! Every named object goes through [`name`]; every fixed listening port through [`port`]; any
//! per-user state outside APPDATA/LOCALAPPDATA checks [`active`] and skips or renames.

use std::sync::OnceLock;

pub const ENV: &str = "TETHERLY_INSTANCE";

fn valid(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The id, read once. None when unset or not `[A-Za-z0-9_-]{1,32}`.
pub fn id() -> Option<&'static str> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| std::env::var(ENV).ok().map(|v| v.trim().to_string()).filter(|v| valid(v))).as_deref()
}

/// A side-by-side test copy is running: skip machine or user-wide side effects.
pub fn active() -> bool {
    id().is_some()
}

/// `base` with `.<id>` appended (`Local\Tetherly.App.v1` -> `Local\Tetherly.App.v1.t3`).
pub fn name(base: &str) -> String {
    match id() {
        Some(i) => format!("{base}.{i}"),
        None => base.to_string(),
    }
}

/// [`name`] as a NUL-terminated UTF-16 string for the `W` APIs.
pub fn wide(base: &str) -> Vec<u16> {
    name(base).encode_utf16().chain(std::iter::once(0)).collect()
}

/// A fixed listening port, or 0 (any free one) in a test copy.
pub fn port(fixed: u16) -> u16 {
    if active() { 0 } else { fixed }
}

/// A file name with `-<id>` before its extension (`x.log` -> `x-t3.log`), for fixed names in
/// shared folders such as %TEMP%.
pub fn file_name(base: &str) -> String {
    let Some(i) = id() else { return base.to_string() };
    match base.rfind('.') {
        Some(d) if d > 0 => format!("{}-{i}{}", &base[..d], &base[d..]),
        _ => format!("{base}-{i}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(valid("a"));
        assert!(valid("gpui-1_X"));
        assert!(valid(&"x".repeat(32)));
        assert!(!valid(""));
        assert!(!valid(&"x".repeat(33)));
        assert!(!valid("a b"));
        assert!(!valid("a\\b"));
        assert!(!valid("a.b"));
    }

    #[test]
    fn unset_is_identity() {
        // the test runner does not set TETHERLY_INSTANCE
        if id().is_none() {
            assert_eq!(name("Local\\Tetherly.App.v1"), "Local\\Tetherly.App.v1");
            assert_eq!(port(7000), 7000);
            assert_eq!(file_name("x.log"), "x.log");
            assert_eq!(wide("A"), vec![65, 0]);
        }
    }
}
