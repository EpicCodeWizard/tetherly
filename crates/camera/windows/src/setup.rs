//! Camera setup: `camerafy_mf.dll` and `camerafy_ds.dll` (x64, x86) copied to Program Files and
//! registered through `install::install` / `install::uninstall`. Apple Mobile Device Support is
//! checked, never installed. Nothing is recorded: uninstall removes exactly the fixed Program
//! Files files and registrations.

use tetherly_windows::setup::sys;
use tetherly_windows::setup::{Log, Opts, Outcome, SetupReport, Step};
use windows::Win32::System::Registry::{KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_SAM_FLAGS};

use crate::env_check::windows_build;
use crate::options::InstallArgs;
use crate::vcam::{DS_FILTER_CLSID, MF_SOURCE_CLSID, exe_dir, native_build_dir, query_com_server};

pub const REGISTER: Step = Step {
    id: "register",
    title: "Copy camerafy_mf.dll and camerafy_ds.dll to Program Files and register them",
    admin: true,
};
pub const UNREGISTER: Step = Step {
    id: "unregister",
    title: "Unregister and remove the camera DLLs",
    admin: true,
};

fn registered(clsid: &str, view: REG_SAM_FLAGS) -> (bool, String) {
    let r = query_com_server(clsid, view);
    (r.present && r.file_exists, r.path)
}

fn ds_sources() -> (bool, bool) {
    let x64 = [exe_dir().join("camerafy_ds.dll"), native_build_dir("x64").join("camerafy_ds.dll")]
        .iter()
        .any(|p| p.exists());
    let x86 = [
        exe_dir().join("x86").join("camerafy_ds.dll"),
        native_build_dir("x86").join("camerafy_ds.dll"),
    ]
    .iter()
    .any(|p| p.exists());
    (x64, x86)
}

/// Apple Mobile Device Support: the iTunes service, the Apple Devices app, or a listener on 27015.
pub fn apple_support() -> Option<String> {
    let s = sys::service_state("Apple Mobile Device Service");
    if s != sys::ServiceState::Missing {
        return Some(format!("service {}", s.word()));
    }
    let pkg = sys::local_app_data().map(|p| p.join("Packages")).and_then(|r| {
        std::fs::read_dir(r)
            .ok()
            .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("AppleInc.AppleDevices_")))
    });
    if pkg == Some(true) {
        return Some("Apple Devices app".into());
    }
    sys::tcp_listening(27015, 700).then(|| "listening on 27015".into())
}

/// Read-only: the phone test's install checks (ids `pre:*`), plus Apple's support.
pub fn check() -> SetupReport {
    build_check(true)
}

/// [`check`] without `pre:gpu` and `pre:amds`: no CUDA context, no service or port query. For the
/// startup's question whether the camera needs setting up, which asks the GPU only when the
/// answer depends on it.
pub fn check_local() -> SetupReport {
    build_check(false)
}

fn build_check(full: bool) -> SetupReport {
    let mut r = SetupReport::default();
    let b = windows_build();
    r.push("pre:windows", i18n::t("camera.backend.check.windows"), b >= 22000, true, i18n::tf("camera.backend.check.windowsBuild", &[("build", &b)]));
    if full {
        let nv = gpu::report(gpu::Job::H264Decode, gpu::pref(), 0, false);
        r.push(
            "pre:gpu",
            i18n::t("camera.backend.check.gpu"),
            nv.is_ok(),
            true,
            match nv {
                Ok(g) => g.split(',').next().unwrap_or("").to_string(),
                Err(e) => i18n::tf("camera.backend.check.gpuMissing", &[("error", &e)]),
            },
        );
    }
    let mf = exe_dir().join("camerafy_mf.dll");
    r.push(
        "pre:mf-dll",
        i18n::t("camera.backend.check.mfDll"),
        mf.exists(),
        true,
        if mf.exists() { mf.display().to_string() } else { i18n::t("camera.backend.check.mfDllMissing").into() },
    );
    let (x64, x86) = ds_sources();
    r.push(
        "pre:ds-dll",
        i18n::t("camera.backend.check.dsDll"),
        x64 && x86,
        true,
        if x64 && x86 { i18n::t("camera.backend.check.found").to_string() } else { i18n::t("camera.backend.check.dsDllMissing").into() },
    );
    let (mf_ok, mf_path) = registered(MF_SOURCE_CLSID, KEY_WOW64_64KEY);
    let same = mf_ok && std::fs::read(&mf_path).ok() == std::fs::read(&mf).ok();
    r.push(
        "pre:mf-registered",
        i18n::t("camera.backend.check.mfRegistered"),
        same,
        true,
        if !mf_ok {
            i18n::t("camera.backend.check.notRegistered").to_string()
        } else if !same {
            i18n::t("camera.backend.check.otherBuild").into()
        } else {
            mf_path
        },
    );
    for (id, view, arch) in [
        ("pre:ds64-registered", KEY_WOW64_64KEY, "x64"),
        ("pre:ds86-registered", KEY_WOW64_32KEY, "x86"),
    ] {
        let (ok, p) = registered(DS_FILTER_CLSID, view);
        r.push(id, i18n::tf("camera.backend.check.dsRegistered", &[("arch", &arch)]), ok, true, if ok { p } else { i18n::t("camera.backend.check.runSetup").into() });
    }
    if !full {
        return r;
    }
    let amds = apple_support();
    r.push(
        "pre:amds",
        i18n::t("camera.backend.check.amds"),
        amds.is_some(),
        true,
        amds.unwrap_or_else(|| i18n::t("camera.backend.check.amdsMissing").into()),
    );
    r
}

/// Registering needs elevation; it is the only install step.
pub fn needs_admin() -> bool {
    !registration_ok(&check())
}

fn registration_ok(r: &SetupReport) -> bool {
    ["pre:mf-registered", "pre:ds64-registered", "pre:ds86-registered"]
        .iter()
        .all(|id| r.is_ok(id))
}

/// Copies and registers the DLLs (skipped when every registration check passes). Admin.
pub fn register_dlls(_o: &Opts, log: &Log) -> Outcome {
    let r = check();
    if !r.is_ok("pre:windows") || !r.is_ok("pre:gpu") {
        return Outcome::Failed("Windows 11 and an NVIDIA GPU with NVDEC are required; nothing to install for them here".into());
    }
    if !r.is_ok("pre:mf-dll") {
        return Outcome::Failed("camerafy_mf.dll is not next to tetherly.exe: build first (cargo build --release)".into());
    }
    if !r.is_ok("pre:ds-dll") {
        return Outcome::Failed("camerafy_ds.dll is not built: run native\\ds_filter\\build.cmd first".into());
    }
    if registration_ok(&r) {
        return Outcome::AlreadyDone("the camera DLLs are registered".into());
    }
    let res = crate::api::install(&InstallArgs::default());
    let (text, ok) = match res {
        Ok(t) => (t, true),
        Err(t) => (t, false),
    };
    for l in text.lines() {
        log.line(l);
    }
    // judge by the checks: the elevated window's exit code can be lost
    if registration_ok(&check()) {
        Outcome::Done("registered".into())
    } else if ok {
        Outcome::Failed("camera install finished but the registration checks still fail".into())
    } else {
        Outcome::Failed("camera install failed".into())
    }
}

pub fn install(o: &Opts, log: &Log) -> Result<(), String> {
    if apple_support().is_none() {
        log.line("Apple Mobile Device Service is not bundled: install the Apple Devices app from the Microsoft Store");
    }
    let out = log.step(&REGISTER, || register_dlls(o, log));
    if out.failed() { Err(out.message().into()) } else { Ok(()) }
}

/// Unregisters and deletes the DLLs, clears per-user entries a crashed receiver left. Admin.
pub fn unregister_dlls(_o: &Opts, log: &Log) -> Outcome {
    match crate::api::uninstall(&InstallArgs::default()) {
        Ok(t) => {
            for l in t.lines() {
                log.line(l);
            }
            Outcome::Done("unregistered".into())
        }
        Err(t) => {
            for l in t.lines() {
                log.line(l);
            }
            Outcome::Failed("camera uninstall failed".into())
        }
    }
}

pub fn uninstall(o: &Opts, log: &Log) -> Result<(), String> {
    let out = log.step(&UNREGISTER, || unregister_dlls(o, log));
    if out.failed() { Err(out.message().into()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn check_is_read_only() {
        let r = super::check();
        assert_eq!(r.items.len(), 8);
    }
}
