#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // before any DLL loads: nothing from PATH or the current directory
    let _ = tetherly_windows::dll::harden_process();
    tetherly_lib::sanitize_webview_env();
    // an elevated setup step or the files tester's child mount: no window
    if let Some(code) = tetherly_lib::tool_mode() {
        std::process::exit(code);
    }
    tetherly_lib::run()
}
