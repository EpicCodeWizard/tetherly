// libopus, C from the phone's own copy (ios-app/Sources/COpus), so both ends run the same codec
// version. Built into tetherly.exe; MICROPHONE_OPUS_DIR overrides the directory.
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=MICROPHONE_OPUS_DIR");
    let here = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let dir = std::env::var_os("MICROPHONE_OPUS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| here.join("../../../../../ios-app/Sources/COpus"));
    if !dir.join("include/opus.h").exists() {
        panic!("{} has no libopus: the ios-app tree must sit next to app", dir.display());
    }
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files = Vec::new();
    for sub in ["celt", "silk", "silk/float", "src"] {
        for e in std::fs::read_dir(dir.join(sub)).unwrap().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "c") {
                files.push(p);
            }
        }
    }
    files.sort();
    cc::Build::new()
        .files(&files)
        .include(dir.join("include"))
        .include(dir.join("celt"))
        .include(dir.join("silk"))
        .include(dir.join("silk/float"))
        .include(dir.join("src"))
        .define("OPUS_BUILD", None)
        .define("USE_ALLOCA", None)
        .define("HAVE_LRINTF", None)
        .define("HAVE_LRINT", None)
        .define("PACKAGE_VERSION", Some("\"1.6.1\""))
        // decoding runs inline on the receive thread: keep it fast in debug builds too
        .opt_level(2)
        .warnings(false)
        .compile("opus");
}
