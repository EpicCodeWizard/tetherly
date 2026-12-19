//! Every user-facing string Tetherly shows, read from the same `app/src/i18n/en.json` the
//! frontend uses, so wording is edited in one place. Keys are dotted paths into its groups:
//! `t("setup.forgetNotice")`. A missing key panics in debug builds and tests, and shows the key
//! itself in release.

use std::collections::HashMap;
use std::sync::OnceLock;

const EN: &str = include_str!("../../../../src/i18n/en.json");

fn table() -> &'static HashMap<String, String> {
    static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let root: serde_json::Value = serde_json::from_str(EN).expect("en.json is not valid JSON");
        let mut map = HashMap::new();
        flatten(&root, String::new(), &mut map);
        map
    })
}

fn flatten(node: &serde_json::Value, prefix: String, out: &mut HashMap<String, String>) {
    match node {
        serde_json::Value::Object(obj) => {
            for (k, v) in obj {
                let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(v, key, out);
            }
        }
        serde_json::Value::String(s) => {
            out.insert(prefix, s.clone());
        }
        other => panic!("en.json: {prefix} is not a string or group: {other}"),
    }
}

/// Whether `key` is in en.json.
pub fn has(key: &str) -> bool {
    table().contains_key(key)
}

/// The text for `key`.
pub fn t(key: &'static str) -> &'static str {
    match table().get(key) {
        Some(s) => s.as_str(),
        None => missing(key),
    }
}

/// The text for `key` with each `{name}` replaced by its value in `params`.
pub fn tf(key: &'static str, params: &[(&str, &dyn std::fmt::Display)]) -> String {
    fill(t(key), params)
}

fn fill(text: &str, params: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after.find('}');
        let name = close.map(|c| &after[..c]);
        match name.and_then(|n| params.iter().find(|(p, _)| *p == n)) {
            Some((_, value)) => {
                use std::fmt::Write;
                let _ = write!(out, "{value}");
                rest = &after[close.unwrap() + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(debug_assertions)]
fn missing(key: &'static str) -> &'static str {
    panic!("i18n: en.json has no key {key:?}")
}

#[cfg(not(debug_assertions))]
fn missing(key: &'static str) -> &'static str {
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn fills_params() {
        assert_eq!(fill("Forget {name} on {pc}", &[("name", &"Ana"), ("pc", &3)]), "Forget Ana on 3");
        assert_eq!(fill("no {x} here {", &[]), "no {x} here {");
    }

    #[test]
    fn en_json_parses() {
        assert!(!table().is_empty());
    }

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if p.is_dir() {
                if !matches!(name, "target" | "_old" | "vendor" | "3rdparty" | "node_modules" | "i18n") {
                    rust_files(&p, out);
                }
            } else if name.ends_with(".rs") {
                out.push(p);
            }
        }
    }

    /// Every `t("...")` / `tf("...")` key in the app's Rust exists in en.json.
    #[test]
    fn every_rust_key_exists() {
        let src_tauri = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        rust_files(&src_tauri.join("src"), &mut files);
        rust_files(&src_tauri.join("crates"), &mut files);
        let mut missing = Vec::new();
        let mut seen = 0;
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap_or_default();
            for key in keys_in(&text) {
                seen += 1;
                if !has(key) {
                    missing.push(format!("{}: {key}", f.display()));
                }
            }
        }
        assert!(missing.is_empty(), "keys missing from en.json:\n{}", missing.join("\n"));
        let _ = seen;
    }

    /// The first string argument of each `t(` / `tf(` call (also `i18n::t(`) whose text is a
    /// dotted key.
    fn keys_in(text: &str) -> Vec<&str> {
        let mut keys = Vec::new();
        let bytes = text.as_bytes();
        for (i, _) in text.match_indices("t(\"").chain(text.match_indices("tf(\"")) {
            let call_len = if text[i..].starts_with("tf(") { 4 } else { 3 };
            let prev = if i == 0 { b' ' } else { bytes[i - 1] };
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                continue;
            }
            let start = i + call_len;
            let Some(end) = text[start..].find('"') else { continue };
            let key = &text[start..start + end];
            if key.contains('.') && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') {
                keys.push(key);
            }
        }
        keys
    }

    #[test]
    fn key_scanner() {
        let src = r#"let a = t("setup.title"); tf("x.y", &[]); i18n::t("a.b"); format("no.key"); at("z.z")"#;
        assert_eq!(keys_in(src), vec!["setup.title", "a.b", "x.y"]);
    }
}
