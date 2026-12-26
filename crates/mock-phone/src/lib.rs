//! A mock iPhone on the cable, for running Tetherly, its tests and benches with no phone.
//!
//! It is a usbmux daemon on 127.0.0.1 ([`usbmuxd`]) with one iPhone attached over "USB":
//! lockdownd ([`lockdownd`]: device info, battery, disk usage over TLS with a made-up pairing)
//! and the Tetherly app's data link port ([`link`], the phone side of `datalink`'s wire format)
//! with every service the desktop opens over the cable ([`services`]), all on made-up data.
//! Every connection the PC opens goes through a shaped cable ([`shape`]): latency, jitter,
//! bandwidth, stalls, cuts and refused connects, changeable while it runs.
//!
//! The desktop needs no change to use it: point its usbmux clients at the mock's port
//! (`TETHERLY_USBMUX_PORT`, or [`usb::usbmux::set_port_override`] in process) and the real
//! `datalink::Wired` transport, device status and every feature reach it as they reach a phone.
//! A control port ([`ctl`]) plugs and unplugs the cable, changes the shape, copies on the phone,
//! adds contacts and photos, and reports counters.

pub mod config;
pub mod ctl;
pub mod data;
pub mod link;
pub mod lockdownd;
pub mod services;
pub mod shape;
pub mod stats;
pub mod usbmuxd;

pub use config::{Config, Shape};

use services::{clipboard::Clipboard, contacts::Book, files::Files, photos::Library};
use stats::Stats;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use usbmuxd::UsbEvent;

struct Attach {
    /// The usbmux device id while plugged in; a new one on every plug-in, as usbmuxd does.
    id: Option<i64>,
    next: i64,
    /// Cancelled by an unplug (or a carrier drop): every connection of this plug-in ends.
    kill: CancellationToken,
}

pub struct MockPhone {
    pub cfg: Config,
    pub stats: Arc<Stats>,
    pub shaper: Arc<shape::Shaper>,
    pub phone: Arc<link::Phone>,
    pub contacts: Arc<Book>,
    pub photos: Arc<Library>,
    pub files: Arc<Files>,
    pub clipboard: Arc<Clipboard>,
    pub battery: AtomicU8,
    pub charging: AtomicBool,
    /// The Tetherly app is open on the phone: its port takes connections.
    pub app_open: AtomicBool,
    name: Mutex<String>,
    attach: Mutex<Attach>,
    pub usb_events: broadcast::Sender<UsbEvent>,
    /// The held coordination connection (port 47130): a new one replaces it.
    pub coord: Mutex<Option<CancellationToken>>,
    pub usbmux_port: u16,
    pub ctl_port: u16,
    rt: tokio::runtime::Handle,
    _rt: Mutex<Option<tokio::runtime::Runtime>>,
}

/// `%TEMP%\tetherly-mock-phone`, or `tetherly-mock-phone-<id>` with `TETHERLY_INSTANCE` set, so
/// mocks of side-by-side test copies never share a folder.
pub fn temp_root() -> std::path::PathBuf {
    std::env::temp_dir().join(tetherly_windows::instance::file_name("tetherly-mock-phone"))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl MockPhone {
    /// Starts the mock on a runtime of its own (so its timing does not depend on the caller's)
    /// with the phone plugged in and its app open.
    pub fn start(cfg: Config) -> io::Result<Arc<MockPhone>> {
        shape::timer_1ms();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).thread_name("mock-phone").enable_all().build()?;
        let usbmux = std::net::TcpListener::bind(("127.0.0.1", cfg.usbmux_port))?;
        let ctl = std::net::TcpListener::bind(("127.0.0.1", cfg.ctl_port))?;
        usbmux.set_nonblocking(true)?;
        ctl.set_nonblocking(true)?;
        let (usbmux_port, ctl_port) = (usbmux.local_addr()?.port(), ctl.local_addr()?.port());
        let files_dir = cfg.files_dir.clone().unwrap_or_else(|| temp_root().join(format!("files-{}", cfg.seed)));
        services::files::populate(&files_dir, cfg.seed, cfg.files_many, cfg.files_big_mb)?;
        let stats = Arc::new(Stats::default());
        let m = Arc::new(MockPhone {
            shaper: shape::Shaper::new(cfg.shape, stats.clone()),
            phone: link::Phone::new(stats.clone(), &format!("mock-{}", cfg.udid)),
            contacts: Book::new(cfg.seed, cfg.contacts, cfg.contact_photo_every),
            photos: Library::new(&cfg),
            files: Files::new(files_dir, &cfg.device_name, cfg.storage_total, cfg.storage_free),
            clipboard: Arc::default(),
            battery: AtomicU8::new(cfg.battery),
            charging: AtomicBool::new(cfg.charging),
            app_open: AtomicBool::new(true),
            name: Mutex::new(cfg.device_name.clone()),
            attach: Mutex::new(Attach { id: Some(1), next: 2, kill: CancellationToken::new() }),
            usb_events: broadcast::channel(64).0,
            coord: Mutex::default(),
            usbmux_port,
            ctl_port,
            rt: rt.handle().clone(),
            _rt: Mutex::new(None),
            stats,
            cfg,
        });
        {
            let _g = rt.enter();
            services::register(&m);
            let l = tokio::net::TcpListener::from_std(usbmux)?;
            rt.spawn(usbmuxd::run(m.clone(), l));
            let l = tokio::net::TcpListener::from_std(ctl)?;
            rt.spawn(ctl::run(m.clone(), l));
            if m.cfg.clip_every_ms > 0 {
                services::clipboard::auto_copy(m.clone(), Duration::from_millis(m.cfg.clip_every_ms));
            }
        }
        *lock(&m._rt) = Some(rt);
        Ok(m)
    }

    /// One mock for the whole process, from the environment ([`Config::from_env`]), with every
    /// usbmux client of the process sent to it. For tests and benches.
    pub fn shared() -> Arc<MockPhone> {
        static M: OnceLock<Arc<MockPhone>> = OnceLock::new();
        M.get_or_init(|| {
            let m = MockPhone::start(Config::from_env().expect("mock phone config")).expect("start the mock phone");
            m.install();
            m
        })
        .clone()
    }

    /// Sends this process's usbmux clients to the mock.
    pub fn install(&self) {
        usb::usbmux::set_port_override(self.usbmux_port);
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    pub fn device_name(&self) -> String {
        lock(&self.name).clone()
    }

    pub fn set_device_name(&self, n: &str) {
        *lock(&self.name) = n.into();
    }

    /// The device id while plugged in.
    pub fn attached(&self) -> Option<i64> {
        lock(&self.attach).id
    }

    /// A token that ends with the current plug-in (or the next carrier drop).
    pub fn epoch(&self) -> CancellationToken {
        lock(&self.attach).kill.child_token()
    }

    /// The cable comes out: `Detached` on every `Listen`, every connection ends.
    pub fn unplug(&self) {
        let mut a = lock(&self.attach);
        if let Some(id) = a.id.take() {
            a.kill.cancel();
            a.kill = CancellationToken::new();
            self.stats.add(&self.stats.unplugs, 1);
            let _ = self.usb_events.send(UsbEvent::Detached(id));
        }
    }

    /// The cable goes in: a new device id, `Attached` on every `Listen`.
    pub fn plug(&self) {
        let mut a = lock(&self.attach);
        if a.id.is_none() {
            let id = a.next;
            a.next += 1;
            a.id = Some(id);
            self.stats.add(&self.stats.plugs, 1);
            let _ = self.usb_events.send(UsbEvent::Attached(id));
        }
    }

    /// Every connection ends while the phone stays plugged in (the app's sockets reset): what
    /// the link's repair brings back.
    pub fn drop_carriers(&self) {
        let mut a = lock(&self.attach);
        a.kill.cancel();
        a.kill = CancellationToken::new();
    }

    /// The Tetherly app on the phone opens or closes: closed refuses its port (usbmux result
    /// 3) and ends its connections; lockdown still answers.
    pub fn set_app(&self, open: bool) {
        self.app_open.store(open, Ordering::Relaxed);
        if !open {
            self.drop_carriers();
        }
    }

    /// Variables that send a Tetherly process to this mock and keep it off any real phone:
    /// usbmux here, the data link on the cable only, no Bluetooth features, no admin prompt.
    pub fn app_env(&self) -> Vec<(String, String)> {
        vec![
            (usb::usbmux::OVERRIDE_ENV.into(), self.usbmux_port.to_string()),
            ("TETHERLY_LINK_KINDS".into(), "wired".into()),
            ("TETHERLY_NO_BLUETOOTH".into(), "1".into()),
            // no UAC prompt at startup (driver and firewall steps are for a real phone)
            ("TETHERLY_NO_ADMIN".into(), "1".into()),
        ]
    }

    /// Stops the mock: the cable comes out and the runtime ends in the background.
    pub fn stop(&self) {
        self.unplug();
        if let Some(rt) = lock(&self._rt).take() {
            rt.shutdown_background();
        }
    }
}
