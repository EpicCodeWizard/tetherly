//! UI text: `crates/i18n/en.json`, with its keys and `{name}` placeholders, read
//! through the shared `i18n` crate so wording lives in one place. Every visible string goes
//! through here; code uses keys only.
//!
//! - `t("main.brand")`: a static key. No allocation: the text is a `&'static str` already.
//! - `tf("statusbar.update", &[("version", &v)])`: with placeholders filled.
//! - `tk(&format!("probe.phase.{p}"))`: a key built at run time.
//!
//! The i18n crate's `every_rust_key_exists` test scans this crate too, so a static key missing from
//! en.json fails the tests; a missing key panics in debug builds and shows the key in release.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Mutex, OnceLock};

use gpui_kit::SharedString;

/// The text for a static key.
pub fn t(key: &'static str) -> SharedString {
    SharedString::new_static(i18n::t(key))
}

/// The text for `key` with each `{name}` replaced by its value.
pub fn tf(key: &'static str, params: &[(&str, &dyn Display)]) -> SharedString {
    SharedString::from(i18n::tf(key, params))
}

/// The text for a key built at run time. Keys come from a fixed set (en.json), so interning them
/// costs one small allocation per distinct key for the life of the process.
pub fn tk(key: &str) -> SharedString {
    t(intern(key))
}

/// [`tk`] with placeholders.
pub fn tkf(key: &str, params: &[(&str, &dyn Display)]) -> SharedString {
    tf(intern(key), params)
}

/// Whether en.json has `key` (for keys built from data the backend sends).
pub fn has(key: &str) -> bool {
    i18n::has(key)
}

fn intern(key: &str) -> &'static str {
    static KEYS: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let mut m = KEYS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(k) = m.get(key) {
        return k;
    }
    let k: &'static str = Box::leak(key.to_owned().into_boxed_str());
    m.insert(key.to_owned(), k);
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_and_built_keys_read_the_same_text() {
        assert_eq!(t("common.cancel"), tk(&format!("common.{}", "cancel")));
        assert!(has("main.brand"));
        assert!(!has("main.no-such-key"));
    }

    #[test]
    fn placeholders_fill() {
        let s = tf("statusbar.update", &[("version", &"v1.2.3")]);
        assert!(s.contains("v1.2.3"), "{s}");
    }
}
