//! `install` and `uninstall`: usbip-win2, files, the DirectShow filter and the scheduled tasks.
//! Both need elevation.

use std::fs;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};
use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    IsUserAnAdmin,
};
use windows::core::{BSTR, HRESULT, PCWSTR, w};

use crate::console::{hr_string, wide};
use crate::ids;
use crate::options::{Command as Cmd, InstallArgs, UninstallArgs};
use crate::usbip;
use crate::vmic::{dll_candidates, exe_dir};

// 0.9.8.0 fixes 0.9.7.8's memory corruption with audio devices (#181); 0.9.8.1 is a risky refactor
pub const USBIP_VERSION: &str = "0.9.8.0";
/// usbip-win2 0.9.8.0's own floor: its setup.iss has `MinVersion=10.0.18362` (Windows 10 1903).
pub const USBIP_MIN_BUILD: u32 = 18362;
pub const USBIP_SHA256: &str = "81F426741F7EE2ED991FEBE24A22DACA8400B6AE2F171054E3FB404897E15D39";
pub const TASK_FOLDER: &str = "ContinuityMicrophone";
pub const ATTACH_NAME: &str = "Attach USB microphone";
pub const SETUP_NAME: &str = "Set up USB microphone";
/// SYSTEM runs the tasks; every signed-in user may start them, only admins may change them.
pub const TASK_SDDL: &str = "D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;AU)";
/// The tasks run a copy of tetherly.exe in Program Files\continuitymicrophone: only admins may
/// change it there (SYSTEM runs it), and it keeps working when the per-user app updates or moves.
pub const EXE_NAME: &str = "tetherly.exe";
/// What the tasks pass before their verb.
pub const TOOL_ARGS: &str = "--tool microphone";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn usbip_url() -> String {
    format!(
        "https://github.com/vadimgrn/usbip-win2/releases/download/v.{USBIP_VERSION}/USBip-{USBIP_VERSION}-x64.exe"
    )
}

pub fn usbip_installer_name() -> String {
    format!("USBip-{USBIP_VERSION}-x64.exe")
}

/// The pinned usbip-win2 installer when it ships with the app: next to the exe, the installer's
/// setup folder, then the source tree. Hash and signature are still checked before it runs.
pub fn bundled_usbip() -> Option<PathBuf> {
    let exe = exe_dir();
    let rel = r"third_party\usbip-win2";
    sys::find_in(
        &[
            exe.join(rel),
            exe.join(r"setup\microphone").join(rel),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel),
        ],
        &usbip_installer_name(),
    )
}

fn step(t: &str) {
    crate::log_info!("\n== {t}");
}
fn ok(t: &str) {
    crate::log_info!("   {t}");
}

use tetherly_windows::setup::sys;

/// usbip-win2's Authenticode signer.
pub const USBIP_SIGNER: &str = "Cloudyne Systems (Scheibling Consulting AB)";

fn dest64() -> PathBuf {
    sys::program_files().join("continuitymicrophone")
}
fn d64_exe() -> PathBuf {
    dest64().join(EXE_NAME)
}

fn dest86() -> PathBuf {
    sys::program_files_x86().join("continuitymicrophone")
}

/// Errors when not elevated.
pub fn run_elevated(cmd: &Cmd) -> Result<(), String> {
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        return Err("this needs administrator rights: run Set up from the app".into());
    }
    match cmd {
        Cmd::Install(a) if a.ds_only => register_ds(a),
        Cmd::Install(a) => install(a),
        Cmd::Uninstall(a) if a.ds_only => unregister_ds(),
        Cmd::Uninstall(a) => uninstall(a),
        Cmd::PhoneTest(_) | Cmd::RelayBoost(_) => Ok(()),
    }
}

fn receiver_running() -> bool {
    match unsafe {
        OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(tetherly_windows::instance::wide("Local\\ContinuityMicrophone.Instance").as_ptr()),
        )
    } {
        Ok(h) => {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
            true
        }
        Err(_) => false,
    }
}

pub fn call_dll_register(dll: &Path, register: bool) -> Result<(), String> {
    let name: &[u8] = if register {
        b"DllRegisterServer\0"
    } else {
        b"DllUnregisterServer\0"
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = (|| {
            // elevated: only a DLL from an install folder (or signed like the exe)
            tetherly_windows::dll::check_app_dll(dll, tetherly_windows::dll::Publisher::Tetherly)?;
            let lib = libloading::Library::new(dll)
                .map_err(|e| format!("cannot load {}: {e}", dll.display()))?;
            let f: libloading::Symbol<unsafe extern "system" fn() -> HRESULT> =
                lib.get(name).map_err(|_| {
                    format!(
                        "{} has no {}",
                        dll.display(),
                        String::from_utf8_lossy(&name[..name.len() - 1])
                    )
                })?;
            let hr = f();
            if hr.is_err() {
                Err(format!("{}: {}", dll.display(), hr_string(hr.0)))
            } else {
                Ok(())
            }
        })();
        CoUninitialize();
        r
    }
}

/// The 32-bit DLL cannot load in this process.
pub fn regsvr32_x86(dll: &Path, register: bool) -> Result<(), String> {
    let exe = sys::syswow64().join("regsvr32.exe");
    let mut c = Command::new(&exe);
    c.arg("/s");
    if !register {
        c.arg("/u");
    }
    let st = c
        .arg(dll)
        .status()
        .map_err(|e| format!("{}: {e}", exe.display()))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!(
            "registering x86 {} failed (exit code {})",
            dll.display(),
            st.code().unwrap_or(-1)
        ))
    }
}

fn copy_into(from: &Path, dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let to = dir.join(from.file_name().unwrap_or_default());
    fs::copy(from, &to).map(|_| ()).map_err(|_| {
        format!(
            "cannot replace {} (close every app using the microphone and retry)",
            to.display()
        )
    })
}

fn source_dirs(a: &InstallArgs) -> (Option<PathBuf>, Option<PathBuf>) {
    let s64 = a.source.as_ref().map(PathBuf::from).or_else(|| {
        dll_candidates(false)
            .into_iter()
            .find(|p| p.exists())
            .and_then(|p| p.parent().map(Path::to_path_buf))
    });
    let s86 = a.source86.as_ref().map(PathBuf::from).or_else(|| {
        dll_candidates(true)
            .into_iter()
            .find(|p| p.exists())
            .and_then(|p| p.parent().map(Path::to_path_buf))
    });
    (s64, s86)
}

fn register_ds(a: &InstallArgs) -> Result<(), String> {
    let (s64, s86) = source_dirs(a);
    let src64 = s64
        .map(|d| d.join(ids::DS_DLL_NAME))
        .filter(|p| p.exists())
        .ok_or(
            "continuitymicrophone_ds.dll not found. Build first: native\\ds_filter\\build.cmd",
        )?;
    copy_into(&src64, &dest64())?;
    let src86 = s86.map(|d| d.join(ids::DS_DLL_NAME)).filter(|p| p.exists());
    match &src86 {
        Some(p) => copy_into(p, &dest86())?,
        None => {
            crate::log_warn!("no x86 build; 32-bit DirectShow apps will not see the microphone.")
        }
    }
    call_dll_register(&dest64().join(ids::DS_DLL_NAME), true)?;
    if dest86().join(ids::DS_DLL_NAME).exists() {
        regsvr32_x86(&dest86().join(ids::DS_DLL_NAME), true)?;
    }
    crate::log_info!("registered:");
    crate::log_info!(
        "  {}   (DirectShow microphone, 64-bit)",
        dest64().join(ids::DS_DLL_NAME).display()
    );
    if dest86().join(ids::DS_DLL_NAME).exists() {
        crate::log_info!(
            "  {}   (DirectShow microphone, 32-bit)",
            dest86().join(ids::DS_DLL_NAME).display()
        );
    }
    crate::log_info!("Now start the microphone in Tetherly (no admin needed).");
    Ok(())
}

fn unregister_ds() -> Result<(), String> {
    let d64 = dest64().join(ids::DS_DLL_NAME);
    let d86 = dest86().join(ids::DS_DLL_NAME);
    if d64.exists() {
        let _ = call_dll_register(&d64, false);
    }
    if d86.exists() {
        let _ = regsvr32_x86(&d86, false);
    }
    remove_user_entries();
    let _ = fs::remove_file(&d64);
    let _ = fs::remove_file(&d86);
    let _ = fs::remove_dir(dest64());
    let _ = fs::remove_dir(dest86());
    crate::log_info!("unregistered.");
    Ok(())
}

/// Left behind by a receiver that crashed.
fn remove_user_entries() {
    let cat = ids::AUDIO_INPUT_CATEGORY_STR;
    let clsid = ids::DS_FILTER_CLSID_STR;
    for k in [
        format!("Software\\Classes\\CLSID\\{cat}\\Instance\\{clsid}"),
        format!("Software\\Classes\\WOW6432Node\\CLSID\\{cat}\\Instance\\{clsid}"),
        format!("Software\\Classes\\CLSID\\{clsid}"),
        format!("Software\\Classes\\WOW6432Node\\CLSID\\{clsid}"),
    ] {
        let w = wide(&k);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()));
        }
    }
}

pub fn sha256_hex(path: &Path) -> Result<String, String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect())
}

/// Opens `p` for reading and lets others only read it while the handle lives.
fn pin_file(p: &Path) -> Result<fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(p)
        .map_err(|e| format!("{}: {e}", p.display()))
}

fn service_exists(name: &str) -> bool {
    sys::service_exists(name)
}

/// Apple's usbmux answers on 127.0.0.1:27015: the Apple Devices app (AppleMobileDeviceProcess,
/// no Windows service of that name) or iTunes' Apple Mobile Device Service. The usbmux in use
/// (csmuxd) and the iTunes-era service name count too.
pub fn amds_present() -> bool {
    let apple = std::net::SocketAddr::from((
        std::net::Ipv4Addr::LOCALHOST,
        usb::usbmux::APPLE_PORT,
    ));
    std::net::TcpStream::connect_timeout(&apple, std::time::Duration::from_millis(500)).is_ok()
        || crate::usbmux::CLIENT.probe()
        || service_exists("Apple Mobile Device Service")
}

pub fn version_ge(a: &str, b: &str) -> bool {
    let p = |s: &str| {
        s.trim()
            .split('.')
            .map(|x| x.trim().parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    p(a) >= p(b)
}

pub fn task_xml(description: &str, command: &str, arguments: &str) -> String {
    task_xml_with(description, command, arguments, "IgnoreNew")
}

/// Queued instances, so back-to-back on/off requests run in order.
pub fn relay_task_xml(exe: &str) -> String {
    task_xml_with(
        "Raises Apple's USB relay (the usbmux listener) to HIGH priority while the Continuity Microphone receiver or Tetherly streams, and restores it after.",
        exe,
        &format!("{TOOL_ARGS} relay-boost $(Arg0)"),
        "Queue",
    )
}

fn task_xml_with(description: &str, command: &str, arguments: &str, instances: &str) -> String {
    let esc = crate::plist::escape;
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{}</Description>
    <SecurityDescriptor>{TASK_SDDL}</SecurityDescriptor>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>{instances}</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <ExecutionTimeLimit>PT1M</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        esc(description),
        esc(command),
        esc(arguments)
    )
}

fn register_task(name: &str, xml: &str) -> Result<(), String> {
    let path = std::env::temp_dir().join(format!(
        "continuitymicrophone-task-{}.xml",
        std::process::id()
    ));
    let mut bytes = vec![0xFF, 0xFE];
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    fs::File::create(&path)
        .and_then(|mut f| f.write_all(&bytes))
        .map_err(|e| e.to_string())?;
    let tn = format!("\\{TASK_FOLDER}\\{name}");
    let st = Command::new(sys::system32().join("schtasks.exe"))
        .args(["/create", "/tn", &tn, "/xml"])
        .arg(&path)
        .arg("/f")
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = fs::remove_file(&path);
    match st {
        Ok(s) if s.success() => Ok(()),
        _ => Err(format!("registering the task {tn} failed")),
    }
}

pub fn task_exists(path: &str) -> bool {
    Command::new(sys::system32().join("schtasks.exe"))
        .args(["/query", "/tn", path])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn delete_task(name: &str) {
    let tn = format!("\\{TASK_FOLDER}\\{name}");
    let _ = Command::new(sys::system32().join("schtasks.exe"))
        .args(["/delete", "/tn", &tn, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

fn delete_task_folder() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(svc) =
            CoCreateInstance::<_, ITaskService>(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
        {
            let e = VARIANT::default();
            if svc.Connect(&e, &e, &e, &e).is_ok()
                && let Ok(root) = svc.GetFolder(&BSTR::from("\\"))
            {
                let _ = root.DeleteFolder(&BSTR::from(TASK_FOLDER), 0);
            }
        }
        CoUninitialize();
    }
}

fn install(a: &InstallArgs) -> Result<(), String> {
    let here = exe_dir();
    let (s64, s86) = source_dirs(a);
    let source = a
        .source
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| here.clone());
    // the running tetherly.exe
    let src_exe = std::env::current_exe().unwrap_or_else(|_| here.join(EXE_NAME));

    step("Checking this PC");
    let build = crate::env_check::windows_build();
    if build < USBIP_MIN_BUILD {
        return Err(format!(
            "usbip-win2 needs Windows 10 version 1903 or later (this is build {build}). Use the DirectShow microphone or a virtual audio cable."
        ));
    }
    if !src_exe.exists() {
        return Err(format!(
            "{} not found.",
            src_exe.display()
        ));
    }
    ok(&format!(
        "Windows build {build}, files from {}",
        source.display()
    ));

    step("Apple Mobile Device Service");
    if amds_present() {
        ok("present (Apple Devices or iTunes)");
    } else if a.skip_apple_devices {
        ok("missing: install Apple Devices from the Microsoft Store before using the microphone");
    } else {
        // the Store's own page, not winget.exe off PATH
        let opened = unsafe {
            windows::Win32::UI::Shell::ShellExecuteW(
                None,
                w!("open"),
                w!("ms-windows-store://pdp/?ProductId=9NP83LWLPZ9K"),
                PCWSTR::null(),
                PCWSTR::null(),
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            )
        };
        if opened.0 as usize > 32 {
            ok("opened Apple Devices in the Microsoft Store: install it, then plug in the phone and trust this PC");
        } else {
            ok("install Apple Devices from the Microsoft Store, then plug in the phone and trust this PC");
        }
    }

    step(&format!(
        "usbip-win2 {USBIP_VERSION} (the USB microphone's client)"
    ));
    let usbip_exe = PathBuf::from(usbip::usbip_exe());
    let installed = if usbip_exe.exists() {
        usbip::capture(&usbip_exe.to_string_lossy(), &["--version"])
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    } else {
        String::new()
    };
    if !installed.is_empty()
        && service_exists("usbip2_ude")
        && version_ge(&installed, USBIP_VERSION)
    {
        ok(&format!("already installed ({installed})"));
    } else if a.require_usbip {
        return Err(format!(
            "usbip-win2 {USBIP_VERSION} is not installed. Get the x64 setup from {} (SHA-256 {USBIP_SHA256}), install it with the main and client components, then run this again",
            usbip_url()
        ));
    } else {
        // CI may ship the pinned installer next to the exe; otherwise it is fetched here
        let (tmp, downloaded) = match bundled_usbip() {
            Some(p) => {
                ok(&format!("using {}", p.display()));
                (p, false)
            }
            None => {
                let tmp = std::env::temp_dir().join(usbip_installer_name());
                ok(&format!("downloading {}", usbip_url()));
                let st = Command::new(sys::system32().join("curl.exe"))
                    .args(["-fsSL", "--proto", "=https", "-o"])
                    .arg(&tmp)
                    .arg(usbip_url())
                    .status()
                    .map_err(|e| format!("curl.exe: {e}"))?;
                if !st.success() {
                    return Err(format!(
                        "could not download usbip-win2 {USBIP_VERSION} from {} (is this PC online?)",
                        usbip_url()
                    ));
                }
                (tmp, true)
            }
        };
        // nobody may replace it between the checks and the launch
        let _pin = pin_file(&tmp)?;
        let hash = sha256_hex(&tmp)?;
        if hash != USBIP_SHA256 {
            if downloaded {
                let _ = fs::remove_file(&tmp);
            }
            return Err(format!(
                "the usbip-win2 installer's SHA-256 is {hash}, expected {USBIP_SHA256}"
            ));
        }
        if let Err(e) = sys::signed_by(&tmp, USBIP_SIGNER) {
            return Err(format!("the installer's signature is not valid ({e})"));
        }
        ok("verified (SHA-256 and signature)");
        ok("creating a restore point (usbip-win2 adds a USB hub filter driver)");
        match tetherly_windows::setup::sys::create_restore_point(&format!(
            "Before usbip-win2 {USBIP_VERSION} (ContinuityMicrophone)"
        )) {
            Ok(()) => {
                ok("restore point created (Windows skips it if one was made in the last 24 hours)")
            }
            Err(e) => ok(&format!("no restore point ({e})")),
        }
        ok("installing (USB 3.0 hubs restart for a moment, so USB devices blink off and on)");
        let log = std::env::temp_dir().join("usbip-win2-setup.log");
        let st = Command::new(&tmp)
            .args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/COMPONENTS=\"main,client\"",
                "/TASKS=\"vcredist\"",
            ])
            .arg(format!("/LOG=\"{}\"", log.display()))
            .status()
            .map_err(|e| e.to_string())?;
        if !st.success() {
            return Err(format!(
                "usbip-win2 setup failed (exit code {}, log {})",
                st.code().unwrap_or(-1),
                log.display()
            ));
        }
        drop(_pin);
        if downloaded {
            let _ = fs::remove_file(&tmp);
        }
        ok("installed");
    }
    for d in ["usbip2_ude", "usbip2_filter"] {
        if !service_exists(d) {
            return Err(format!("driver {d} is missing after setup"));
        }
        ok(&format!("{d}: present"));
    }

    step("tetherly.exe (for the tasks) and the DirectShow microphone");
    if receiver_running() {
        return Err("the receiver is running; stop it and run install again".into());
    }
    let (d64, d86) = (dest64(), dest86());
    fs::create_dir_all(&d64).map_err(|e| e.to_string())?;
    fs::create_dir_all(&d86).map_err(|e| e.to_string())?;
    copy_into(&src_exe, &d64)?;
    let native64 = crate::vmic::find_dll(false).and_then(|p| p.parent().map(Path::to_path_buf));
    for dir in [Some(source.clone()), s64.clone(), native64]
        .into_iter()
        .flatten()
    {
        for f in [ids::DS_DLL_NAME] {
            if dir.join(f).exists() && !d64.join(f).exists() {
                copy_into(&dir.join(f), &d64)?;
            }
        }
    }
    let dll64 = d64.join(ids::DS_DLL_NAME);
    if dll64.exists() {
        call_dll_register(&dll64, true)?;
    }
    match s86.map(|d| d.join(ids::DS_DLL_NAME)).filter(|p| p.exists()) {
        Some(p) => {
            copy_into(&p, &d86)?;
            // where the receiver's per-user fallback looks
            copy_into(&p, &d64.join("x86"))?;
            regsvr32_x86(&d86.join(ids::DS_DLL_NAME), true)?;
            ok(&format!(
                "installed in {} and {}",
                d64.display(),
                d86.display()
            ));
        }
        None => ok(&format!(
            "installed in {} (no x86 build: 32-bit DirectShow apps will not see the sw microphone)",
            d64.display()
        )),
    }

    step("Attach task (runs usbip attach elevated, no UAC prompt later)");
    let attach_args = format!(
        "-t {} attach -r 127.0.0.1 -b {} --once --receive-mode low-latency",
        usbip::PORT,
        usbip::BUS_ID
    );
    register_task(
        ATTACH_NAME,
        &task_xml(
            "Attaches the Continuity Microphone USB microphone (usbip-win2). Tetherly starts it when it starts the microphone.",
            &usbip_exe.to_string_lossy(),
            &attach_args,
        ),
    )?;
    ok(&format!(
        "\\{TASK_FOLDER}\\{ATTACH_NAME} -> usbip.exe {attach_args}"
    ));

    // Windows puts Voice Clarity on every new USB microphone; this task turns it off after attach
    delete_task(SETUP_NAME);
    if !a.keep_windows_effects {
        register_task(
            SETUP_NAME,
            &task_xml(
                "Turns Windows' capture effects off on the Continuity Microphone USB microphone.",
                &d64.join(EXE_NAME).to_string_lossy(),
                &format!("{TOOL_ARGS} setup-usb-endpoints"),
            ),
        )?;
        ok(&format!(
            "\\{TASK_FOLDER}\\{SETUP_NAME} -> {EXE_NAME} {TOOL_ARGS} setup-usb-endpoints"
        ));
    } else {
        ok("Windows' capture effects stay on (--keep-windows-effects)");
    }

    step("Relay priority task (Apple's USB relay at HIGH while streaming, no UAC prompt later)");
    register_task(
        crate::relay::RELAY_NAME,
        &relay_task_xml(&d64.join(EXE_NAME).to_string_lossy()),
    )?;
    ok(&format!(
        "{} -> {EXE_NAME} {TOOL_ARGS} relay-boost on|off",
        crate::relay::RELAY_TASK
    ));

    step("Done");
    ok("Open the Continuity Microphone app on the phone, then start the microphone in Tetherly.");
    ok(
        "Apps then list \"<your phone's name> Microphone (Tether)\" (every app) and \"<your phone's name> Microphone (Tether fast)\" (DirectShow apps).",
    );
    Ok(())
}

fn uninstall(a: &UninstallArgs) -> Result<(), String> {
    if receiver_running() {
        return Err("the receiver is running; stop it first".into());
    }
    // before the task that restores the relay is deleted
    if task_exists(crate::relay::RELAY_TASK) {
        let _ = Command::new(d64_exe())
            .args(["--tool", "microphone", "relay-boost", "off"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    delete_task(ATTACH_NAME);
    delete_task(SETUP_NAME);
    delete_task(crate::relay::RELAY_NAME);
    delete_task_folder();
    crate::log_info!("removed the scheduled tasks");
    let usbip_exe = usbip::usbip_exe();
    if Path::new(&usbip_exe).exists() {
        let _ = usbip::capture(&usbip_exe, &["detach", "--all"]);
    }
    let (d64, d86) = (dest64(), dest86());
    if d64.join(ids::DS_DLL_NAME).exists() {
        let _ = call_dll_register(&d64.join(ids::DS_DLL_NAME), false);
    }
    if d86.join(ids::DS_DLL_NAME).exists() {
        let _ = regsvr32_x86(&d86.join(ids::DS_DLL_NAME), false);
    }
    remove_user_entries();
    let _ = fs::remove_dir_all(&d64);
    let _ = fs::remove_dir_all(&d86);
    crate::log_info!("removed tetherly.exe (the tasks' copy) and the DirectShow microphone");
    if a.remove_usbip {
        let dir = Path::new(&usbip_exe)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let unins = fs::read_dir(&dir).ok().and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| {
                let n = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase();
                n.starts_with("unins") && n.ends_with(".exe")
            })
        });
        if let Some(u) = unins.filter(|u| sys::signed_by(u, USBIP_SIGNER).is_ok()) {
            let _ = Command::new(u)
                .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
                .status();
            crate::log_info!("removed usbip-win2 (restart Windows to finish)");
        }
    }
    crate::log_info!("done");
    Ok(())
}
