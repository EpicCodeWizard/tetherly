//! The controller, the transport factory and the UI-free app core. Both modes run the clipboard
//! service on the data link; the mode setting is kept for the UI.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use super::cbpng::{CbPng, PngConverter};
use super::image_to_png::ImageToPngClipboard;
use super::log::AppEventLog;
use super::platform::{LanInterface, PairingUrl, lan_interfaces};
use super::settings::*;
use crate::clip::adapter::WindowsClipboardAdapter;
use crate::clip::capture::CaptureOptions;
use crate::clip::restore_plan::RestoreOptions;
use crate::core::*;
use crate::usbmux::wired::{LatencyFn, WiredOptions, WiredService};

#[derive(Clone, Default)]
pub struct Tuning {
    pub hold: Option<bool>,
    pub eager_limit: Option<u64>,
    pub pin_background: Option<bool>,
    pub latency: Option<LatencyFn>,
}

pub trait TransportFactory: Send + Sync {
    fn create(&self, mode: BridgeMode, context: Arc<dyn BridgeContext>) -> CbResult<Arc<dyn TransportService>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Stopped,
    Starting,
    Running,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingState {
    Unpaired,
    Waiting,
    Paired,
}

#[derive(Clone, Debug)]
pub struct BridgeState {
    pub mode: BridgeMode,
    pub run_state: RunState,
    pub error: Option<String>,
    pub last_event: Option<ClipEvent>,
    pub pairing: PairingState,
}

struct Ctl {
    desired: BridgeMode,
    enabled: bool,
    disposed: bool,
    run_state: RunState,
    error: Option<String>,
    last_event: Option<ClipEvent>,
    pc_name: String,
    token: Option<String>,
    require_pairing_on_wired: bool,
    pairing_confirmed: bool,
}

type Hook<T> = Mutex<Option<Arc<dyn Fn(T) + Send + Sync>>>;

/// Runs only the selected transport, switches live, serializes transitions; also the BridgeContext.
pub struct BridgeController {
    factory: Arc<dyn TransportFactory>,
    log: Arc<AppEventLog>,
    transition: tokio::sync::Mutex<()>,
    services: Mutex<HashMap<u8, Arc<dyn TransportService>>>,
    st: Mutex<Ctl>,
    me: Weak<BridgeController>,
    pub on_pairing_confirmed: Hook<()>,
    pub on_state: Hook<BridgeState>,
}

fn key(m: BridgeMode) -> u8 {
    m as u8
}

struct Ctx(Weak<BridgeController>);

impl BridgeContext for Ctx {
    fn mode(&self) -> BridgeMode {
        self.0.upgrade().map(|c| c.st.lock().unwrap().desired).unwrap_or(BridgeMode::Wired)
    }
    fn pc_name(&self) -> String {
        self.0.upgrade().map(|c| c.st.lock().unwrap().pc_name.clone()).unwrap_or_default()
    }
    fn token(&self) -> Option<String> {
        self.0.upgrade().and_then(|c| c.st.lock().unwrap().token.clone())
    }
    fn require_pairing_on_wired(&self) -> bool {
        self.0.upgrade().map(|c| c.st.lock().unwrap().require_pairing_on_wired).unwrap_or(false)
    }
}

impl BridgeController {
    pub fn new(
        factory: Arc<dyn TransportFactory>,
        log: Arc<AppEventLog>,
        mode: BridgeMode,
        pc_name: String,
        token: Option<String>,
        require_pairing_on_wired: bool,
        pairing_confirmed: bool,
    ) -> Arc<Self> {
        let confirmed = pairing_confirmed && token.is_some();
        Arc::new_cyclic(|me| Self {
            factory,
            log,
            transition: tokio::sync::Mutex::new(()),
            services: Mutex::new(HashMap::new()),
            st: Mutex::new(Ctl {
                desired: mode,
                enabled: false,
                disposed: false,
                run_state: RunState::Stopped,
                error: None,
                last_event: None,
                pc_name,
                token,
                require_pairing_on_wired,
                pairing_confirmed: confirmed,
            }),
            me: me.clone(),
            on_pairing_confirmed: Mutex::new(None),
            on_state: Mutex::new(None),
        })
    }

    pub fn context(&self) -> Arc<dyn BridgeContext> {
        Arc::new(Ctx(self.me.clone()))
    }

    pub fn mode(&self) -> BridgeMode {
        self.st.lock().unwrap().desired
    }

    pub fn token(&self) -> Option<String> {
        self.st.lock().unwrap().token.clone()
    }

    pub fn state(&self) -> BridgeState {
        let s = self.st.lock().unwrap();
        BridgeState {
            mode: s.desired,
            run_state: s.run_state,
            error: s.error.clone(),
            last_event: s.last_event.clone(),
            pairing: if s.token.is_none() {
                PairingState::Unpaired
            } else if s.pairing_confirmed {
                PairingState::Paired
            } else {
                PairingState::Waiting
            },
        }
    }

    pub fn transport_failed(&self) -> bool {
        self.services.lock().unwrap().values().any(|s| s.is_running() && s.failed())
    }

    pub fn is_service_running(&self, mode: BridgeMode) -> bool {
        self.services.lock().unwrap().get(&key(mode)).is_some_and(|s| s.is_running())
    }

    pub fn update_context(&self, pc_name: String, token: Option<String>, require: bool) {
        {
            let mut s = self.st.lock().unwrap();
            if token != s.token {
                s.pairing_confirmed = false;
            }
            s.pc_name = pc_name;
            s.token = token;
            s.require_pairing_on_wired = require;
        }
        self.raise_state();
    }

    pub async fn start(&self) {
        {
            let mut s = self.st.lock().unwrap();
            if s.disposed {
                return;
            }
            s.enabled = true;
        }
        self.apply(false).await;
    }

    /// With concurrent calls the last one wins and only one transport ever runs.
    pub async fn set_mode(&self, mode: BridgeMode) {
        {
            let mut s = self.st.lock().unwrap();
            if s.disposed {
                return;
            }
            s.desired = mode;
        }
        self.raise_state();
        self.apply(false).await;
    }

    pub async fn retry(&self) {
        self.apply(false).await;
    }

    pub async fn rebuild(&self) {
        self.apply(true).await;
    }

    async fn apply(&self, rebuild: bool) {
        let _t = self.transition.lock().await;
        let target = {
            let s = self.st.lock().unwrap();
            if s.disposed || !s.enabled {
                return;
            }
            s.desired
        };
        if rebuild {
            let all: Vec<u8> = self.services.lock().unwrap().keys().copied().collect();
            for m in all {
                self.dispose_service(m).await;
            }
        }
        let snapshot: Vec<(u8, Arc<dyn TransportService>)> = self.services.lock().unwrap().iter().map(|(k, v)| (*k, v.clone())).collect();
        let others: Vec<(u8, Arc<dyn TransportService>)> = snapshot.into_iter().filter(|(k, v)| *k != key(target) && v.is_running()).collect();
        let settled = others.is_empty() && self.st.lock().unwrap().run_state == RunState::Running && self.is_service_running(target);
        if settled {
            return;
        }
        self.set_run_state(RunState::Starting, None);
        // everything that is not the target stops before the target starts
        for (_, svc) in &others {
            svc.stop().await;
        }
        let name = if target == BridgeMode::Wired { "wired" } else { "wireless" };
        let svc = match self.get_or_create(target) {
            Ok(s) => s,
            Err(e) => {
                self.log.error(format!("{name} start failed: {e}"));
                self.set_run_state(RunState::Error, Some(start_error(target)));
                return;
            }
        };
        match svc.start().await {
            Ok(()) => {
                self.set_run_state(RunState::Running, None);
                self.log.info(format!("{name} service running"));
            }
            Err(e) => {
                self.log.error(format!("{name} start failed: {e}"));
                svc.stop().await;
                self.set_run_state(RunState::Error, Some(start_error(target)));
            }
        }
    }

    fn get_or_create(&self, mode: BridgeMode) -> CbResult<Arc<dyn TransportService>> {
        if let Some(s) = self.services.lock().unwrap().get(&key(mode)) {
            return Ok(s.clone());
        }
        let svc = self.factory.create(mode, self.context())?;
        let me = self.me.clone();
        svc.set_session_handler(Some(Arc::new(move |m, e: &ClipEvent| {
            if let Some(c) = me.upgrade() {
                c.on_session_completed(m, e);
            }
        })));
        self.services.lock().unwrap().insert(key(mode), svc.clone());
        Ok(svc)
    }

    async fn dispose_service(&self, m: u8) {
        let svc = self.services.lock().unwrap().remove(&m);
        if let Some(s) = svc {
            s.set_session_handler(None);
            s.stop().await;
        }
    }

    fn on_session_completed(&self, mode: BridgeMode, e: &ClipEvent) {
        let confirmed_now = {
            let mut s = self.st.lock().unwrap();
            s.last_event = Some(e.clone());
            // a wireless session always carried the bearer token; a wired one only when pairing is required
            if !e.is_error && s.token.is_some() && !s.pairing_confirmed && (mode == BridgeMode::Wireless || s.require_pairing_on_wired) {
                s.pairing_confirmed = true;
                true
            } else {
                false
            }
        };
        crate::core::EventLog::write(&*self.log, e.clone());
        if confirmed_now && let Some(h) = self.on_pairing_confirmed.lock().unwrap().clone() {
            h(());
        }
        self.raise_state();
    }

    fn set_run_state(&self, r: RunState, error: Option<String>) {
        {
            let mut s = self.st.lock().unwrap();
            s.run_state = r;
            s.error = error;
        }
        self.raise_state();
    }

    fn raise_state(&self) {
        if let Some(h) = self.on_state.lock().unwrap().clone() {
            h(self.state());
        }
    }

    pub async fn dispose(&self) {
        {
            let mut s = self.st.lock().unwrap();
            if s.disposed {
                return;
            }
            s.disposed = true;
        }
        let _t = self.transition.lock().await;
        let all: Vec<u8> = self.services.lock().unwrap().keys().copied().collect();
        for m in all {
            self.dispose_service(m).await;
        }
        {
            let mut s = self.st.lock().unwrap();
            s.run_state = RunState::Stopped;
            s.error = None;
        }
        self.raise_state();
    }
}

fn start_error(_: BridgeMode) -> String {
    "The clipboard service did not start.".into()
}

pub fn resolve_bind_address(s: &AppSettings, interfaces: &[LanInterface]) -> IpAddr {
    match &s.lan_interface {
        Some(name) => interfaces.iter().find(|i| &i.name == name).map(|i| IpAddr::V4(i.address)).unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

pub struct AppTransportFactory {
    settings: Arc<dyn Fn() -> AppSettings + Send + Sync>,
    paths: AppPaths,
    log: Arc<AppEventLog>,
    clipboard: Mutex<Option<Arc<dyn ClipboardAdapter>>>,
    raw: Mutex<Vec<Arc<WindowsClipboardAdapter>>>,
    imaging_dir: Option<PathBuf>,
    tuning: Mutex<Tuning>,
}

// process-wide: libvips and glib cannot be initialised twice; a failed load is retried next run
static CONVERTER: Mutex<Option<Arc<CbPng>>> = Mutex::new(None);

fn converter(dir: &std::path::Path) -> Result<Arc<CbPng>, String> {
    let mut g = CONVERTER.lock().unwrap();
    if let Some(c) = g.as_ref() {
        return Ok(c.clone());
    }
    let c = Arc::new(CbPng::try_load(dir, -1)?);
    *g = Some(c.clone());
    Ok(c)
}

impl AppTransportFactory {
    pub fn new(settings: Arc<dyn Fn() -> AppSettings + Send + Sync>, paths: AppPaths, log: Arc<AppEventLog>, imaging_dir: Option<PathBuf>) -> Self {
        Self {
            settings,
            paths,
            log,
            clipboard: Mutex::new(None),
            raw: Mutex::new(Vec::new()),
            imaging_dir,
            tuning: Mutex::new(Tuning::default()),
        }
    }

    pub fn restore_options_for(&self, s: &AppSettings) -> RestoreOptions {
        RestoreOptions {
            safe_subset_only: !s.restore_all_formats,
            restore_history_flags: s.restore_history_flags,
            file_directory: Some(self.paths.files_dir()),
        }
    }

    fn clipboard(&self) -> CbResult<Arc<dyn ClipboardAdapter>> {
        if let Some(c) = self.clipboard.lock().unwrap().clone() {
            return Ok(c);
        }
        let s = (self.settings)();
        let log: Arc<dyn EventLog> = self.log.clone();
        let raw = Arc::new(WindowsClipboardAdapter::new(
            CaptureOptions { spill_directory: Some(self.paths.spill_dir()), ..Default::default() },
            self.restore_options_for(&s),
            Some(log.clone()),
        )?);
        self.raw.lock().unwrap().push(raw.clone());
        let (eager, pin) = {
            let t = self.tuning.lock().unwrap();
            (t.eager_limit.unwrap_or(crate::clip::adapter::EAGER_DEFAULT_LIMIT), t.pin_background != Some(false))
        };
        let cpus = if pin { crate::clip::placement::background() } else { Vec::new() };
        raw.set_eager_cpus(cpus.clone());
        raw.enable_eager(eager);
        let dir = self.imaging_dir.clone().unwrap_or_else(super::cbpng::default_directory);
        let c: Arc<dyn ClipboardAdapter> = match converter(&dir) {
            Ok(conv) => {
                self.log.info(format!("image converter ready ({})", conv.encoder()));
                Arc::new(ImageToPngClipboard::new(raw, conv, self.paths.spill_dir().join("png"), log).with_cpus(cpus))
            }
            Err(reason) => {
                self.log.error(format!("image converter unavailable, images from the phone keep their format: {reason}"));
                raw
            }
        };
        *self.clipboard.lock().unwrap() = Some(c.clone());
        Ok(c)
    }

    pub fn set_tuning(&self, t: Tuning) {
        *self.tuning.lock().unwrap() = t;
    }

    pub fn invalidate_clipboard(&self) {
        *self.clipboard.lock().unwrap() = None;
    }

    pub fn dispose(&self) {
        self.invalidate_clipboard();
        for a in self.raw.lock().unwrap().drain(..) {
            a.dispose();
        }
    }
}

impl TransportFactory for AppTransportFactory {
    // wired and wireless both ride the data link, which picks the cable, Wi-Fi or Bluetooth itself
    fn create(&self, _mode: BridgeMode, context: Arc<dyn BridgeContext>) -> CbResult<Arc<dyn TransportService>> {
        let clipboard = self.clipboard()?;
        let log: Arc<dyn EventLog> = self.log.clone();
        let settings = self.settings.clone();
        let traces = self.paths.traces_dir();
        let t = self.tuning.lock().unwrap().clone();
        let d = WiredOptions::default();
        let opt = WiredOptions {
            trace_directory: Some(Arc::new(move || settings().trace_sessions.then(|| traces.clone()))),
            hold: t.hold.unwrap_or(d.hold),
            latency: t.latency,
            ..d
        };
        Ok(Arc::new(WiredService::new(clipboard, context, Some(log), opt)))
    }
}

pub struct AppCore {
    store: SettingsStore,
    pub log: Arc<AppEventLog>,
    pub factory: Arc<AppTransportFactory>,
    pub controller: Arc<BridgeController>,
    settings: Arc<Mutex<AppSettings>>,
}

impl AppCore {
    pub fn new(paths: AppPaths, log: Arc<AppEventLog>, imaging_dir: Option<PathBuf>) -> Arc<Self> {
        let store = SettingsStore::new(paths.settings_file());
        let (mut s, recovered) = store.load();
        if recovered {
            log.error("settings file was unreadable, defaults restored");
        }
        log.set_level(s.log_level);
        let token = token::unprotect(s.protected_token.as_deref());
        if s.protected_token.is_some() && token.is_none() {
            log.error("stored pairing token could not be read and was cleared");
            s.protected_token = None;
            s.pairing_confirmed = false;
            if let Err(e) = store.save(&s) {
                log.error(format!("settings save failed: {:?}", e.kind()));
            }
        }
        let settings = Arc::new(Mutex::new(s.clone()));
        let sget = settings.clone();
        let factory = Arc::new(AppTransportFactory::new(Arc::new(move || sget.lock().unwrap().clone()), paths, log.clone(), imaging_dir));
        let controller = BridgeController::new(
            factory.clone(),
            log.clone(),
            s.mode,
            s.effective_pc_name(),
            token,
            s.require_pairing_on_wired,
            s.pairing_confirmed,
        );
        let core = Arc::new(Self { store, log, factory, controller, settings });
        let weak = Arc::downgrade(&core);
        *core.controller.on_pairing_confirmed.lock().unwrap() = Some(Arc::new(move |_| {
            if let Some(c) = weak.upgrade() {
                c.update(|s| s.pairing_confirmed = true);
            }
        }));
        core
    }

    pub fn settings(&self) -> AppSettings {
        self.settings.lock().unwrap().clone()
    }

    fn update(&self, f: impl FnOnce(&mut AppSettings)) {
        let next = {
            let mut s = self.settings.lock().unwrap();
            f(&mut s);
            s.clone()
        };
        if let Err(e) = self.store.save(&next) {
            self.log.error(format!("settings save failed: {:?}", e.kind()));
        }
    }

    pub async fn start(&self) {
        self.controller.start().await;
    }

    pub async fn set_mode(&self, mode: BridgeMode) {
        self.update(|s| s.mode = mode);
        self.log.info(if mode == BridgeMode::Wired { "mode set to wired" } else { "mode set to wireless" });
        self.controller.set_mode(mode).await;
    }

    pub fn ensure_token(&self) -> String {
        self.controller.token().unwrap_or_else(|| self.rotate_token())
    }

    pub fn rotate_token(&self) -> String {
        let t = token::generate();
        let p = token::protect(&t);
        self.update(|s| {
            s.protected_token = p;
            s.pairing_confirmed = false;
        });
        self.push_context();
        self.log.info("pairing token rotated");
        t
    }

    pub fn forget_device(&self) {
        self.update(|s| {
            s.protected_token = None;
            s.pairing_confirmed = false;
        });
        self.push_context();
        self.log.info("paired device forgotten");
    }

    pub fn pairing_host(&self) -> IpAddr {
        resolve_bind_address(&self.settings(), &lan_interfaces())
    }

    pub fn build_pairing_url(&self) -> PairingUrl {
        let token = self.ensure_token();
        let s = self.settings();
        PairingUrl { name: s.effective_pc_name(), host: self.pairing_host().to_string(), port: s.port_u16(), token }
    }

    pub async fn apply_settings(&self, next: AppSettings) {
        let next = next.normalized();
        let prev = self.settings();
        // the token and paired flag are owned by the pairing actions
        let next = AppSettings { protected_token: prev.protected_token.clone(), pairing_confirmed: prev.pairing_confirmed, ..next };
        self.update(|s| *s = next.clone());
        self.log.set_level(next.log_level);
        if prev.launch_at_login != next.launch_at_login {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("clipboard.exe"));
            if let Err(e) = launch_at_login::set(next.launch_at_login, &exe) {
                self.log.error(format!("launch at login update failed: {e}"));
            }
        }
        self.push_context();
        let clipboard_changed = prev.restore_all_formats != next.restore_all_formats || prev.restore_history_flags != next.restore_history_flags;
        if prev.mode != next.mode {
            self.controller.set_mode(next.mode).await;
        }
        if clipboard_changed {
            self.factory.invalidate_clipboard();
            self.log.info("settings changed, restarting transport");
            self.controller.rebuild().await;
        }
    }

    fn push_context(&self) {
        let s = self.settings();
        self.controller.update_context(s.effective_pc_name(), token::unprotect(s.protected_token.as_deref()), s.require_pairing_on_wired);
    }

    pub async fn dispose(&self) {
        self.controller.dispose().await;
        self.factory.dispose();
    }
}

pub const RETRY_DELAYS: [Duration; 5] =
    [Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20), Duration::from_secs(40), Duration::from_secs(60)];
