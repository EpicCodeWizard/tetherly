//! Compiles shaders/*.hlsl with fxc from the Windows SDK into OUT_DIR for include_bytes! in
//! presenter.rs. FXC overrides the path to fxc.exe.

use std::path::{Path, PathBuf};
use std::process::Command;

// (source, entry point, profile, output)
const SHADERS: &[(&str, &str, &str, &str)] = &[
    ("present.hlsl", "vsMain", "vs_5_0", "present_vs.cso"),
    ("present.hlsl", "psMain", "ps_5_0", "present_ps.cso"),
    ("present.hlsl", "psProbe", "ps_5_0", "present_probe_ps.cso"),
    ("present_array.hlsl", "psArray", "ps_5_0", "present_array_ps.cso"),
];

// dotted sdk version like 10.0.26100.0; other dirs in bin are skipped
fn version_key(name: &str) -> Option<Vec<u32>> {
    name.split('.').map(|p| p.parse().ok()).collect()
}

fn kits_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in [r"SOFTWARE\Microsoft\Windows Kits\Installed Roots", r"SOFTWARE\WOW6432Node\Microsoft\Windows Kits\Installed Roots"] {
        if let Ok(k) = windows_registry::LOCAL_MACHINE.open(key)
            && let Ok(root) = k.get_string("KitsRoot10")
        {
            roots.push(PathBuf::from(root));
        }
    }
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(pf) = std::env::var(var) {
            roots.push(Path::new(&pf).join("Windows Kits").join("10"));
        }
    }
    roots
}

fn find_fxc() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FXC") {
        return Some(PathBuf::from(p));
    }
    // the build script runs on the host, so this is the host arch
    let host = if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86"
    };
    let mut best: Option<(Vec<u32>, PathBuf)> = None;
    for root in kits_roots() {
        let Ok(rd) = std::fs::read_dir(root.join("bin")) else { continue };
        for e in rd.flatten() {
            let Some(ver) = e.file_name().to_str().and_then(version_key) else { continue };
            let fxc = e.path().join(host).join("fxc.exe");
            if fxc.is_file() && best.as_ref().is_none_or(|(v, _)| ver > *v) {
                best = Some((ver, fxc));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=shaders/present.hlsl");
    println!("cargo:rerun-if-changed=shaders/present_array.hlsl");
    println!("cargo:rerun-if-env-changed=FXC");

    let fxc = find_fxc().expect("fxc.exe not found: install the Windows 10/11 SDK or set FXC to its path");
    for (src, entry, profile, cso) in SHADERS {
        // /O3 matches the blobs the presenter shipped with before (byte identical)
        let output = Command::new(&fxc)
            .current_dir(manifest.join("shaders"))
            .args(["/nologo", "/O3", "/T", profile, "/E", entry, "/Fo"])
            .arg(out.join(cso))
            .arg(src)
            .output()
            .unwrap_or_else(|e| panic!("running {}: {e}", fxc.display()));
        if !output.status.success() {
            panic!(
                "fxc failed on {src} ({entry}, {profile}):\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
