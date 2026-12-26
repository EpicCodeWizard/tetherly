//! Read-only check that the tray's existing settings.json and DPAPI token are understood. Never prints the token.
//! Ignored by default: `cargo test -p tetherly-tests --features clipboard --test clipboard_real_settings -- --ignored`.

#[test]
#[ignore]
fn existing_settings_and_token_are_readable() {
    let p = clipboard_windows::app::settings::AppPaths::default_paths().settings_file();
    let Ok(text) = std::fs::read_to_string(&p) else {
        eprintln!("no settings.json, nothing to check");
        return;
    };
    let s = clipboard_windows::app::settings::AppSettings::from_json(&text).expect("settings.json parses");
    eprintln!("mode {:?}, port {}, lan interface set {}, token stored {}", s.mode, s.port, s.lan_interface.is_some(), s.protected_token.is_some());
    if s.protected_token.is_some() {
        let t = clipboard_windows::app::settings::token::unprotect(s.protected_token.as_deref());
        assert!(t.is_some(), "the DPAPI blob written by .NET ProtectedData decrypts to a valid token");
        eprintln!("token decrypts and is valid (not shown)");
    }
}
