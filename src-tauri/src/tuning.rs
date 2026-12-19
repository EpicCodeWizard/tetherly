//! Host-side latency work: CPU placement for host threads and WebView2, warm start.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use tetherly_windows::cpu::{self, Role};
use tetherly_windows::thread;

/// For host threads (log drain, warm start, WebView2 watcher): low priority on the `role` CPUs.
pub fn host_background_thread(role: Role) {
    thread::set_low_priority();
    let ids = cpu::plan().cpus(role);
    if !ids.is_empty() {
        thread::set_cpus(ids);
    }
}

struct Entry {
    pid: u32,
    parent: u32,
    name: String,
}

fn processes() -> Vec<Entry> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(e.szExeFile.len());
            out.push(Entry {
                pid: e.th32ProcessID,
                parent: e.th32ParentProcessID,
                name: String::from_utf16_lossy(&e.szExeFile[..n]),
            });
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

fn descendants(root: u32) -> Vec<(u32, String)> {
    let all = processes();
    let mut out: Vec<(u32, String)> = Vec::new();
    let mut frontier = vec![root];
    while let Some(p) = frontier.pop() {
        for e in all
            .iter()
            .filter(|e| e.parent == p && e.pid != root && e.pid != 0)
        {
            if !out.iter().any(|(pid, _)| *pid == e.pid) {
                out.push((e.pid, e.name.clone()));
                frontier.push(e.pid);
            }
        }
    }
    out
}

/// Each WebView2 process gets ABOVE_NORMAL priority, so scrolling and input stay smooth when the
/// PC is busy: one step over other apps, below the HIGH of the audio/video pipelines, never
/// REALTIME. A process default CPU set (when the plan has WebView CPUs) steers every thread of
/// another process without affinity's hard, inherited limit; this process keeps none, it would
/// also cover feature threads with no role. Returns how many were handled now.
pub fn place_webview(already: &mut Vec<u32>) -> usize {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_SET_INFORMATION,
        PROCESS_SET_LIMITED_INFORMATION, SetPriorityClass, SetProcessDefaultCpuSets,
    };
    let ids = cpu::plan().cpus(Role::WebView);
    let mut n = 0;
    for (pid, name) in descendants(std::process::id()) {
        if !name.eq_ignore_ascii_case("msedgewebview2.exe") || already.contains(&pid) {
            continue;
        }
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_SET_LIMITED_INFORMATION, false, pid) {
                let prio = SetPriorityClass(h, ABOVE_NORMAL_PRIORITY_CLASS).is_ok();
                let cpus = !ids.is_empty() && SetProcessDefaultCpuSets(h, Some(ids)).as_bool();
                if prio || cpus {
                    n += 1;
                }
                let _ = CloseHandle(h);
            }
        }
        already.push(pid);
    }
    n
}

/// For the life of the app: WebView2 processes come and go as the window closes and reopens.
pub fn spawn_webview_placer() {
    let _ = std::thread::Builder::new()
        .name("webview-placer".into())
        .spawn(|| {
            host_background_thread(Role::Logging);
            let mut placed = Vec::new();
            let mut waits = [500u64, 1000, 2000, 4000].into_iter();
            loop {
                let ms = waits.next().unwrap_or(10_000);
                std::thread::sleep(std::time::Duration::from_millis(ms));
                place_webview(&mut placed);
            }
        });
}

static WARM: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn warm_report() -> &'static Mutex<Vec<String>> {
    WARM.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn warm_lines() -> Vec<String> {
    warm_report()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Same lookup as `image_utils::clipboard::cbpng::default_directory`.
fn imaging_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CLIPBRIDGE_IMAGING_DIR") {
        return PathBuf::from(d);
    }
    if let Some(d) = exe_dir()
        .map(|d| d.join("imaging"))
        .filter(|d| d.join("cbpng.dll").exists())
    {
        return d;
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates")
        .join("image-utils")
        .join("native")
        .join("imaging")
}

fn load(
    path: &Path,
    flags: windows::Win32::System::LibraryLoader::LOAD_LIBRARY_FLAGS,
) -> Option<windows::Win32::Foundation::HMODULE> {
    use windows::Win32::System::LibraryLoader::LoadLibraryExW;
    let p = windows::core::HSTRING::from(path.as_os_str());
    unsafe { LoadLibraryExW(&p, None, flags) }.ok()
}

/// Loads, once and for good, what features load on first start, with the same paths and flags.
/// Touches no device: no `cuInit`, usbmux, phone or libusb scan; for WinFsp only `FspLoad`.
pub fn warm_start() {
    static ONCE: OnceLock<()> = OnceLock::new();
    if ONCE.set(()).is_err() {
        return;
    }
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    let total = Instant::now();
    let mut lines = Vec::new();
    let mut step = |label: &str, f: &mut dyn FnMut() -> Result<(), String>| {
        let t = Instant::now();
        let r = f();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        lines.push(match r {
            Ok(()) => format!("{label} {ms:.1} ms"),
            Err(e) => format!("{label} skipped ({e})"),
        });
    };
    let exe = exe_dir();
    step("libusb0", &mut || {
        let local = exe
            .as_ref()
            .map(|d| d.join("libusb0.dll"))
            .filter(|p| p.exists());
        let ok = match local {
            Some(p) => tetherly_windows::dll::load_app_dll(
                &p,
                tetherly_windows::dll::Publisher::Signed(tetherly_windows::dll::LIBUSB_SIGNER),
            )
            .is_ok(),
            None => load(Path::new("libusb0.dll"), LOAD_LIBRARY_SEARCH_SYSTEM32).is_some(),
        };
        if ok { Ok(()) } else { Err("not found".into()) }
    });
    step("tetherfs_volume+winfsp", &mut || {
        let p = exe
            .as_ref()
            .map(|d| d.join("tetherfs_volume.dll"))
            .filter(|p| p.exists())
            .ok_or("not built")?;
        let m = tetherly_windows::dll::load_app_dll(&p, tetherly_windows::dll::Publisher::Tetherly)?;
        let f = unsafe { GetProcAddress(m, windows::core::s!("tfv_winfsp_load")) }
            .ok_or("no tfv_winfsp_load")?;
        let f: unsafe extern "C" fn() -> i32 = unsafe { std::mem::transmute(f) };
        if unsafe { f() } == 1 {
            Ok(())
        } else {
            Err("WinFsp not installed".into())
        }
    });
    step("imaging", &mut || {
        let p = imaging_dir().join("cbpng.dll");
        if !p.exists() {
            return Err("not found".into());
        }
        tetherly_windows::dll::check_app_dll(&p, tetherly_windows::dll::Publisher::Tetherly)?;
        // same flags as image_utils' cbpng load, so this warms the same module
        load(&p, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map(|_| ())
            .ok_or_else(|| "load failed".into())
    });
    step("mfsensorgroup", &mut || {
        load(Path::new("mfsensorgroup.dll"), LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map(|_| ())
            .ok_or_else(|| "not found".into())
    });
    // driver libraries and the decode device, held until exit so a Start pays no device
    // creation; the keepalive does not run for it
    step("gpu device", &mut || gpu::warm().map(|_| ()));
    lines.push(format!(
        "total {:.1} ms",
        total.elapsed().as_secs_f64() * 1000.0
    ));
    *warm_report().lock().unwrap_or_else(|e| e.into_inner()) = lines;
}

/// Call after every feature has stopped.
pub fn release_gpu_warm() {
    gpu::release_warm();
}

pub fn spawn_warm_start() {
    let _ = std::thread::Builder::new()
        .name("warm-start".into())
        .spawn(|| {
            host_background_thread(Role::Logging);
            warm_start();
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_start_runs_once_and_reports_every_item() {
        warm_start();
        warm_start();
        let l = warm_lines();
        // the NVIDIA driver loads moved into gpu::warm ("gpu device"), so five steps and the total
        let steps = ["libusb0", "tetherfs_volume+winfsp", "imaging", "mfsensorgroup", "gpu device"];
        assert_eq!(l.len(), steps.len() + 1, "{l:?}");
        for (line, step) in l.iter().zip(steps) {
            assert!(line.starts_with(&format!("{step} ")), "{line} is not {step}");
        }
        assert!(l.last().unwrap().starts_with("total "));
        release_gpu_warm();
    }
}
