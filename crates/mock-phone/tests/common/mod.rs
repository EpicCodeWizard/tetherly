//! The real PC side (`datalink::Link::global` with its real detector and `Wired` transport)
//! brought up against the process's mock phone over usbmux. Profiles and caches go to a temp
//! folder of the test process, never the user's.
#![allow(dead_code)]

use datalink::{Kind, Link};
use mock_phone::MockPhone;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub fn temp() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("tetherly-mock-phone-test-{}", std::process::id()))
}

/// The mock and the link up on it, once per process. Tests hold the returned guard: they share
/// the link and the phone.
pub fn up() -> (Arc<MockPhone>, &'static Link, MutexGuard<'static, ()>) {
    static ONE: Mutex<()> = Mutex::new(());
    static M: OnceLock<Arc<MockPhone>> = OnceLock::new();
    let g = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let m = M
        .get_or_init(|| {
            let t = temp();
            let _ = std::fs::create_dir_all(t.join("Roaming"));
            let _ = std::fs::create_dir_all(t.join("Local"));
            // nothing of the user's profile is read or written
            std::env::set_var("APPDATA", t.join("Roaming"));
            std::env::set_var("LOCALAPPDATA", t.join("Local"));
            std::env::set_var("TETHERLY_PHOTOS_CACHE", t.join("photos-cache"));
            std::env::set_var("TETHERLY_LINK_KINDS", "wired");
            // the status watcher reads no real phone over Bluetooth
            std::env::set_var("TETHERLY_NO_BLUETOOTH", "1");
            if std::env::var_os("TETHERLY_MOCK_FILES_MB").is_none() {
                std::env::set_var("TETHERLY_MOCK_FILES_MB", "16");
            }
            datalink::store::set_path(t.join("datalink.json"));
            let m = MockPhone::shared();
            let l = Link::global();
            l.allow(&[Kind::Wired]);
            // no Wi-Fi probe from a test: it asks the router and raises a firewall prompt for a new exe
            datalink::setup::hold_probe(true);
            datalink::setup::auto_start();
            m
        })
        .clone();
    let l = Link::global();
    m.plug();
    m.set_app(true);
    assert!(wait(Duration::from_secs(20), || wired_up(l)), "the link did not come up on the mock's cable: {:?}", l.status());
    (m, l, g)
}

pub fn wired_up(l: &Link) -> bool {
    l.status().transports.iter().any(|t| t.transport.as_ref().is_some_and(|t| t.kind == Kind::Wired))
}

pub fn wait(t: Duration, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + t;
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

pub fn report(cell: &str, what: &str, us: &mut [u64]) {
    us.sort_unstable();
    let n = us.len();
    if n == 0 {
        println!("bench {cell} {what}: n=0");
        return;
    }
    let p = |q: f64| us[((n as f64 * q).ceil() as usize).clamp(1, n) - 1];
    println!("bench {cell} {what}: n={n} p50={}us p95={}us p99={}us max={}us", p(0.50), p(0.95), p(0.99), us[n - 1]);
}
