//! Embeds everything under assets/ (fonts, icons, images) as one sorted table, so the exe needs
//! no files beside it and a lookup is a binary search. Also the stale-IPA guard ([`check_ipa`]).

use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if !p.file_name().is_some_and(|n| n == "LICENSE") {
            out.push(p);
        }
    }
}

/// The stale-IPA guard: the iPhone app the exe installs from `<exe dir>\ios\Tetherly.ipa` must be
/// built from the current tetherly-ios sources (its `Tetherly.ipa.json` stamp, see crate ipa-stamp)
/// or be the release asset `ios-pin.json` pins. A shipping build (`release` or `dist` profile)
/// fails when it is missing, unstamped or stale; `fast`, `dev` and the other profiles only warn.
/// `TETHERLY_ALLOW_STALE_IPA=1` (or `TETHERLY_SKIP_IOS_BUILD=1`) turns a failure into a warning.
/// Without a tetherly-ios checkout (`TETHERLY_IOS_DIR`, else `../tetherly-ios` beside the repo) a
/// stamped IPA cannot be checked and is passed with a warning. The IPA and its stamp are then put
/// beside the exe, where the app looks for them.
fn check_ipa() {
    use ipa_stamp::{ALLOW_ENV, Gate, IOS_DIR_ENV, SKIP_ENV, Verdict};
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo = manifest.join("..").join("..");
    let ipa = repo.join("resources").join("ios").join("Tetherly.ipa");
    let pin_file = repo.join("ios-pin.json");
    // TETHERLY_APP_INSTALL is read with option_env! in src/app_install.rs
    for k in [ALLOW_ENV, SKIP_ENV, IOS_DIR_ENV, "TETHERLY_APP_INSTALL"] {
        println!("cargo:rerun-if-env-changed={k}");
    }
    println!("cargo:rerun-if-changed={}", ipa.display());
    println!("cargo:rerun-if-changed={}", ipa_stamp::sidecar_path(&ipa).display());
    println!("cargo:rerun-if-changed={}", pin_file.display());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile_dir = ipa_stamp::profile_dir(&out);
    let profile = profile_dir.as_ref().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let shipping = matches!(profile.as_str(), "release" | "dist");
    let on = |k: &str| std::env::var(k).is_ok_and(|v| v == "1");
    let allow = on(ALLOW_ENV) || on(SKIP_ENV);
    let ios = ipa_stamp::ios_root(&repo);
    let pin = std::fs::read_to_string(&pin_file).unwrap_or_default();
    let verdict = if !ipa.is_file() {
        Ok(Verdict::Missing)
    } else if ipa_stamp::matches_pin(&pin, &ipa) {
        Err(None)
    } else if !ios.join("Package.swift").is_file() {
        Err(Some(format!("no tetherly-ios checkout at {} (set {IOS_DIR_ENV}): the bundled IPA was not checked", ios.display())))
    } else {
        // the hash covers these; a change in any of them must run this again
        for f in ["Sources", "Resources", "Package.swift", "xtool.yml", "Info.plist", "Share-Info.plist"] {
            println!("cargo:rerun-if-changed={}", ios.join(f).display());
        }
        ipa_stamp::check(&ios, &ipa).map_err(|e| Some(format!("the iOS sources could not be hashed: {e}")))
    };
    match verdict {
        Ok(v) => match ipa_stamp::gate(&v, shipping, allow) {
            Gate::Pass => {}
            Gate::Warn(p) => println!("cargo:warning={p}"),
            Gate::Fail(p) => panic!(
                "\n\nThe bundled iPhone app is not usable: {p}\n\nA {profile} build ships it, so it must match the tetherly-ios sources \
                 (or be the release pinned in ios-pin.json). To build without a matching IPA anyway (developer builds only): set {ALLOW_ENV}=1.\n"
            ),
        },
        Err(Some(w)) => println!("cargo:warning={w}"),
        Err(None) => {}
    }
    if let (true, Some(dir)) = (ipa.is_file(), profile_dir) {
        if let Err(e) = ipa_stamp::place_copy(&ipa, &dir.join("ios")) {
            println!("cargo:warning=could not put Tetherly.ipa beside the exe: {e}");
        }
    }
}

fn main() {
    check_ipa();
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut files = Vec::new();
    walk(&root, &mut files);
    let mut rows: Vec<(String, String)> = files
        .iter()
        .map(|p| {
            let rel = p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            (rel, p.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    rows.sort();
    let mut code = String::from("pub static FILES: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in &rows {
        code.push_str(&format!("    ({rel:?}, include_bytes!({abs:?})),\n"));
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("assets.rs");
    std::fs::write(out, code).unwrap();

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // the template takes the version and the icon's absolute path, so rc gets no quoted defines
        let tpl = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("res/app.rc");
        println!("cargo:rerun-if-changed={}", tpl.display());
        let v = |k: &str| std::env::var(k).unwrap();
        let rc = std::fs::read_to_string(&tpl)
            .unwrap()
            .replace("@ICON@", &root.join("shell/tray.ico").to_string_lossy().replace('\\', "/"))
            .replace("@MAJOR@", &v("CARGO_PKG_VERSION_MAJOR"))
            .replace("@MINOR@", &v("CARGO_PKG_VERSION_MINOR"))
            .replace("@PATCH@", &v("CARGO_PKG_VERSION_PATCH"))
            .replace("@VERSION@", &v("CARGO_PKG_VERSION"));
        let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.rc");
        std::fs::write(&out, rc).unwrap();
        embed_resource::compile(&out, embed_resource::NONE).manifest_required().unwrap();
        // without it the exe imports vcruntime140.dll and needs the VC++ redistributable (tests/imports.rs)
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            static_vcruntime::metabuild();
        }
    }
}
