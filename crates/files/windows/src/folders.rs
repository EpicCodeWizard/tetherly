//! On-disk locations: %LOCALAPPDATA%\Tether\cache\<name>\tree.bin
//! and %LOCALAPPDATA%\Tether\cache\logs.

use crate::path_util::windows_join;

pub fn sanitize_for_path(name: &str) -> String {
    let mut out: String = name
        .chars()
        .filter(|&c| c as u32 >= 0x20)
        .map(|c| if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    while out.ends_with(' ') || out.ends_with('.') {
        out.pop();
    }
    if out.is_empty() {
        out = "Device".to_string();
    }
    out
}

pub fn local_app_data() -> String {
    // the variable first, as the rest of the app does: a mock or test run points it at a profile of
    // its own, and the shell call would hand it the user's real folder tree
    if let Some(v) = std::env::var_os("LOCALAPPDATA").and_then(|v| v.into_string().ok()).filter(|v| !v.trim().is_empty()) {
        return v;
    }
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        match SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

pub fn tether_root() -> String {
    windows_join(&local_app_data(), "Tether")
}
pub fn cache_root() -> String {
    windows_join(&tether_root(), "cache")
}
pub fn log_dir() -> String {
    windows_join(&cache_root(), "logs")
}

pub fn ensure_directory(path: &str) -> bool {
    std::fs::create_dir_all(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_for_path("iPhone-Sim"), "iPhone-Sim");
        assert_eq!(sanitize_for_path("a:b/c?"), "a_b_c_");
        assert_eq!(sanitize_for_path("name. "), "name");
        assert_eq!(sanitize_for_path("\u{1}"), "Device");
    }
}
