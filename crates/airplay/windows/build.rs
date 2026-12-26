// playfair (FairPlay SAP key unwrap), C from UxPlay lib/playfair (GPL-3.0), built into tetherly.exe.
fn main() {
    let dir = "third_party/playfair";
    if !std::path::Path::new(dir).join("playfair.c").exists() {
        panic!("{dir} is missing: run scripts/fetch-deps.sh");
    }
    println!("cargo:rerun-if-changed={dir}");
    println!("cargo:rerun-if-changed=third_party/quiet");
    cc::Build::new()
        .files(["playfair.c", "omg_hax.c", "modified_md5.c", "sap_hash.c", "hand_garble.c"].map(|f| format!("{dir}/{f}")))
        .include(dir)
        .include("third_party/quiet")
        .flag("/FIquiet.h")
        .warnings(false)
        .opt_level(2)
        .compile("playfair");
}
