//! Builds native/ into tetherfs_volume.dll with MSVC and copies it, the folder icons
//! and the WinFsp MSI next to the exe. Without the WinFsp SDK the DLL is skipped.

use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCES: &[&str] = &[
    "src/abi/abi_backend.cpp",
    "src/abi/volume_abi.cpp",
    "src/backend/entry_convert.cpp",
    "src/backend/fs_backend.cpp",
    "src/common/log.cpp",
    "src/common/path_util.cpp",
    "src/common/str_util.cpp",
    "src/protocol/tetherfs_proto.cpp",
    "src/provider/tree_cache.cpp",
    "src/winfsp/tether_volume.cpp",
];

fn copy_dir(from: &Path, to: &Path) {
    let _ = std::fs::create_dir_all(to);
    if let Ok(rd) = std::fs::read_dir(from) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                copy_dir(&p, &to.join(e.file_name()));
            } else {
                let _ = std::fs::copy(&p, to.join(e.file_name()));
            }
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // OUT_DIR is <target>/<profile>/build/<pkg>-<hash>/out, or .../build/<pkg>/<hash>/out with
    // the newer build-dir layout; the profile dir is the parent of `build` either way
    let profile_dir = out.ancestors().skip(1).find(|a| a.file_name().is_some_and(|n| n == "build")).and_then(Path::parent).unwrap().to_path_buf();
    let native = manifest.join("native");
    println!("cargo:rerun-if-changed=native/src");
    println!("cargo:rerun-if-changed=native/include");
    println!("cargo:rerun-if-changed=resources");
    println!("cargo:rerun-if-env-changed=WINFSP_DIR");

    copy_dir(&manifest.join("resources"), &profile_dir.join("resources"));
    let msi = manifest.join("third_party/winfsp/winfsp-2.1.25156.msi");
    let _ = std::fs::create_dir_all(profile_dir.join("third_party/winfsp"));
    let _ = std::fs::copy(&msi, profile_dir.join("third_party/winfsp/winfsp-2.1.25156.msi"));

    let winfsp = PathBuf::from(std::env::var("WINFSP_DIR").unwrap_or_else(|_| r"C:\Program Files (x86)\WinFsp".into()));
    if !winfsp.join("inc/winfsp/winfsp.h").exists() {
        println!("cargo:warning=WinFsp SDK not found; tetherfs_volume.dll not built (set WINFSP_DIR)");
        return;
    }
    let target = std::env::var("TARGET").unwrap();
    let Some(cl) = cc::windows_registry::find_tool(&target, "cl.exe") else {
        println!("cargo:warning=MSVC cl.exe not found; tetherfs_volume.dll not built");
        return;
    };
    let obj_dir = out.join("obj");
    let _ = std::fs::create_dir_all(&obj_dir);
    let dll = out.join("tetherfs_volume.dll");
    let mut cmd: Command = cl.to_command();
    cmd.current_dir(&native)
        .args(["/nologo", "/std:c++20", "/O2", "/Zi", "/MD", "/W4", "/WX", "/permissive-", "/EHsc", "/utf-8"])
        .args(["/external:anglebrackets", "/external:W0", "/LD"])
        .args(["/DTFV_BUILDING_DLL", "/DUNICODE", "/D_UNICODE", "/DNOMINMAX", "/D_CRT_SECURE_NO_WARNINGS"])
        .arg("/Isrc")
        .arg("/Iinclude")
        .arg(format!("/external:I{}", winfsp.join("inc").display()))
        .arg(format!("/Fo{}\\", obj_dir.display()))
        .arg(format!("/Fd{}\\", obj_dir.display()))
        .arg(format!("/Fe{}", dll.display()))
        .args(SOURCES)
        .arg("/link")
        .arg(winfsp.join("lib/winfsp-x64.lib"))
        .args(["delayimp.lib", "advapi32.lib", "shell32.lib", "ole32.lib", "/DELAYLOAD:winfsp-x64.dll", "/DEBUG"]);
    let status = cmd.status().expect("run cl.exe");
    if !status.success() {
        panic!("building tetherfs_volume.dll failed");
    }
    std::fs::copy(&dll, profile_dir.join("tetherfs_volume.dll")).expect("copy tetherfs_volume.dll");
    let _ = std::fs::copy(out.join("tetherfs_volume.pdb"), profile_dir.join("tetherfs_volume.pdb"));
    // test binaries run from target/<profile>/deps
    let _ = std::fs::copy(&dll, profile_dir.join("deps/tetherfs_volume.dll"));
    println!("cargo:rustc-env=TFV_DLL_PATH={}", dll.display());
}
