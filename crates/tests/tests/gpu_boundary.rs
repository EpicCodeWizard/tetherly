//! GPU boundary: feature crates (everything but `crates/gpu/**`, `crates/tests`, `crates/_old`)
//! reach GPUs only through the `gpu` crate. Fails when one depends
//! on a backend crate or names a vendor API in code: CUDA / CUVID / NVDEC / NVJPEG / NVENC,
//! AMF, QSV (MFX, oneVPL), their DLLs, or a PCI vendor id. Comments are not checked; string
//! literals only for DLL names.

use std::path::{Path, PathBuf};

const BACKEND_CRATES: [&str; 6] = ["gpu-nvidia", "gpu-amd", "gpu-intel", "gpu-cpu", "gpu-general", "gpu-core"];

fn root() -> PathBuf {
    // crates/tests -> the repo root
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

/// Feature crate directories (each holding a Cargo.toml) and the host app.
fn feature_dirs() -> Vec<PathBuf> {
    let crates = root().join("crates");
    // the app itself is crates/tetherly-core and crates/tetherly-gpui
    let mut out: Vec<PathBuf> = Vec::new();
    let mut stack = vec![crates.clone()];
    while let Some(d) = stack.pop() {
        let rel = d.strip_prefix(&crates).unwrap().to_string_lossy().replace('\\', "/");
        let first = rel.split('/').next().unwrap_or("");
        // vendor/: upstream crates kept as patches (gpui's renderer names adapters by pci id), like third_party
        if matches!(first, "gpu" | "tests" | "_old")
            || rel.contains("target")
            || rel.contains("node_modules")
            || rel.split('/').any(|p| p == "vendor")
        {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        if d != crates && d.join("Cargo.toml").exists() {
            out.push(d.clone());
        }
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            }
        }
    }
    out
}

/// Rust files of a crate directory, not descending into nested crates.
fn rust_files(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
    if !top && dir.join("Cargo.toml").exists() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if !matches!(name.as_str(), "target" | "node_modules" | "gen" | "crates" | "third_party") {
                rust_files(&p, false, out);
            }
        } else if name.ends_with(".rs") {
            out.push(p);
        }
    }
}

/// (code with comments and string contents blanked, string literal contents).
fn split_code(src: &str) -> (String, String) {
    let b = src.as_bytes();
    let (mut code, mut strs) = (String::with_capacity(b.len()), String::new());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == b'"' || (c == b'r' && matches!(b.get(i + 1), Some(b'"' | b'#')) && !prev_ident(b, i)) {
            // string or raw string
            let mut hashes = 0;
            if c == b'r' {
                i += 1;
                while b.get(i) == Some(&b'#') {
                    hashes += 1;
                    i += 1;
                }
            }
            i += 1;
            while i < b.len() {
                if c == b'"' && b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'"' && b[i + 1..].iter().take(hashes).filter(|&&h| h == b'#').count() == hashes {
                    i += 1 + hashes;
                    break;
                }
                strs.push(b[i] as char);
                i += 1;
            }
            strs.push('\n');
            code.push_str("\"\"");
        } else if c == b'\'' && b.get(i + 2) == Some(&b'\'') {
            code.push_str("' '");
            i += 3;
        } else {
            code.push(c as char);
            i += 1;
        }
    }
    (code, strs)
}

fn prev_ident(b: &[u8], i: usize) -> bool {
    i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
}

/// Vendor names an identifier may not contain.
fn vendor_ident(id: &str) -> Option<&'static str> {
    let l = id.to_ascii_lowercase();
    for (pat, why) in [
        ("gpu_nvidia", "gpu-nvidia crate"),
        ("gpu_amd", "gpu-amd crate"),
        ("gpu_intel", "gpu-intel crate"),
        ("gpu_cpu", "gpu-cpu crate"),
        ("gpu_general", "gpu-general crate (use gpu::d3d11)"),
        ("gpu_core", "gpu-core crate (use gpu)"),
        ("cuda", "CUDA"),
        ("cuvid", "CUVID"),
        ("nvdec", "NVDEC"),
        ("nvjpeg", "NVJPEG"),
        ("nvenc", "NVENC"),
        ("nvcuda", "CUDA"),
        ("onevpl", "oneVPL"),
        ("libvpl", "oneVPL"),
    ] {
        if l.contains(pat) {
            return Some(why);
        }
    }
    let bytes = id.as_bytes();
    // cuMemcpy..., CUresult / CUdeviceptr, CU_EVENT_...
    if id.len() > 2 && id.starts_with("cu") && bytes[2].is_ascii_uppercase() {
        return Some("CUDA driver API");
    }
    if id.len() > 2 && id.starts_with("CU") && (bytes[2].is_ascii_lowercase() || bytes[2] == b'_') {
        return Some("CUDA type or constant");
    }
    if id.starts_with("AMF") && id.len() > 3 && (bytes[3].is_ascii_uppercase() || bytes[3] == b'_') || l.starts_with("amf_") {
        return Some("AMD AMF");
    }
    if l.starts_with("mfx") {
        return Some("Intel QSV (MFX)");
    }
    None
}

fn idents(code: &str) -> impl Iterator<Item = &str> {
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|s| !s.is_empty())
}

fn check_source(path: &Path, src: &str, bad: &mut Vec<String>) {
    let (code, strs) = split_code(src);
    for (n, line) in code.lines().enumerate() {
        for id in idents(line) {
            let low = id.to_ascii_lowercase();
            if matches!(low.as_str(), "0x10de" | "0x1002" | "0x8086") {
                bad.push(format!("{}:{}: PCI vendor id {id}", path.display(), n + 1));
            } else if let Some(why) = vendor_ident(id) {
                bad.push(format!("{}:{}: {id} ({why})", path.display(), n + 1));
            }
        }
    }
    let s = strs.to_ascii_lowercase();
    for dll in ["nvcuda", "nvcuvid", "nvjpeg", "nvencodeapi", "amfrt", "libmfx", "libvpl"] {
        if s.contains(dll) {
            bad.push(format!("{}: loads {dll} (vendor DLL)", path.display()));
        }
    }
}

fn check_manifest(path: &Path, bad: &mut Vec<String>) {
    let Ok(t) = std::fs::read_to_string(path) else { return };
    for (n, line) in t.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("");
        let key = line.split('=').next().unwrap_or("").trim();
        if BACKEND_CRATES.contains(&key) || BACKEND_CRATES.iter().any(|c| line.contains(&format!("package = \"{c}\""))) {
            bad.push(format!("{}:{}: depends on {key} (depend on `gpu` only)", path.display(), n + 1));
        }
    }
}

#[test]
fn feature_crates_use_only_the_gpu_crate() {
    let dirs = feature_dirs();
    assert!(dirs.len() > 10, "found only {} crates under {}", dirs.len(), root().display());
    let mut bad = Vec::new();
    for d in &dirs {
        check_manifest(&d.join("Cargo.toml"), &mut bad);
        let mut files = Vec::new();
        if d == &root() {
            rust_files(&d.join("src"), true, &mut files);
            files.push(d.join("build.rs"));
        } else {
            rust_files(d, true, &mut files);
        }
        for f in files {
            if let Ok(src) = std::fs::read_to_string(&f) {
                check_source(&f, &src, &mut bad);
            }
        }
    }
    assert!(bad.is_empty(), "vendor-specific GPU code outside crates/gpu:\n{}", bad.join("\n"));
}

#[test]
fn the_checker_catches_what_it_should() {
    let mut bad = Vec::new();
    let p = Path::new("x.rs");
    check_source(p, "use gpu_nvidia::nvdec;\nlet r: CUresult = cuMemcpy(0x10DE);\nlet s = \"nvcuvid.dll\";", &mut bad);
    assert!(bad.len() >= 5, "{bad:?}");
    let mut ok = Vec::new();
    check_source(p, "// gpu_nvidia in a comment, CUDA\nlet cut = cube(\"NVIDIA\"); let s = \"CUDA says hi\";", &mut ok);
    assert!(ok.is_empty(), "{ok:?}");
}
