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
/// The Apple Devices app's package name in the Microsoft Store.
pub const STORE_PACKAGE: &str = "AppleInc.AppleDevices";
/// Its Store product id.
pub const STORE_PRODUCT_ID: &str = "9NP83LWLPZ9K";
pub const STORE_PAGE: &str = "ms-windows-store://pdp/?ProductId=9NP83LWLPZ9K";

/// Apple's usbmux answers: something listens on 127.0.0.1:27015 (the service, or the Apple
/// Devices app's process). A TCP table read, no connection.
pub fn usbmux_running() -> bool {
    usb::amds::listener_pid(usb::usbmux::APPLE_PORT, true) != 0
}

/// Apple Mobile Device Service (iTunes, or the Apple Devices app's service) is installed.
pub fn service_installed() -> bool {
    sys::service_exists(SERVICE)
}

/// Installed and stopped (not running, not on its way): starting it is all it needs.
pub fn service_stopped() -> bool {
    sys::service_state(SERVICE) == ServiceState::Stopped
}

/// The Apple Devices Store app installed for this user (`PackageManager.FindPackagesForUser` with
/// the current user, matched on the package name).
pub fn store_app_package() -> Option<windows::ApplicationModel::Package> {
    use windows::Management::Deployment::PackageManager;
    let pm = PackageManager::new().ok()?;
    let found = pm.FindPackagesByUserSecurityId(&HSTRING::new()).ok()?;
    found.into_iter().find(|p| {
        p.Id().and_then(|id| id.Name()).is_ok_and(|n| n.to_string_lossy() == STORE_PACKAGE)
    })
}

pub fn store_app_installed() -> bool {
    with_com(|| Ok(store_app_package().is_some())).unwrap_or(false)
}

/// COM on this thread for the call (MTA; a thread already in an apartment keeps it).
fn with_com<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    // SAFETY: balanced below when it succeeded.
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let r = f();
    if init {
        // SAFETY: this thread's own successful CoInitializeEx.
        unsafe { CoUninitialize() };
    }
    r
}

/// Opens the Apple Devices app, its window included (its first app list entry, through the
/// activation manager); its usbmux starts with it. Only for the owner's "Launch App".
pub fn launch_store_app() -> Result<(), String> {
    use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::{AO_NONE, ApplicationActivationManager, IApplicationActivationManager};
    with_com(|| {
        let pkg = store_app_package().ok_or("the Apple Devices app is not installed")?;
        let entries = pkg.GetAppListEntries().map_err(|e| format!("the Apple Devices app lists no app: {e}"))?;
        let entry = entries.into_iter().next().ok_or("the Apple Devices app lists no app")?;
        let aumid = entry.AppUserModelId().map_err(|e| format!("the Apple Devices app has no app id: {e}"))?;
        // SAFETY: COM is initialised by `with_com`; the strings outlive the call.
        unsafe {
            let m: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)
                .map_err(|e| format!("cannot reach the activation manager: {e}"))?;
            m.ActivateApplication(&aumid, &HSTRING::new(), AO_NONE)
                .map_err(|e| format!("cannot start the Apple Devices app: {e}"))?;
        }
        Ok(())
    })
}

/// Opens the Apple Devices app's page in the Microsoft Store.
pub fn open_store_page() -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // SAFETY: plain call with strings that outlive it.
    let r = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(STORE_PAGE), None, None, SW_SHOWNORMAL) };
    // values above 32 are success
    if r.0 as isize > 32 { Ok(()) } else { Err(format!("cannot open the Microsoft Store (error {})", r.0 as isize)) }
}

/// Starts Apple Mobile Device Service when it is installed and only stopped. Admin (the
/// elevated helper's `StartAppleService`).
pub fn start_service(log: &Log) -> Result<(), String> {
    match sys::service_state(SERVICE) {
        ServiceState::Missing => Err(format!("{SERVICE} is not installed")),
        ServiceState::Running => {
            log.line(format!("{SERVICE} is running"));
            Ok(())
        }
        _ => {
            sys::start_service(SERVICE)?;
            log.line(format!("{SERVICE} started"));
            Ok(())
        }
    }
}

/// Stops the service (and what depends on it) and ends the app's process. True when either was
/// running; then waits (bounded, 1 s) until the process is gone and usbmux no longer listens,
/// rather than the script's fixed second.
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
        let end = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while std::time::Instant::now() < end && (!sys::processes_named(PROCESS).is_empty() || usbmux_running()) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    stopped
}

/// `Invoke-CommandInDesktopPackage`'s COM interface, Windows 11 IID. The activator object on
/// Windows 11 (26300 checked) answers only this IID; asking for the Windows 10 one below fails with
/// E_NOINTERFACE (0x80004002), which left Apple's usbmux stopped after every mirror session. Same
/// first two methods as the Windows 10 interface (checked in twinui.appcore.dll's vtable).
#[interface("f158268a-d5a5-45ce-99cf-00d6c3f3fc0a")]
unsafe trait IDesktopAppXActivator11: IUnknown {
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

/// The same interface on Windows 10 (shobjidl_core.h).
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

/// The package's app that owns the AppleMobileDeviceLauncher startup task (its manifest).
const LAUNCHER_APP: &str = "AMPDevicesAgent";

fn start_in_package(family: &str) -> Result<(), String> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
    let path = install_path(family).ok_or("the Apple Devices package was not found")?;
    let exe = HSTRING::from(format!(r"{path}\AppleMobileDeviceLauncher.exe"));
    let aumid = HSTRING::from(format!("{family}!{LAUNCHER_APP}"));
    // SAFETY: COM is initialised for the call; strings outlive it; the handle is closed.
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let r = (|| -> Result<(), String> {
            // registered in-process (twinui.appcore.dll): a local-server-only request is "Class not
            // registered" (0x80040154)
            let ctx = CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER;
            let (aumid, exe, args) = (PCWSTR(aumid.as_ptr()), PCWSTR(exe.as_ptr()), PCWSTR(HSTRING::new().as_ptr()));
            let mut h = windows::Win32::Foundation::HANDLE::default();
            // the Windows 11 IID first, then the Windows 10 one
            let r = match CoCreateInstance::<_, IDesktopAppXActivator11>(&CLSID_DESKTOP_APPX_ACTIVATOR, None, ctx) {
                Ok(a) => a.ActivateWithOptions(aumid, exe, args, 0, 0, &mut h),
                Err(e11) => {
                    let a: IDesktopAppXActivator = CoCreateInstance(&CLSID_DESKTOP_APPX_ACTIVATOR, None, ctx)
                        .map_err(|e| format!("cannot reach the package activator: {e11}; {e}"))?;
                    a.ActivateWithOptions(aumid, exe, args, 0, 0, &mut h)
                }
            };
            r.ok().map_err(|e| format!("{e}"))?;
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

/// Starts the Apple Devices app's usbmux (AppleMobileDeviceLauncher.exe inside its package, as
/// its sign-in startup task does) when the package is installed and its process is not running.
/// Not elevated: the app's own process, as the user, with no window. Ok(true) when it was
/// started. Err when the package is missing or the activator fails; the caller then asks, and
/// only the owner's "Launch App" opens the app's window ([`launch_store_app`]).
pub fn start_store_usbmux() -> Result<bool, String> {
    if !sys::processes_named(PROCESS).is_empty() {
        return Ok(false);
    }
    let family = apple_devices_family().ok_or("the Apple Devices app is not installed")?;
    start_in_package(&family)?;
    Ok(true)
}

/// Starts the service if it exists. The Apple Devices app's process is left to the app, which
/// starts it as the user ([`start_store_usbmux`]): from here (elevated) it would run elevated.
/// Never fails: it starts again at the next sign-in anyway.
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
    if is_elevated() {
        log.line(format!("{PROCESS} (Apple Devices app) is started by Tetherly as the user, not from here"));
        return;
    }
    match start_store_usbmux() {
        Ok(_) => log.line(format!("{PROCESS} started")),
        Err(e) => log.line(format!("could not start {PROCESS}: {e} (it starts again at the next sign-in)")),
    }
}

fn is_elevated() -> bool {
    tetherly_windows::elevate::is_elevated()
}
