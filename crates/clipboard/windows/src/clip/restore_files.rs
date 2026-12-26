//! File names, CF_HDROP layout and session folders for received files.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::restore_plan::Existing;
use crate::core::ClipRepresentation;

const RESERVED: [&str; 30] = [
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

const MAX_NAME_CHARS: usize = 200;

pub fn default_root() -> PathBuf {
    std::env::temp_dir().join(tetherly_windows::instance::file_name("Tetherly")).join("clipboard").join("received")
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn take_utf16(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        let l = c.len_utf16();
        if used + l > n {
            break;
        }
        used += l;
        out.push(c);
    }
    out
}

pub fn sanitize(name: Option<&str>) -> String {
    let s = name.unwrap_or("");
    let s = match s.rfind(['/', '\\']) {
        Some(i) => &s[i + 1..],
        None => s,
    };
    let s: String = s.chars().map(|c| if (c as u32) < 32 || c as u32 == 127 || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let mut s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() || s.chars().all(|c| c == '.') {
        s = "file".into();
    }
    let stem = s.split('.').next().unwrap_or("").trim_end_matches(' ');
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem) || r.to_lowercase() == stem.to_lowercase()) {
        s = format!("_{s}");
    }
    if utf16_len(&s) > MAX_NAME_CHARS {
        let mut ext = super::shell::extension(&s).to_string();
        if utf16_len(&ext) > 20 {
            ext.clear();
        }
        let head = take_utf16(&s, MAX_NAME_CHARS - utf16_len(&ext));
        s = head.trim_end_matches(['.', ' ']).to_string() + &ext;
    }
    s
}

pub fn unique_names(names: &[Option<String>], exists: Option<&dyn Fn(&str) -> bool>) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for raw in names {
        let n = sanitize(raw.as_deref());
        let ext = super::shell::extension(&n).to_string();
        let stem = n[..n.len() - ext.len()].to_string();
        let mut cand = n.clone();
        let mut i = 2;
        while used.contains(&cand.to_lowercase()) || exists.is_some_and(|f| f(&cand)) {
            cand = format!("{stem} ({i}){ext}");
            i += 1;
        }
        used.insert(cand.to_lowercase());
        out.push(cand);
    }
    out
}

/// Reads the old file only when the sizes match; anything unreadable counts as different.
pub fn existing(path: &Path, rep: &ClipRepresentation) -> Existing {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Existing::Nothing,
        Ok(m) if m.is_file() && m.len() == rep.length => {
            if same_bytes(path, rep).unwrap_or(false) {
                Existing::Same
            } else {
                Existing::Different
            }
        }
        _ => Existing::Different,
    }
}

fn same_bytes(path: &Path, rep: &ClipRepresentation) -> std::io::Result<bool> {
    fn fill(r: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            match r.read(&mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }
    if let Some(b) = rep.bytes() {
        return Ok(std::fs::read(path)? == b[..]);
    }
    let mut a = std::fs::File::open(path)?;
    let mut b = rep.open_read()?;
    let (mut x, mut y) = (vec![0u8; 256 * 1024], vec![0u8; 256 * 1024]);
    loop {
        let (n, m) = (fill(&mut a, &mut x)?, fill(&mut *b, &mut y)?);
        if n != m || x[..n] != y[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

pub fn build_hdrop<S: AsRef<str>>(paths: &[S]) -> Vec<u8> {
    let mut b = vec![0u8; 20];
    b[0..4].copy_from_slice(&20i32.to_le_bytes());
    b[16..20].copy_from_slice(&1i32.to_le_bytes());
    for p in paths {
        for u in p.as_ref().encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        b.extend_from_slice(&[0, 0]);
    }
    b.extend_from_slice(&[0, 0]);
    b
}

pub fn new_session_name() -> String {
    let now = chrono::Utc::now();
    format!("{}-{}", now.format("%Y%m%d-%H%M%S-%3f"), &crate::core::new_guid_hex()[..6])
}

pub fn cleanup_stale(root: &Path, max_age: Duration, keep: Option<&Path>) -> usize {
    let Ok(rd) = std::fs::read_dir(root) else { return 0 };
    let mut removed = 0;
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_dir() || keep.is_some_and(|k| k == p) {
            continue;
        }
        let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
        if age.is_some_and(|a| a < max_age) {
            continue;
        }
        if try_delete(&p) {
            removed += 1;
        }
    }
    removed
}

pub fn try_delete(dir: &Path) -> bool {
    std::fs::remove_dir_all(dir).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_and_dedups() {
        assert_eq!(sanitize(Some(r"..\evil/na<me>.txt")), "na_me_.txt");
        assert_eq!(sanitize(Some("CON.txt")), "_CON.txt");
        assert_eq!(sanitize(Some("...")), "file");
        assert_eq!(sanitize(None), "file");
        let names = unique_names(&[Some("a.txt".into()), Some("A.TXT".into()), Some("a.txt".into())], None);
        assert_eq!(names, vec!["a.txt", "A (2).TXT", "a (3).txt"]);
    }

    #[test]
    fn existing_compares_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("phone test.pdf");
        let data: Vec<u8> = (0..600 * 1024u32).map(|i| (i * 31 % 253) as u8).collect();
        let mem = ClipRepresentation::from_bytes("com.adobe.pdf", data.clone(), Some("phone test.pdf".into()), None, false);
        assert_eq!(existing(&p, &mem), Existing::Nothing);
        std::fs::write(&p, &data).unwrap();
        let spilled = dir.path().join("spill.bin");
        std::fs::write(&spilled, &data).unwrap();
        let file = ClipRepresentation::from_file("com.adobe.pdf", &spilled, Some("phone test.pdf".into()), None, false).unwrap();
        assert_eq!(existing(&p, &mem), Existing::Same);
        assert_eq!(existing(&p, &file), Existing::Same);
        let mut other = data.clone();
        *other.last_mut().unwrap() ^= 1;
        std::fs::write(&spilled, &other).unwrap();
        let file = ClipRepresentation::from_file("com.adobe.pdf", &spilled, Some("phone test.pdf".into()), None, false).unwrap();
        assert_eq!(existing(&p, &file), Existing::Different);
        let short = ClipRepresentation::from_bytes("com.adobe.pdf", data[..10].to_vec(), None, None, false);
        assert_eq!(existing(&p, &short), Existing::Different);
        assert_eq!(existing(dir.path(), &short), Existing::Different, "a folder is never reused");
    }
}
