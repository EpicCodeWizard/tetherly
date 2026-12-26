//! Kernel object names; `CAMERAFY_MF_LOCAL_TEST` and `CAMERAFY_TEST_NAMESPACE` move them for tests.

use std::sync::OnceLock;

pub const DS_SECTION: &str = r"Local\Camerafy.DS.v4";
pub const MF_SECTION: &str = r"Global\Camerafy.MF.v4";
pub const INSTANCE_MUTEX: &str = r"Local\Camerafy.Instance";

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

/// Read on every call: the in-process MF self-test sets it at runtime.
pub fn mf_local_test() -> bool {
    env_set("CAMERAFY_MF_LOCAL_TEST")
}

fn namespace() -> &'static str {
    static NS: OnceLock<String> = OnceLock::new();
    NS.get_or_init(|| match std::env::var("CAMERAFY_TEST_NAMESPACE") {
        Ok(v) if !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric()) => v,
        _ => "Camerafy".to_string(),
    })
}

/// Also appends a side-by-side test copy's `TETHERLY_INSTANCE` id (it registers no camera).
fn apply(name: &str) -> String {
    let ns = namespace();
    let n = if ns == "Camerafy" { name.to_string() } else { name.replacen("Camerafy.", &format!("{ns}."), 1) };
    tetherly_windows::instance::name(&n)
}

pub fn ds_section() -> String {
    apply(DS_SECTION)
}
pub fn ds_event(i: u32) -> String {
    apply(&format!(r"Local\Camerafy.DS.v4.evt.{i}"))
}
/// DS reader in the MF section: Local\ because a user session cannot create Global\ objects.
pub fn ds_shared_event(i: u32) -> String {
    apply(&format!(r"Local\Camerafy.DS.v4.mfevt.{i}"))
}
pub fn mf_section() -> String {
    apply(if mf_local_test() { r"Local\Camerafy.MFT.v4" } else { MF_SECTION })
}
pub fn mf_event(i: u32) -> String {
    apply(&if mf_local_test() { format!(r"Local\Camerafy.MFT.v4.evt.{i}") } else { format!(r"Global\Camerafy.MF.v4.evt.{i}") })
}
pub fn mf_format_ready() -> String {
    apply(if mf_local_test() { r"Local\Camerafy.MFT.v4.fmt" } else { r"Global\Camerafy.MF.v4.fmt" })
}
/// Texture set name prefix; pid and generation keep sets of an earlier Frame Server apart.
pub fn mf_texture_prefix(pid: u32, generation: u32) -> String {
    apply(&if mf_local_test() {
        format!(r"Local\Camerafy.MFT.v4.tex.{pid}.{generation}")
    } else {
        format!(r"Global\Camerafy.MF.v4.tex.{pid}.{generation}")
    })
}
pub fn instance_mutex() -> String {
    apply(INSTANCE_MUTEX)
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
