// Copies the cbpng bundle (native\imaging) next to the built exe (tetherly.exe) as imaging\.
use std::path::{Path, PathBuf};

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    // mirror, not merge: DLLs dropped from the bundle must not linger next to the exe
    for e in std::fs::read_dir(dst)? {
        let e = e?;
        if !src.join(e.file_name()).exists() {
            let _ = if e.file_type()?.is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
        }
    }
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &to)?;
        } else {
            let same = std::fs::metadata(&to).map(|m| m.len()).ok() == Some(e.metadata()?.len());
            if !same {
                std::fs::copy(e.path(), &to)?;
            }
        }
    }
    Ok(())
}

fn main() {
    println!("cargo:rerun-if-changed=native/imaging");
    let src = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("native").join("imaging");
    if !src.join("cbpng.dll").exists() {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // OUT_DIR is <target>\<profile>\build\<pkg>-<hash>\out, or ...\build\<pkg>\<hash>\out with
    // the newer build-dir layout; the profile dir is the parent of `build` either way
    if let Some(profile) = out.ancestors().skip(1).find(|a| a.file_name().is_some_and(|n| n == "build")).and_then(|b| b.parent()) {
        if let Err(e) = copy_dir(&src, &profile.join("imaging")) {
            println!("cargo:warning=could not copy the imaging bundle: {e}");
        }
    }
}
