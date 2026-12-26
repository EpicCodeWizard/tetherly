//! The feature registry: one adapter per feature crate, in display order.

use std::sync::Arc;

use crate::feature::Feature;

pub mod airplay;
pub mod bluetooth_speaker;
pub mod camera;
pub mod clipboard;
pub mod contacts;
pub mod photos;
pub mod device_status;
#[cfg(test)]
pub mod dummy;
pub mod files_windows;
pub mod hosted_network;
pub mod microphone;
pub mod notifications;
pub mod phone_calls;
pub mod remote_control;
pub mod screen_mirror;

pub(crate) fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Drives this process serves; the clipboard skips files under them to avoid a WinFsp deadlock.
pub fn mounted_roots() -> ::clipboard_windows::api::ExcludedRoots {
    static ROOTS: std::sync::OnceLock<::clipboard_windows::api::ExcludedRoots> =
        std::sync::OnceLock::new();
    ROOTS.get_or_init(Default::default).clone()
}

/// Rows the window's Settings section lists, with their toggle and commands. The cards start and
/// stop everything else.
pub const SETTINGS_ROWS: &[&str] = &[hosted_network::ROW];

pub fn registry() -> Vec<Arc<dyn Feature>> {
    vec![
        Arc::new(remote_control::RemoteControl),
        Arc::new(notifications::Notifications),
        Arc::new(phone_calls::PhoneCalls),
        Arc::new(contacts::Contacts),
        Arc::new(photos::PhotosFeature),
        Arc::new(clipboard::Clipboard),
        Arc::new(files_windows::FilesWindows),
        Arc::new(device_status::DeviceStatus),
        Arc::new(screen_mirror::Csmuxd),
        Arc::new(screen_mirror::ScreenMirror),
        Arc::new(airplay::Airplay),
        Arc::new(bluetooth_speaker::BluetoothSpeaker),
        Arc::new(camera::Camera),
        Arc::new(microphone::Microphone),
        Arc::new(hosted_network::HostedNetwork),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature::ActionKind;

    #[test]
    fn registry_is_consistent() {
        let host = crate::host::Host::new(registry(), Default::default(), Arc::new(|_| {}));
        let rows = host.rows();
        // 14 visible features; notifications has 3 rows, screen mirror and AirPlay 2 each
        assert_eq!(rows.len(), 18);
        assert!(
            rows.iter().all(|r| r.id != "csmuxd"),
            "csmuxd is started by the mirror only"
        );
        for r in &rows {
            assert!(!r.label.is_empty() && !r.group.is_empty());
            // availability is the build's and this Windows'; the link gate travels apart
            assert!(r.available || r.unavailable.is_some(), "{}", r.id);
        }
    }

    /// Users get the features only: no checks, tests, probes or console queries.
    #[test]
    fn no_diagnostic_actions_or_commands() {
        const DIAGNOSTIC: &[&str] = &[
            "check", "test", "probe", "doctor", "devices", "status", "once", "devinfo", "outputs",
            "list", "calls", "line",
        ];
        for f in registry() {
            let spec = f.spec();
            for a in &spec.actions {
                assert!(!DIAGNOSTIC.contains(&a.id), "{}: {}", spec.id, a.id);
            }
            for c in &spec.commands {
                assert!(!DIAGNOSTIC.contains(&c.id), "{}: {}", spec.id, c.id);
            }
        }
    }

    /// Set up and Uninstall run `--tool <feature> setup|uninstall`; Set up is the only setup action.
    #[test]
    fn setup_actions_map_to_tool_verbs() {
        let mut with_setup = Vec::new();
        for f in registry() {
            let spec = f.spec();
            for a in &spec.actions {
                if let ActionKind::Tool { verb } = a.kind {
                    assert!(
                        ["setup", "uninstall"].contains(&verb),
                        "{}: {verb}",
                        spec.id
                    );
                    if a.id == "setup" {
                        assert_eq!(verb, "setup", "{}", spec.id);
                        with_setup.push(spec.id);
                    }
                }
            }
        }
        assert_eq!(
            with_setup,
            [
                "phone-calls",
                "clipboard",
                "files-windows",
                "device-status",
                "screen-mirror",
                "airplay",
                "camera",
                "microphone"
            ]
        );
    }
}
