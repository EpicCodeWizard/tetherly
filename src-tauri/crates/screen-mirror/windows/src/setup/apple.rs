//! Apple Mobile Device Service around the driver switch: it holds the phone and vetoes a driver
//! change, so it is stopped first, and started again on undo. With the Apple Devices app it is a
//! process (AppleMobileDeviceProcess.exe), not a service, and is started inside its package.

// the COM interface keeps its Windows method names
#![allow(non_snake_case)]

use tetherly_windows::setup::sys::{self, ServiceState};
use tetherly_windows::setup::Log;
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, PCWSTR, interface};

pub const SERVICE: &str = "Apple Mobile Device Service";
pub const PROCESS: &str = "AppleMobileDeviceProcess";
const FAMILY_PREFIX: &str = "AppleInc.AppleDevices_";

/// Stops the service (and what depends on it) and ends the app's process. True when either was
/// running (then waits 1 s, as the script did).
pub fn stop(log: &Log) -> bool {
    let mut stopped = false;
    if sys::service_state(SERVICE) == ServiceState::Running {
        match sys::stop_service(SERVICE) {
            Ok(was) => stopped |= was,
            Err(e) => log.warn(e),
        }
    }
    if sys::kill_processes(PROCESS) > 0 {
        stopped = true;
    }
    if stopped {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    stopped
}

/// `Invoke-CommandInDesktopPackage`'s COM interface (shobjidl_core.h).
#[interface("72e3a5b0-8fea-485c-9f8b-822b16dba17f")]
unsafe trait IDesktopAppXActivator: IUnknown {
    fn Activate(&self, aumid: PCWSTR, exe: PCWSTR, args: PCWSTR, process: *mut windows::Win32::Foundation::HANDLE) -> HRESULT;
    fn ActivateWithOptions(
        &self,
        aumid: PCWSTR,
        exe: PCWSTR,
        args: PCWSTR,
        options: u32,
        parent_pid: u32,
        process: *mut windows::Win32::Foundation::HANDLE,
    ) -> HRESULT;
}

const CLSID_DESKTOP_APPX_ACTIVATOR: GUID = GUID::from_u128(0x168eb462_775f_42ae_9111_d714b2306c2e);

/// The Apple Devices package family name for this user, from `%LOCALAPPDATA%\Packages`.
pub fn apple_devices_family() -> Option<String> {
    let dir = sys::local_app_data()?.join("Packages");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with(FAMILY_PREFIX))
}

fn install_path(family: &str) -> Option<String> {
    use windows::Management::Deployment::PackageManager;
    let pm = PackageManager::new().ok()?;
    let it = pm
        .FindPackagesByUserSecurityIdPackageFamilyName(&HSTRING::new(), &HSTRING::from(family))
        .ok()?;
    let cur = it.First().ok()?;
    if !cur.HasCurrent().ok()? {
        return None;
    }
    Some(cur.Current().ok()?.InstalledPath().ok()?.to_string())
}

fn start_in_package(family: &str) -> Result<(), String> {
    use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
    let path = install_path(family).ok_or("the Apple Devices package was not found")?;
    let exe = HSTRING::from(format!(r"{path}\AppleMobileDeviceLauncher.exe"));
    let aumid = HSTRING::from(format!("{family}!App"));
    // SAFETY: COM is initialised for the call; strings outlive it; the handle is closed.
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let r = (|| -> Result<(), String> {
            let a: IDesktopAppXActivator = CoCreateInstance(&CLSID_DESKTOP_APPX_ACTIVATOR, None, CLSCTX_LOCAL_SERVER)
                .map_err(|e| format!("cannot reach the package activator: {e}"))?;
            let mut h = windows::Win32::Foundation::HANDLE::default();
            a.ActivateWithOptions(PCWSTR(aumid.as_ptr()), PCWSTR(exe.as_ptr()), PCWSTR(HSTRING::new().as_ptr()), 0, 0, &mut h)
                .ok()
                .map_err(|e| format!("{e}"))?;
            if !h.is_invalid() {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
            Ok(())
        })();
        if init {
            CoUninitialize();
        }
        r
    }
}

/// Starts the service if it exists; otherwise starts AppleMobileDeviceLauncher.exe inside the
/// Apple Devices package. Never fails: it starts again at the next sign-in anyway.
pub fn start(log: &Log) {
    if sys::service_exists(SERVICE) {
        if sys::service_state(SERVICE) != ServiceState::Running {
            match sys::start_service(SERVICE) {
                Ok(()) => log.line(format!("{SERVICE} started")),
                Err(e) => log.line(format!("could not start {SERVICE}: {e}")),
            }
        }
        return;
    }
    if !sys::processes_named(PROCESS).is_empty() {
        return;
    }
    let Some(family) = apple_devices_family() else {
        log.line(format!("Apple Devices app not installed; {SERVICE} not started"));
        return;
    };
    match start_in_package(&family) {
        Ok(()) => log.line(format!("{SERVICE} started")),
        Err(e) => log.line(format!("could not start {SERVICE}: {e} (it starts again at the next sign-in)")),
    }
}
