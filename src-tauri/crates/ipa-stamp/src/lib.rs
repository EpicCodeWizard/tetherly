//! The stale-IPA guard. `hash_sources` hashes the iOS sources; the sidecar `Tetherly.ipa.json`
//! next to the IPA records that hash, the bundle version and the build time. `tauri build` (the
//! src-tauri build script) recomputes the hash and fails when it differs.
//!
//! Hash input, stable across Windows, macOS and WSL: the files below, as paths relative to the
//! iOS root with `/` separators, sorted by byte order of that path. For each file the input gets
//! `path`, NUL, the content, NUL. Text files (extensions in [`TEXT_EXT`]) have `\r\n` and lone `\r`
//! turned into `\n` first; other files are hashed as they are. SHA-256, lower case hex.
//!
//! Files: everything under `Sources/` and `Resources/`, plus `Package.swift`, `xtool.yml`,
//! `Info.plist`, `Share-Info.plist`. Folders named `.build`, `.git`, `xtool` and files starting
//! with `.` are skipped.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const FORMAT: u32 = 1;
pub const SIDECAR: &str = "Tetherly.ipa.json";
pub const ALLOW_ENV: &str = "TETHERLY_ALLOW_STALE_IPA";
const ROOT_FILES: &[&str] = &["Package.swift", "xtool.yml", "Info.plist", "Share-Info.plist"];
const ROOT_DIRS: &[&str] = &["Sources", "Resources"];
const SKIP_DIRS: &[&str] = &[".build", ".git", "xtool", ".swiftpm"];
pub const TEXT_EXT: &[&str] = &["swift", "plist", "yml", "yaml", "h", "c", "m", "mm", "json", "strings", "entitlements", "txt", "md", "modulemap", "xcprivacy"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stamp {
    pub format: u32,
    /// SHA-256 of the sources, see the module text.
    pub hash: String,
    /// CFBundleShortVersionString of the built app (empty when unknown).
    pub bundle_version: String,
    /// RFC 3339 UTC.
    pub built_at: String,
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    for e in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        let name = e.file_name().to_string_lossy().into_owned();
        let p = e.path();
        let ty = e.file_type().map_err(|e| e.to_string())?;
        if ty.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                collect(root, &p, out)?;
            }
        } else if ty.is_file() && !name.starts_with('.') {
            let rel = p.strip_prefix(root).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
            out.push((rel, p));
        }
    }
    Ok(())
}

pub fn normalize(rel: &str, data: &[u8]) -> Vec<u8> {
    let ext = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !TEXT_EXT.contains(&ext.as_str()) {
        return data.to_vec();
    }
    let mut v = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' {
            v.push(b'\n');
            if data.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
        } else {
            v.push(data[i]);
        }
        i += 1;
    }
    v
}

/// The files that go into the hash, sorted.
pub fn source_files(ios_root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut files = Vec::new();
    for f in ROOT_FILES {
        let p = ios_root.join(f);
        if p.is_file() {
            files.push((f.to_string(), p));
        }
    }
    for d in ROOT_DIRS {
        let p = ios_root.join(d);
        if p.is_dir() {
            collect(ios_root, &p, &mut files)?;
        }
    }
    if files.is_empty() {
        return Err(format!("{} holds no iOS sources", ios_root.display()));
    }
    files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(files)
}

pub fn hash_sources(ios_root: &Path) -> Result<String, String> {
    let mut h = Sha256::new();
    for (rel, p) in source_files(ios_root)? {
        let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        h.update(rel.as_bytes());
        h.update([0]);
        h.update(normalize(&rel, &data));
        h.update([0]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn sidecar_path(ipa: &Path) -> PathBuf {
    let mut n = ipa.as_os_str().to_owned();
    n.push(".json");
    PathBuf::from(n)
}

/// Writes `<ipa>.json` for the sources at `ios_root`.
pub fn write_stamp(ios_root: &Path, ipa: &Path, bundle_version: &str, built_at: &str) -> Result<Stamp, String> {
    let s = Stamp { format: FORMAT, hash: hash_sources(ios_root)?, bundle_version: bundle_version.into(), built_at: built_at.into() };
    let text = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
    std::fs::write(sidecar_path(ipa), text).map_err(|e| format!("{}: {e}", sidecar_path(ipa).display()))?;
    Ok(s)
}

/// What the build script decides.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    Fresh(Stamp),
    /// The IPA is missing.
    Missing,
    /// No sidecar, or it cannot be read.
    Unstamped(String),
    /// The sources changed since the IPA was built.
    Stale { stamped: String, current: String },
}

pub fn check(ios_root: &Path, ipa: &Path) -> Result<Verdict, String> {
    if !ipa.is_file() {
        return Ok(Verdict::Missing);
    }
    let sc = sidecar_path(ipa);
    let stamp: Stamp = match std::fs::read_to_string(&sc).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())) {
        Ok(s) => s,
        Err(e) => return Ok(Verdict::Unstamped(format!("{}: {e}", sc.display()))),
    };
    let current = hash_sources(ios_root)?;
    Ok(if stamp.format == FORMAT && stamp.hash == current { Verdict::Fresh(stamp) } else { Verdict::Stale { stamped: stamp.hash, current } })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str, eol: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ipa-stamp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Sources/A")).unwrap();
        std::fs::create_dir_all(d.join("Sources/B")).unwrap();
        std::fs::create_dir_all(d.join("Resources")).unwrap();
        std::fs::create_dir_all(d.join(".build")).unwrap();
        std::fs::write(d.join("Package.swift"), format!("// p{eol}x{eol}")).unwrap();
        std::fs::write(d.join("Sources/A/a.swift"), format!("a{eol}b{eol}")).unwrap();
        std::fs::write(d.join("Sources/B/b.swift"), "b").unwrap();
        std::fs::write(d.join("Resources/AppIcon.png"), [0x89, b'P', 13, 10, 0]).unwrap();
        std::fs::write(d.join(".build/junk.swift"), "ignored").unwrap();
        d
    }

    #[test]
    fn line_endings_do_not_change_the_hash_but_content_does() {
        let (a, b) = (tree("lf", "\n"), tree("crlf", "\r\n"));
        assert_eq!(hash_sources(&a).unwrap(), hash_sources(&b).unwrap());
        std::fs::write(a.join("Sources/B/b.swift"), "c").unwrap();
        assert_ne!(hash_sources(&a).unwrap(), hash_sources(&b).unwrap());
    }

    #[test]
    fn binary_files_are_hashed_raw_and_build_folders_are_skipped() {
        let a = tree("bin", "\n");
        let h = hash_sources(&a).unwrap();
        std::fs::write(a.join("Resources/AppIcon.png"), [0x89, b'P', 10, 0]).unwrap();
        assert_ne!(h, hash_sources(&a).unwrap());
        let h2 = hash_sources(&a).unwrap();
        std::fs::write(a.join(".build/junk.swift"), "other").unwrap();
        assert_eq!(h2, hash_sources(&a).unwrap());
        let names: Vec<String> = source_files(&a).unwrap().into_iter().map(|f| f.0).collect();
        assert_eq!(names, ["Package.swift", "Resources/AppIcon.png", "Sources/A/a.swift", "Sources/B/b.swift"]);
    }

    #[test]
    fn known_vector() {
        // sha256("Package.swift\0x\n\0")
        let d = std::env::temp_dir().join(format!("ipa-stamp-vec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("Package.swift"), "x\r\n").unwrap();
        let mut h = Sha256::new();
        h.update(b"Package.swift\0x\n\0");
        let want: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hash_sources(&d).unwrap(), want);
    }

    #[test]
    fn check_reports_missing_unstamped_fresh_and_stale() {
        let a = tree("check", "\n");
        let ipa = a.join("Tetherly.ipa");
        assert_eq!(check(&a, &ipa).unwrap(), Verdict::Missing);
        std::fs::write(&ipa, b"zip").unwrap();
        assert!(matches!(check(&a, &ipa).unwrap(), Verdict::Unstamped(_)));
        write_stamp(&a, &ipa, "1.0", "2026-11-13T00:00:00Z").unwrap();
        assert!(matches!(check(&a, &ipa).unwrap(), Verdict::Fresh(s) if s.bundle_version == "1.0"));
        std::fs::write(a.join("Sources/B/b.swift"), "changed").unwrap();
        assert!(matches!(check(&a, &ipa).unwrap(), Verdict::Stale { .. }));
    }
}
