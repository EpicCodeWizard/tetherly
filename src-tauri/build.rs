/// The stale-IPA guard (docs: setup-architecture.md, "Installing the iPhone app (sideload)").
/// Release builds (`tauri build`, profile release or dist) fail when the bundled IPA is missing,
/// unstamped or built from other iOS sources than the ones in `ios-app`. Debug builds only warn.
/// `TETHERLY_ALLOW_STALE_IPA=1` turns every failure into a warning.
fn check_ipa() {
    use ipa_stamp::{check, Verdict, ALLOW_ENV};
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let ipa = manifest.join("resources").join("ios").join("Tetherly.ipa");
    let ios = manifest.join("..").join("..").join("ios-app");
    println!("cargo:rerun-if-env-changed={ALLOW_ENV}");
    println!("cargo:rerun-if-changed={}", ipa.display());
    println!("cargo:rerun-if-changed={}", ipa_stamp::sidecar_path(&ipa).display());
    let release = std::env::var("PROFILE").map(|p| p != "debug").unwrap_or(false);
    let allow = std::env::var(ALLOW_ENV).map(|v| v == "1").unwrap_or(false);
    let problem = if !ios.is_dir() {
        println!("cargo:warning=ios-app not found next to app: the bundled IPA was not checked");
        return;
    } else {
        match check(&ios, &ipa) {
            Ok(Verdict::Fresh(_)) => return,
            Ok(Verdict::Missing) => "resources/ios/Tetherly.ipa is missing. Build the iOS app and pack it (see app/docs/setup-architecture.md, \"The IPA build step\"), or let the macOS CI workflow drop it there.".to_string(),
            Ok(Verdict::Unstamped(e)) => format!("resources/ios/Tetherly.ipa has no readable stamp ({e}). Pack it with `tetherly --tool sideload make-ipa` or `cargo run -p ipa-stamp -- write ios-app <ipa>`."),
            Ok(Verdict::Stale { stamped, current }) => format!("resources/ios/Tetherly.ipa is stale: built from iOS sources {}, but ios-app is now {}. Rebuild the IPA.", &stamped[..12.min(stamped.len())], &current[..12.min(current.len())]),
            Err(e) => format!("the iOS sources could not be hashed: {e}"),
        }
    };
    if release && !allow {
        panic!(
            "

The bundled iPhone app is not usable: {problem}

To rebuild it:
  1. cd ios-app && xtool dev build -c release   (in WSL; produces ios-app/xtool/Tetherly.app)
  2. tetherly.exe --tool sideload make-ipa       (packs and stamps resources/ios/Tetherly.ipa)
     or, with an IPA made elsewhere: cargo run -p ipa-stamp --release -- write ios-app app/src-tauri/resources/ios/Tetherly.ipa <version>
CI does this on macOS (.github/workflows/build-release.yml).
To build without a matching IPA anyway (developer builds only): set {ALLOW_ENV}=1.
"
        );
    }
    println!("cargo:warning={problem}");
}

fn main() {
    check_ipa();
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "list_features",
            "start_feature",
            "stop_feature",
            "run_action",
            "feature_settings",
            "set_feature_setting",
            "ui_ready",
            "save_background_list",
            "update_check",
            "update_install",
            "network_current",
            "profiles_list",
            "profile_for_current_network",
            "profile_rename",
            "profile_delete",
            "profile_set_active",
            "profile_create",
            "linkprobe_list_methods",
            "connectivity_state",
            "connectivity_check",
            "connectivity_dismiss",
            "connectivity_run_standard",
            "datalink_connect",
            "datalink_status",
            "contacts_list",
            "contacts_get",
            "contacts_photo",
            "photos_albums",
            "photos_list",
            "photos_thumb",
            "photos_download",
            "photos_upload",
            "phone_audio_settings",
            "phone_audio_set",
            "remote_control_wired_check",
            "remote_control_wired_mount_ddi",
            "photos_cancel",
            "reconnect",
            "profile_cancel",
            "transport_default",
            "transport_set_default",
            "profile_set_transport",
            "sideload_account_sign_in",
            "sideload_two_factor_answer",
            "sideload_account_list",
            "sideload_account_sign_out",
            "sideload_anisette_check",
            "sideload_devices_list",
            "sideload_developer_mode_status",
            "sideload_install_app",
            "sideload_refresh_app",
            "sideload_refresh_status",
            "sideload_refresh_due",
            "sideload_uninstall_app",
            "sideload_cancel",
        ]),
    ))
    .expect("tauri build script failed");
}
