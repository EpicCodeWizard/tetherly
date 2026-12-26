//! The two cameras created at runtime: the DirectShow filter and the MF virtual camera.

use crate::log::hr_text;
use camera_ipc::names::wide;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE};
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Registry::*;
use windows::core::{HRESULT, PCWSTR};

pub const MF_SOURCE_CLSID: &str = "{57C43686-EC55-4716-93E7-A563FB0E70F6}";
pub const MF_SOURCE_GUID: windows::core::GUID =
    windows::core::GUID::from_u128(0x57c43686_ec55_4716_93e7_a563fb0e70f6);
pub const DS_FILTER_CLSID: &str = "{E63A4255-4E3B-48D8-8B63-461FD7470F7A}";
pub const VIDEO_INPUT_CATEGORY: &str = "{860BB310-5D01-11D0-BD3B-00A0C911CE86}";
pub const MF_SUFFIX: &str = " Webcam (Tether)";
pub const DS_SUFFIX: &str = " Webcam (Tether fast)";

#[derive(Default, Debug, Clone)]
pub struct ComRegistration {
    pub present: bool,
    pub path: String,
    pub file_exists: bool,
}

pub fn query_com_server(clsid: &str, view: REG_SAM_FLAGS) -> ComRegistration {
    let mut r = ComRegistration::default();
    let key = wide(&format!(r"Software\Classes\CLSID\{clsid}\InprocServer32"));
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            None,
            KEY_READ | view,
            &mut k,
        ) != ERROR_SUCCESS
        {
            return r;
        }
        let mut buf = [0u16; 520];
        let mut sz = (buf.len() * 2) as u32;
        if RegQueryValueExW(
            k,
            PCWSTR::null(),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut sz),
        ) == ERROR_SUCCESS
        {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            r.present = true;
            r.path = String::from_utf16_lossy(&buf[..n]);
            r.file_exists = Path::new(&r.path).exists();
        }
        let _ = RegCloseKey(k);
    }
    r
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_default()
}

pub fn native_build_dir(arch: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("native")
        .join("ds_filter")
        .join("build")
        .join(arch)
        .join("Release")
}

fn class_key() -> String {
    format!(r"Software\Classes\CLSID\{DS_FILTER_CLSID}")
}

fn write_user_com_server(dll: &str, view: REG_SAM_FLAGS) -> bool {
    if tetherly_windows::instance::active() {
        return false;
    }
    let key = wide(&format!(r"{}\InprocServer32", class_key()));
    unsafe {
        let mut k = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE | view,
            None,
            &mut k,
            None,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let v = wide(dll);
        let tm = wide("Both");
        let bytes =
            |w: &[u16]| std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2).to_vec();
        let ok = RegSetValueExW(k, PCWSTR::null(), None, REG_SZ, Some(&bytes(&v))) == ERROR_SUCCESS
            && RegSetValueExW(
                k,
                windows::core::w!("ThreadingModel"),
                None,
                REG_SZ,
                Some(&bytes(&tm)),
            ) == ERROR_SUCCESS;
        let _ = RegCloseKey(k);
        ok
    }
}

type RegisterFn = unsafe extern "system" fn(PCWSTR, i32) -> HRESULT;
type UnregisterFn = unsafe extern "system" fn(i32) -> HRESULT;

#[derive(Default)]
pub struct DsCamera {
    dll: Option<HMODULE>,
    registered: bool,
    per_user: bool,
    user_com64: bool,
    user_com32: bool,
    dll_path: String,
}

impl DsCamera {
    fn ensure_com_server(&mut self) -> Result<String, String> {
        let m64 = query_com_server(DS_FILTER_CLSID, KEY_WOW64_64KEY);
        let m32 = query_com_server(DS_FILTER_CLSID, KEY_WOW64_32KEY);
        let mut info = String::new();
        if m64.present && m64.file_exists {
            self.dll_path = m64.path;
        } else {
            let cands = [
                exe_dir().join("camerafy_ds.dll"),
                native_build_dir("x64").join("camerafy_ds.dll"),
            ];
            let Some(p64) = cands.iter().find(|p| p.exists()) else {
                return Err(
                    "camerafy_ds.dll not found next to camera.exe and not registered".into(),
                );
            };
            let p64 = p64.to_string_lossy().into_owned();
            if !write_user_com_server(&p64, KEY_WOW64_64KEY) {
                return Err(
                    "camerafy_ds.dll not found next to camera.exe and not registered".into(),
                );
            }
            self.user_com64 = true;
            self.dll_path = p64;
            info = "registered the DirectShow filter for this user (no admin)".into();
        }
        if !(m32.present && m32.file_exists) {
            let cands = [
                exe_dir().join("x86").join("camerafy_ds.dll"),
                exe_dir().join(r"..\..\x86\Release\camerafy_ds.dll"),
                native_build_dir("x86").join("camerafy_ds.dll"),
            ];
            for c in cands {
                if let Ok(full) = std::path::absolute(&c)
                    && c.exists()
                    && write_user_com_server(&full.to_string_lossy(), KEY_WOW64_32KEY)
                {
                    self.user_com32 = true;
                    info += if info.is_empty() { "" } else { "; " };
                    info += "32-bit filter registered for this user";
                    break;
                }
            }
            if !self.user_com32 {
                warn!(
                    "no 32-bit camerafy_ds.dll found: 32-bit DirectShow apps will not see the camera"
                );
            }
        }
        Ok(info)
    }

    pub fn create(&mut self, name: &str, per_user: bool) -> Result<(), String> {
        // cameras are shared by the session: a side-by-side test copy never registers one
        if tetherly_windows::instance::active() {
            return Err("no camera device: TETHERLY_INSTANCE is set (test copy)".into());
        }
        self.per_user = per_user;
        let info = self.ensure_com_server()?;
        if !info.is_empty() {
            info!("DirectShow: {info}");
        }
        // the same DLL consumers will load writes the device entry
        let dll = tetherly_windows::dll::load_app_dll(Path::new(&self.dll_path), tetherly_windows::dll::Publisher::Tetherly)?;
        self.dll = Some(dll);
        let Some(reg) = (unsafe { GetProcAddress(dll, windows::core::s!("CfRegisterDevice")) })
        else {
            return Err("camerafy_ds.dll lacks CfRegisterDevice (stale build?)".into());
        };
        let reg: RegisterFn = unsafe { std::mem::transmute(reg) };
        let n = wide(name);
        let hr = unsafe { reg(PCWSTR(n.as_ptr()), per_user as i32) };
        if hr.is_err() {
            return Err(format!(
                "CfRegisterDevice: {}{}",
                hr_text(hr.0),
                if per_user {
                    ""
                } else {
                    " (machine-wide registration needs admin)"
                }
            ));
        }
        self.registered = true;
        Ok(())
    }

    pub fn remove(&mut self) {
        if self.registered
            && let Some(dll) = self.dll
            && let Some(f) = unsafe { GetProcAddress(dll, windows::core::s!("CfUnregisterDevice")) }
        {
            let f: UnregisterFn = unsafe { std::mem::transmute(f) };
            let hr = unsafe { f(self.per_user as i32) };
            if hr.is_err() {
                warn!("CfUnregisterDevice: {}", hr_text(hr.0));
            }
        }
        self.registered = false;
        if let Some(dll) = self.dll.take() {
            unsafe {
                let _ = windows::Win32::Foundation::FreeLibrary(dll);
            }
        }
        unsafe {
            if self.user_com64 {
                let k = wide(&class_key());
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()));
            }
            if self.user_com32 {
                let mut k = HKEY::default();
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    windows::core::w!(r"Software\Classes\CLSID"),
                    None,
                    KEY_ALL_ACCESS | KEY_WOW64_32KEY,
                    &mut k,
                ) == ERROR_SUCCESS
                {
                    let c = wide(DS_FILTER_CLSID);
                    let _ = RegDeleteTreeW(k, PCWSTR(c.as_ptr()));
                    let _ = RegCloseKey(k);
                }
            }
        }
        self.user_com64 = false;
        self.user_com32 = false;
    }
}

impl Drop for DsCamera {
    fn drop(&mut self) {
        self.remove();
    }
}

#[derive(Default)]
pub struct MfCamera {
    vcam: Option<windows::Win32::Media::MediaFoundation::IMFVirtualCamera>,
    mf_started: bool,
    pub symbolic_link: String,
}

impl MfCamera {
    pub fn create(&mut self, name: &str) -> Result<(), String> {
        // cameras are shared by the session: a side-by-side test copy never registers one
        if tetherly_windows::instance::active() {
            return Err("no camera device: TETHERLY_INSTANCE is set (test copy)".into());
        }
        use windows::Win32::Media::MediaFoundation::*;
        use windows::core::Interface;
        // an app that still held the last camera open; it lets go within seconds
        if !wait_removed(std::time::Duration::from_secs(10)) {
            warn!("the last Media Foundation camera is still being removed (an app has it open)");
        }
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)
                .map_err(|e| format!("MFStartup: {}", hr_text(e.code().0)))?;
            self.mf_started = true;
            let reg = query_com_server(MF_SOURCE_CLSID, KEY_WOW64_64KEY);
            if !reg.present || !reg.file_exists {
                return Err(if reg.present {
                    format!(
                        "camerafy_mf.dll registered at {} but the file is missing",
                        reg.path
                    )
                } else {
                    "camerafy_mf.dll is not registered: run `camera install` (elevated) once".into()
                });
            }
            // Windows 11 only: resolved at runtime so the exe still loads on Windows 10
            let (is_supported, create_vcam) = mf_virtual_camera_api().ok_or_else(|| {
                "the Media Foundation virtual camera needs Windows 11 (build 22000+)".to_string()
            })?;
            let mut supported = windows::core::BOOL(0);
            let hr = is_supported(MFVirtualCameraType_SoftwareCameraSource.0, &mut supported);
            if hr.is_err() {
                return Err(format!(
                    "MFIsVirtualCameraTypeSupported: {} (needs Windows 11 build 22000+)",
                    hr_text(hr.0)
                ));
            }
            if !supported.as_bool() {
                return Err(
                    "MFIsVirtualCameraTypeSupported: not supported (needs Windows 11 build 22000+)"
                        .into(),
                );
            }
            let n = wide(name);
            let c = wide(MF_SOURCE_CLSID);
            let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
            let hr = create_vcam(
                MFVirtualCameraType_SoftwareCameraSource.0,
                MFVirtualCameraLifetime_Session.0,
                MFVirtualCameraAccess_CurrentUser.0,
                PCWSTR(n.as_ptr()),
                PCWSTR(c.as_ptr()),
                std::ptr::null(),
                0,
                &mut raw,
            );
            if hr.is_err() || raw.is_null() {
                return Err(format!("MFCreateVirtualCamera: {}", hr_text(hr.0)));
            }
            let vcam = IMFVirtualCamera::from_raw(raw);
            if let Err(e) = vcam.Start(None) {
                let mut s = format!("IMFVirtualCamera::Start: {}", hr_text(e.code().0));
                if e.code().0 as u32 == 0xC00D3E85 {
                    s += " (MF_E_SHUTDOWN: the source was shut down when its activator was released)";
                }
                let _ = vcam.Shutdown();
                return Err(s);
            }
            // no SetSymbolicLink: the link comes back as an attribute after Start
            let mut link = windows::core::PWSTR::null();
            let mut len = 0u32;
            if vcam
                .GetAllocatedString(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    &mut link,
                    &mut len,
                )
                .is_ok()
                && !link.is_null()
            {
                self.symbolic_link = link.to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(link.0 as *const _));
            }
            self.vcam = Some(vcam);
        }
        Ok(())
    }

    pub fn remove(&mut self) {
        let v = self.vcam.take();
        self.symbolic_link.clear();
        remove_now(v, std::mem::take(&mut self.mf_started));
    }

    /// [`remove`](Self::remove) that waits `limit` at most. While an app has the camera open
    /// (a call, or a browser that tries every new camera for about 5 s) `Remove` only returns
    /// once the Frame Server let the source go, which held a stop or the app's Close for
    /// seconds. Past the limit the removal goes on by itself; the next [`create`](Self::create)
    /// waits for it, and a process that exits takes its camera with it (session lifetime).
    /// True when the camera was gone within the limit.
    pub fn remove_within(&mut self, limit: std::time::Duration) -> bool {
        let v = self.vcam.take().map(SendCam);
        let started = std::mem::take(&mut self.mf_started);
        self.symbolic_link.clear();
        if v.is_none() && !started {
            return true;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("mf-camera-remove".into()).spawn(move || {
            use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            remove_now(v.map(|v| v.0), started);
            if com {
                unsafe { CoUninitialize() };
            }
            let _ = tx.send(());
        });
        let Ok(t) = spawned else { return false };
        if rx.recv_timeout(limit).is_ok() {
            let _ = t.join();
            return true;
        }
        *removing() = Some(t);
        false
    }
}

/// The MF camera object on the removal thread. It is free-threaded like every MF object.
struct SendCam(windows::Win32::Media::MediaFoundation::IMFVirtualCamera);
// SAFETY: the object is used by one thread at a time (moved, never shared)
unsafe impl Send for SendCam {}

/// A removal [`MfCamera::remove_within`] left running.
fn removing() -> std::sync::MutexGuard<'static, Option<std::thread::JoinHandle<()>>> {
    static R: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);
    R.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits for a removal left running, `limit` at most: the same camera must not be created while
/// its old one is still going. False when it is still running after the limit.
fn wait_removed(limit: std::time::Duration) -> bool {
    let Some(t) = removing().take() else { return true };
    let until = std::time::Instant::now() + limit;
    while !t.is_finished() {
        if std::time::Instant::now() >= until {
            *removing() = Some(t);
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let _ = t.join();
    true
}

fn remove_now(vcam: Option<windows::Win32::Media::MediaFoundation::IMFVirtualCamera>, mf_started: bool) {
    if let Some(v) = vcam {
        unsafe {
            if let Err(e) = v.Remove() {
                verbose!("IMFVirtualCamera::Remove: {}", hr_text(e.code().0));
            }
            let _ = v.Shutdown();
        }
    }
    if mf_started {
        unsafe {
            let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
        }
    }
}

impl Drop for MfCamera {
    fn drop(&mut self) {
        self.remove();
    }
}

pub struct MfRead {
    pub frames: u32,
    pub bytes: u32,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub non_monotonic: u32,
    pub link: String,
}

/// Opens the MF camera whose name contains `name` as an app would and reads `n` samples.
pub fn read_mf_camera(name: &str, n: u32) -> Result<MfRead, String> {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::*;
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let r = match MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            Ok(()) => {
                let r = read_mf_camera_inner(name, n);
                let _ = MFShutdown();
                r
            }
            Err(e) => Err(format!("MFStartup: {}", hr_text(e.code().0))),
        };
        if com {
            CoUninitialize();
        }
        r
    }
}

fn read_mf_camera_inner(name: &str, n: u32) -> Result<MfRead, String> {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    unsafe {
        let mut a = None;
        MFCreateAttributes(&mut a, 1).map_err(|e| e.to_string())?;
        let a = a.ok_or("MFCreateAttributes")?;
        let _ = a.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        );
        let mut devs: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&a, &mut devs, &mut count)
            .map_err(|e| format!("MFEnumDeviceSources: {}", hr_text(e.code().0)))?;
        let mut mine = None;
        let mut link = String::new();
        for i in 0..count as usize {
            let Some(d) = (*devs.add(i)).take() else {
                continue;
            };
            let mut s = windows::core::PWSTR::null();
            let mut l = 0;
            if d.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut s, &mut l)
                .is_ok()
            {
                if mine.is_none() && s.to_string().unwrap_or_default().contains(name) {
                    let mut ls = windows::core::PWSTR::null();
                    if d.GetAllocatedString(
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                        &mut ls,
                        &mut l,
                    )
                    .is_ok()
                    {
                        link = ls.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(ls.0 as *const _));
                    }
                    mine = Some(d);
                }
                CoTaskMemFree(Some(s.0 as *const _));
            }
        }
        CoTaskMemFree(Some(devs as *const _));
        let mine = mine.ok_or_else(|| format!("no Media Foundation camera named \"{name}\""))?;
        let src: IMFMediaSource = mine
            .ActivateObject()
            .map_err(|e| format!("ActivateObject: {}", hr_text(e.code().0)))?;
        let rd =
            MFCreateSourceReaderFromMediaSource(&src, None).map_err(|e| hr_text(e.code().0))?;
        let mut r = MfRead {
            frames: 0,
            bytes: 0,
            width: 0,
            height: 0,
            fps: 0.0,
            non_monotonic: 0,
            link,
        };
        if let Ok(mt) = rd.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) {
            let v = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            r.width = (v >> 32) as u32;
            r.height = v as u32;
        }
        let t0 = std::time::Instant::now();
        let mut last = -1i64;
        let res = loop {
            if r.frames >= n || t0.elapsed().as_secs() >= 10 {
                break Ok(());
            }
            let mut ts = 0i64;
            let mut flags = 0u32;
            let mut s = None;
            // synchronous mode: a null flags pointer is E_POINTER
            if let Err(e) = rd.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut s),
            ) {
                break Err(format!("ReadSample: {}", hr_text(e.code().0)));
            }
            if let Some(s) = s {
                r.bytes = s.GetTotalLength().unwrap_or(0);
                if last >= 0 && ts <= last {
                    r.non_monotonic += 1;
                }
                last = ts;
                r.frames += 1;
            }
        };
        r.fps = r.frames as f64 / t0.elapsed().as_secs_f64().max(1e-6);
        drop(rd);
        let _ = src.Shutdown();
        res.map(|_| r)
    }
}

type IsVcamSupportedFn = unsafe extern "system" fn(i32, *mut windows::core::BOOL) -> HRESULT;
type CreateVcamFn = unsafe extern "system" fn(
    i32,
    i32,
    i32,
    PCWSTR,
    PCWSTR,
    *const windows::core::GUID,
    u32,
    *mut *mut std::ffi::c_void,
) -> HRESULT;

/// mfsensorgroup.dll's virtual camera entry points (Windows 11), from System32 only.
fn mf_virtual_camera_api() -> Option<(IsVcamSupportedFn, CreateVcamFn)> {
    use windows::core::{s, w};
    // SAFETY: the signatures match mfvirtualcamera.h; the module stays loaded.
    unsafe {
        let m = LoadLibraryExW(w!("mfsensorgroup.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let a = GetProcAddress(m, s!("MFIsVirtualCameraTypeSupported"))?;
        let b = GetProcAddress(m, s!("MFCreateVirtualCamera"))?;
        type Raw = unsafe extern "system" fn() -> isize;
        Some((std::mem::transmute::<Raw, IsVcamSupportedFn>(a), std::mem::transmute::<Raw, CreateVcamFn>(b)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_removal_left_running_is_waited_for_once() {
        // no camera: nothing to wait for
        assert!(MfCamera::default().remove_within(Duration::from_millis(1)));
        assert!(wait_removed(Duration::from_millis(1)));
        // one that takes 200 ms: still running after 20 ms, gone within a second
        *removing() = Some(std::thread::spawn(|| std::thread::sleep(Duration::from_millis(200))));
        assert!(!wait_removed(Duration::from_millis(20)));
        let t = Instant::now();
        assert!(wait_removed(Duration::from_secs(1)));
        assert!(t.elapsed() < Duration::from_millis(900));
        assert!(removing().is_none());
    }
}
