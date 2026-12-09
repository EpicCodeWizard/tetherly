// Links the static libraries built by scripts\build_ffmpeg.cmd (third_party/ffmpeg-build) and
// scripts\build_jpeg.cmd (third_party/jpeg-build), and compiles the C shims against their
// headers. GPU_CPU_FFMPEG_DIR / GPU_CPU_JPEG_DIR override the directories.
use std::path::{Path, PathBuf};

fn dir(here: &Path, var: &str, default: &str, probe: &str, script: &str) -> PathBuf {
    println!("cargo:rerun-if-env-changed={var}");
    let d = std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| here.join("third_party").join(default));
    let lib = d.join("lib").join(probe);
    if !lib.exists() {
        panic!("{} is missing: run scripts\\{script}", lib.display());
    }
    println!("cargo:rerun-if-changed={}", lib.display());
    println!("cargo:rustc-link-search=native={}", d.join("lib").display());
    d
}

fn main() {
    let here = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ff = dir(&here, "GPU_CPU_FFMPEG_DIR", "ffmpeg-build", "avcodec.lib", "build_ffmpeg.cmd");
    let jp = dir(&here, "GPU_CPU_JPEG_DIR", "jpeg-build", "turbojpeg-static.lib", "build_jpeg.cmd");
    println!("cargo:rerun-if-changed=src/ffshim.c");
    println!("cargo:rerun-if-changed=src/jpegshim.c");
    cc::Build::new()
        .file("src/ffshim.c")
        .file("src/jpegshim.c")
        .include(ff.join("include"))
        .include(jp.join("include"))
        .opt_level(2)
        .warnings(false)
        .compile("cpushims");
    println!("cargo:rustc-link-lib=static=avcodec");
    println!("cargo:rustc-link-lib=static=avutil");
    println!("cargo:rustc-link-lib=static=turbojpeg-static");
    // libavutil: BCryptGenRandom (av_random_bytes)
    println!("cargo:rustc-link-lib=bcrypt");
    if std::env::var_os("CARGO_FEATURE_BENCH_LIBDE265").is_some() {
        let d = here.join("third_party").join("libde265-build").join("lib");
        println!("cargo:rustc-link-search=native={}", d.display());
        println!("cargo:rustc-link-lib=static=libde265");
    }
}
