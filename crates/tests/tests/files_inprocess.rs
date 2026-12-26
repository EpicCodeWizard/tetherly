//! files-windows embedded in a host process with the loopback fake phone. Never mounts
//! (the stop comes before the mount step), never touches usbmux.

use windows_mic as windows;

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use files_windows::api;
use files_windows::backend::local_fs::LocalFsBackend;
use tetherly_tests::files::testing::FakeServer;
use tetherly_windows::{Ctx, Host, Stream};

#[derive(Default)]
struct Capture {
    lines: Mutex<Vec<String>>,
    ready: Mutex<Option<String>>,
}

impl Host for Capture {
    fn log(&self, _s: Stream, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
    fn ready(&self, detail: &str) {
        *self.ready.lock().unwrap() = Some(detail.to_string());
    }
}

impl Capture {
    fn has(&self, needle: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l.contains(needle))
    }
    fn wait_ready(&self, timeout: Duration) -> Option<String> {
        let t = Instant::now();
        while t.elapsed() < timeout {
            if let Some(r) = self.ready.lock().unwrap().clone() {
                return Some(r);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

/// The DLL tests check that the module is unloaded, so they must not overlap.
static DLL_TESTS: Mutex<()> = Mutex::new(());

fn winfsp_ready() -> bool {
    let Some(p) = files_windows::volume::BUILT_DLL_PATH else { return false };
    files_windows::volume::VolumeDll::load_from(std::path::Path::new(p)).map(|d| d.winfsp_load()).unwrap_or(false)
}

fn dll_loaded() -> bool {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    unsafe { GetModuleHandleW(windows::core::w!("tetherfs_volume.dll")) }.is_ok()
}

fn fixture(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("tfw-inproc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/a.txt"), b"abc").unwrap();
    dir
}

#[test]
fn mount_run_twice_in_one_process() {
    let _serial = DLL_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let dir = fixture("twice");
    let server = FakeServer::start(Arc::new(LocalFsBackend::new(&dir.to_string_lossy()))).unwrap();
    for round in 0..2 {
        let cap = Arc::new(Capture::default());
        let (ctx, ctl) = Ctx::new(cap.clone());
        ctl.stop.stop(); // before the mount step: preload runs, no drive is created
        let opts = api::Options {
            transport: api::Transport::Loopback(server.port()),
            letter: 'Q',
            name: Some(format!("inproc-test-{}", std::process::id())),
            preload: true,
            ..Default::default()
        };
        let rc = api::run(opts, ctx);
        assert_eq!(rc, 0, "round {round}: {:?}", cap.lines.lock().unwrap());
        assert!(cap.has("ready in"), "round {round}: preload went through the DLL");
        assert!(cap.has("start: pid"), "log routed through the ctx: {:?}", cap.lines.lock().unwrap());
        assert!(cap.ready.lock().unwrap().is_none(), "never mounted");
        assert!(!dll_loaded(), "round {round}: tetherfs_volume.dll unloaded after run");
        assert!(api::unmount('Q').is_err(), "the stop event is gone after run");
    }
    let _ = std::fs::remove_dir_all(
        files_windows::path_util::windows_join(&files_windows::folders::cache_root(), &format!("inproc-test-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A phone that accepts and hangs up (a suspended app): a stop must not wait out
/// the 2 minute resend window.
#[test]
fn stop_while_waiting_for_the_phone() {
    let _serial = DLL_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    if !winfsp_ready() {
        eprintln!("WinFsp or tetherfs_volume.dll not available; skipped");
        return;
    }
    let ls = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = ls.local_addr().unwrap().port();
    let quit = Arc::new(AtomicBool::new(false));
    let q2 = quit.clone();
    let srv = std::thread::spawn(move || {
        for c in ls.incoming() {
            if q2.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(mut c) = c {
                let mut b = [0u8; 16];
                let _ = c.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = c.read(&mut b);
            }
        }
    });
    let cap = Arc::new(Capture::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let opts = api::Options {
        transport: api::Transport::Loopback(port),
        letter: 'R',
        name: Some(format!("inproc-wait-{}", std::process::id())),
        preload: true,
        ..Default::default()
    };
    let h = std::thread::spawn(move || api::run(opts, ctx));
    std::thread::sleep(Duration::from_millis(1500));
    let t = Instant::now();
    ctl.stop.stop();
    let rc = h.join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(10), "stop took {:?}", t.elapsed());
    assert_eq!(rc, 0);
    assert!(cap.ready.lock().unwrap().is_none());
    assert!(!dll_loaded());
    quit.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(("127.0.0.1", port));
    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(
        files_windows::path_util::windows_join(&files_windows::folders::cache_root(), &format!("inproc-wait-{}", std::process::id())),
    );
}

#[test]
fn already_running_letter() {
    let _serial = DLL_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::CreateEventW;
    let h = unsafe { CreateEventW(None, true, false, windows::core::w!("Local\\TetherFS_Unmount_S")) }.unwrap();
    let cap = Arc::new(Capture::default());
    let (ctx, _ctl) = Ctx::new(cap.clone());
    let rc = api::run(api::Options { transport: api::Transport::Loopback(9), letter: 'S', ..Default::default() }, ctx);
    unsafe {
        let _ = CloseHandle(h);
    }
    assert_eq!(rc, 1);
    assert!(cap.has("already mounted at S:"));
}

fn netbench_round() -> u16 {
    let cap = Arc::new(Capture::default());
    let (ctx, ctl) = Ctx::new(cap.clone());
    let h = std::thread::spawn(move || tetherly_tests::files::api::netbench::run(tetherly_tests::files::api::netbench::Options { loopback: true, ..Default::default() }, ctx));
    let ready = cap.wait_ready(Duration::from_secs(5)).expect("netbench ready");
    let p: Vec<u16> = ready.split(' ').skip(1).map(|x| x.parse().unwrap()).collect();
    let mut c = TcpStream::connect(("127.0.0.1", p[0])).unwrap();
    use std::io::Write;
    c.write_all(b"PING 7\n").unwrap();
    let mut buf = [0u8; 7];
    c.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"PONG 7\n");
    let _idle = TcpStream::connect(("127.0.0.1", p[1])).unwrap();
    let t = Instant::now();
    ctl.stop.stop();
    assert_eq!(h.join().unwrap(), 0);
    assert!(t.elapsed() < Duration::from_secs(5), "netbench stop took {:?}", t.elapsed());
    p[0]
}

#[test]
fn netbench_run_twice_in_one_process() {
    let first = netbench_round();
    // every listener and handler was shut down
    assert!(TcpListener::bind(("127.0.0.1", first)).is_ok());
    netbench_round();
    assert!(tetherly_tests::files::api::netbench::selftest().is_ok());
}

#[test]
fn mount_options_from_args() {
    let o = api::Options::from_args(&["--usb".into(), "--letter".into(), "p".into(), "--no-preload".into()]).unwrap();
    assert_eq!((o.transport, o.letter, o.preload), (api::Transport::Usb, 'P', false));
    let o = api::Options::from_args(&["--local".into(), "C:\\x".into(), "--letter".into(), "X".into(), "--name".into(), "N".into()]).unwrap();
    assert_eq!(o.transport, api::Transport::Local("C:\\x".into()));
    assert!(api::Options::from_args(&["--letter".into(), "P".into()]).is_err());
    let pre = tetherly_tests::files::api::preflight(true);
    let text = pre.clone().unwrap_or_else(|e| e);
    assert!(text.contains("\"kind\":\"install\"") && !text.contains("\"kind\":\"phone\""));
}
