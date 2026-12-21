#[cfg(not(windows))]
compile_error!("Tetherly targets Windows only");

pub mod assistive;
pub mod avsettings;
pub mod btpair;
pub mod btsession;
pub mod compat;
pub mod feature;
pub mod features;
pub mod host;
pub mod host_settings;
pub mod instance;
pub mod latency;
pub mod connectivity;
pub mod datalinkcmds;
pub mod elevhelper;
pub mod featuregate;
pub mod linkprobe_tool;
pub mod linkprofiles;
pub mod sideloadcmds;
pub mod setup_batch;
pub mod pipe;
pub mod tuning;
pub mod telurl;
pub mod tray;
#[cfg(windows)]
pub mod traymenu_win;
pub mod phonelink;
pub mod uiwin;
pub mod mirrorwin;
pub mod phonewin;
pub mod pairflow;
pub mod speakerpolicy;
pub mod win;
pub mod wired;

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{
    AppHandle, Emitter, Manager, RunEvent, State, WindowEvent,
};

use crate::host::{ActionResult, Event, Host, Options, Row, Status};

/// `--tool <feature> <args>`: an elevated setup step, or the files tester's child mount.
pub const TOOL_ARG: &str = "--tool";
/// `--tool-log <file>` before `--tool`: where the step writes its lines (the elevated steps).
pub const TOOL_LOG_ARG: &str = "--tool-log";

/// A tool step's lines, for the window that started it elevated.
struct FileHost(Mutex<Option<File>>);

impl FileHost {
    fn line(&self, text: &str) {
        let mut f = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = f.as_mut() {
            let _ = writeln!(f, "{text}");
        }
    }
}

impl tetherly_windows::Host for FileHost {
    fn log(&self, _stream: tetherly_windows::Stream, line: &str) {
        self.line(line);
    }

    fn ready(&self, _detail: &str) {}
}

/// From `main` before any thread starts: no inherited flag may force WebView2 onto the CPU.
pub fn sanitize_webview_env() {
    uiwin::sanitize_webview_env();
}

/// Runs `--tool <feature> <args>` and returns its exit code; None when the app should start.
/// No console: the lines go to `--tool-log`, or to inherited std handles (the child mount's pipe).
pub fn tool_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let at = args.iter().position(|a| a == TOOL_ARG)?;
    // the session's elevated helper: nothing else set up in this process (see `elevhelper`)
    if at == 0 && args.get(1).map(String::as_str) == Some(elevhelper::VERB) {
        return Some(elevhelper::server::run(&args[2..]));
    }
    win::install_crash_handler();
    linkprobe::ensure_crypto();
    win::pin_com_mta();
    // phone calls setup changes only the paired iPhone's devices, never AirPods or another phone
    #[cfg(windows)]
    phone_windows::sink::set_phone_addresses(|| uiwin::known_phone().classic);
    let log = args[..at]
        .windows(2)
        .find(|w| w[0] == TOOL_LOG_ARG)
        .map(|w| PathBuf::from(&w[1]));
    let host: Arc<dyn tetherly_windows::Host> = match log {
        Some(p) => Arc::new(FileHost(Mutex::new(File::create(p).ok()))),
        None => Arc::new(tetherly_windows::StdioHost),
    };
    let Some((id, rest)) = args[at + 1..].split_first() else {
        return Some(2);
    };
    // developer and CI verbs of the sideload crate (make-ipa, stamp, hash, check)
    if id == "sideload" {
        return Some(sideload::tool::run(rest));
    }
    // developer tool of the link probe (create-profile, list-profiles, firewall-setup, firewall-remove)
    if id == "linkprobe" {
        return Some(linkprobe_tool::run(rest));
    }
    // the installers' uninstall: every feature's drivers, devices and rules go
    if id == setup_batch::UNINSTALL_VERB {
        return Some(setup_batch::run_uninstall(host));
    }
    // every one-time admin step under one prompt (startup and the Set up buttons)
    if id == setup_batch::VERB {
        return Some(setup_batch::run_tool(rest, host));
    }
    let Some(feature) = features::registry().into_iter().find(|f| f.spec().id == id) else {
        return Some(2);
    };
    // the data link here is the running app's (over its pipe), else this process's own
    datalink::share::child();
    let (ctx, _ctl) = tetherly_windows::Ctx::new(host.clone());
    let code = feature.tool(rest, ctx);
    if code.is_none() {
        host.log(
            tetherly_windows::Stream::Err,
            &format!("{id} has no such step: {}", rest.join(" ")),
        );
    }
    Some(code.unwrap_or(2))
}

#[derive(Clone, Serialize)]
struct StatePayload {
    id: String,
    #[serde(flatten)]
    state: host::State,
}

/// What the window takes from a batch: feature events (a pairing code). Logs stay in the host.
#[derive(Clone, Serialize)]
struct BatchItem {
    id: String,
    kind: String,
    json: String,
}

fn batch_items(ev: Event, out: &mut Vec<BatchItem>) {
    match ev {
        Event::Feature { id, kind, json } => out.push(BatchItem { id, kind, json }),
        Event::Batch(v) => v.into_iter().for_each(|e| batch_items(e, out)),
        Event::Log { .. } | Event::Dropped { .. } | Event::State { .. } => {}
    }
}

#[tauri::command]
fn list_features(host: State<'_, Host>) -> Vec<Row> {
    host.rows()
}

/// Anything that can wait on a feature runs here, never on the WebView2 thread.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn start_feature(host: State<'_, Host>, id: String) -> Result<Status, String> {
    let host = host.inner().clone();
    blocking(move || host.start(&id)).await
}

#[tauri::command]
async fn stop_feature(host: State<'_, Host>, id: String) -> Result<Status, String> {
    let host = host.inner().clone();
    blocking(move || host.stop(&id)).await
}

#[tauri::command]
async fn run_action(
    host: State<'_, Host>,
    id: String,
    action: String,
    input: Option<String>,
) -> Result<ActionResult, String> {
    let host = host.inner().clone();
    blocking(move || host.run_action(&id, &action, input.as_deref())).await
}

#[tauri::command]
async fn feature_settings(host: State<'_, Host>, id: String) -> Result<Vec<feature::SettingField>, String> {
    let host = host.inner().clone();
    blocking(move || {
        if id == host_settings::ID {
            return Ok(host_settings::form(&host_settings::load()));
        }
        Ok(host.feature(&id).ok_or_else(|| format!("unknown feature: {id}"))?.settings())
    })
    .await
}

#[tauri::command]
async fn set_feature_setting(
    host: State<'_, Host>,
    id: String,
    key: String,
    value: String,
) -> Result<Vec<feature::SettingField>, String> {
    let host = host.inner().clone();
    blocking(move || {
        if id == host_settings::ID {
            return host_settings::set(&key, &value);
        }
        host.feature(&id)
            .ok_or_else(|| format!("unknown feature: {id}"))?
            .set_setting(&key, &value)
    })
    .await
}

#[derive(Clone, Serialize)]
struct UpdateInfo {
    current: String,
    available: Option<String>,
    notes: Option<String>,
}

/// Asks `plugins.updater.endpoints` (tauri.conf.json) for a newer signed build. Downloads nothing.
#[tauri::command]
async fn update_check(app: AppHandle) -> Result<UpdateInfo, String> {
    use tauri_plugin_updater::UpdaterExt;
    let current = app.package_info().version.to_string();
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?;
    Ok(UpdateInfo {
        current,
        available: update.as_ref().map(|u| u.version.clone()),
        notes: update.and_then(|u| u.body.clone()),
    })
}

/// Stops every feature and runs the signed installer, which replaces the app; this process exits.
#[tauri::command]
async fn update_install(app: AppHandle, host: State<'_, Host>) -> Result<String, String> {
    use tauri_plugin_updater::UpdaterExt;
    let Some(update) = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(i18n::t("settings.update.upToDate").into());
    };
    let version = update.version.clone();
    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    // features must be down before the installer swaps the exe and the DLLs they use
    let host = host.inner().clone();
    blocking(move || {
        host.stop_all();
        wired::on_exit(&host);
        Ok(())
    })
    .await?;
    tuning::release_gpu_warm();
    SHUTDOWN_DONE.store(true, Ordering::SeqCst);
    update.install(bytes).map_err(|e| e.to_string())?;
    Ok(i18n::tf("settings.update.installing", &[("version", &version)]))
}

#[tauri::command]
async fn save_background_list(host: State<'_, Host>) -> Result<String, String> {
    let host = host.inner().clone();
    blocking(move || {
        let rows: Vec<String> = host
            .rows()
            .into_iter()
            .filter(|r| r.status.state == host::State::Running)
            // the cards own their rows
            .filter(|r| !uiwin::card_row(&r.id))
            .map(|r| r.id)
            .collect();
        let path = instance::background_list_path();
        instance::save_background_list(&path, &rows)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(if rows.is_empty() {
            i18n::tf("settings.background.savedEmpty", &[("path", &path.display())])
        } else {
            i18n::tf("settings.background.saved", &[("rows", &rows.join(", ")), ("path", &path.display())])
        })
    })
    .await
}

/// What the startup admin step left undone (`setup_batch::AdminState`).
#[tauri::command]
fn admin_status() -> setup_batch::AdminState {
    setup_batch::admin_status()
}

/// Retry and Retry admin: the batch again for what is missing (one UAC prompt).
#[tauri::command]
async fn admin_retry(app: AppHandle, host: State<'_, Host>) -> Result<setup_batch::AdminState, String> {
    let host = host.inner().clone();
    blocking(move || Ok(setup_batch::admin_retry(&app, &host))).await
}

/// Continue anyway: closes the modal.
#[tauri::command]
fn admin_dismiss(app: AppHandle) -> setup_batch::AdminState {
    setup_batch::admin_dismiss(&app)
}

/// Called by the page after its first render; the window starts hidden so no blank frame shows.
#[tauri::command]
fn ui_ready(window: tauri::WebviewWindow) {
    if !show_main(&window) {
        // prebuilt and hidden (Phone) or held (main): nothing to paint until it shows, and the
        // Phone page stays frozen until then
        if window.label() == uiwin::PHONE {
            uiwin::hide_rendering(&window);
        } else {
            uiwin::set_rendering(&window, false);
        }
    }
    if window.label() == uiwin::MAIN {
        let app = window.app_handle().clone();
        // after the main window's own start, off its critical path
        let _ = std::thread::Builder::new().name("phone-prewarm".into()).spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            uiwin::prewarm_phone(&app);
        });
    }
}

/// False when the window stays hidden for now.
fn show_main(window: &tauri::WebviewWindow) -> bool {
    // the main window waits for the startup admin prompt
    if !uiwin::may_show(window.label()) {
        return false;
    }
    uiwin::set_rendering(window, true);
    if !window.is_visible().unwrap_or(false) {
        let _ = window.show();
    }
    let _ = window.unminimize();
    let _ = window.set_focus();
    true
}

/// Opens or brings up the main window from any thread (the tray).
pub fn open_main(app: &AppHandle) {
    let h = app.clone();
    let _ = app.run_on_main_thread(move || create_or_show_main(&h));
}

/// Close in the tray menu: stops every feature, then exits.
pub fn quit(app: &AppHandle) {
    begin_shutdown(app);
}

/// Must run on the main thread.
fn create_or_show_main(app: &AppHandle) {
    if let Err(e) = uiwin::open_on_main(app, uiwin::MAIN) {
        eprintln!("cannot create the window: {e}");
    }
}

/// Every feature was stopped for the exit; exit requests now go through.
static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
/// `--background`: closing the window keeps the app and its features running.
static BACKGROUND: AtomicBool = AtomicBool::new(false);

/// Stops all features on a worker thread, then exits; the window stays until then.
fn begin_shutdown(app: &AppHandle) {
    if SHUTTING_DOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("shutdown".into())
        .spawn(move || {
            datalinkcmds::shutdown();
            bluetooth::authguard::stop();
            app.state::<Host>().stop_all();
            // a wired screen mirror gives the phone back to Apple's driver while the helper runs
            wired::on_exit(app.state::<Host>().inner());
            tuning::release_gpu_warm();
            SHUTDOWN_DONE.store(true, Ordering::SeqCst);
            app.exit(0);
        });
}

#[derive(Debug, Default, PartialEq)]
pub struct AppFlags {
    /// `--background` (sign-in start): no window and no WebView2 until a second launch; starts
    /// the saved rows.
    pub background: bool,
    /// `--show`, `--quit`: sent to the running instance by a second launch.
    pub show: bool,
    pub quit: bool,
}

/// Anything else (tauri or WebView2 flags, a file Windows passed) is ignored.
pub fn parse_app_flags(args: &[String]) -> AppFlags {
    let mut f = AppFlags::default();
    for a in args {
        match a.as_str() {
            "--background" => f.background = true,
            "--show" => f.show = true,
            "--quit" => f.quit = true,
            _ => {}
        }
    }
    f
}

pub fn run() {
    // ring and aws-lc-rs are both linked: pick one before any TLS or QUIC use
    linkprobe::ensure_crypto();
    #[cfg(windows)]
    phone_windows::sink::set_phone_addresses(|| uiwin::known_phone().classic);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = parse_app_flags(&args);
    // one instance per session: a later launch hands its request over and exits
    let signals = match instance::claim() {
        instance::Claim::Primary(s) => s,
        instance::Claim::Secondary => {
            let r = if flags.quit {
                instance::signal_quit()
            } else if let Some(n) = telurl::from_args(&args) {
                telurl::write_request(&n) && instance::signal_dial()
            } else {
                instance::signal_show()
            };
            std::process::exit(if r { 0 } else { 1 });
        }
    };
    if flags.show || flags.quit {
        std::process::exit(1);
    }
    BACKGROUND.store(flags.background, Ordering::SeqCst);
    // admin steps go to the session's elevated helper (one prompt), else prompt per step
    tetherly_windows::elevate::set_broker(elevhelper::client::broker);
    win::set_dpi_awareness();
    // Tetherly's own app identity for its windows: without one, Windows matches the running exe to
    // a Start-menu shortcut that points at it, and the only ones are the iPhone media shortcuts
    // (Music, Spotify), so the taskbar showed the Music icon. Same id as the notifications.
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&windows::core::HSTRING::from(
            notifications_windows::AUMID,
        ));
    }
    win::install_crash_handler();
    win::pin_com_mta();
    // built here first so every thread sees the same plan
    let _ = tetherly_windows::cpu::plan();
    // before the warm start: it opens the device the preference picks
    host_settings::apply();
    tuning::spawn_warm_start();
    tuning::spawn_webview_placer();
    compat::spawn_report(
        features::registry()
            .iter()
            .flat_map(|f| {
                let s = f.spec();
                s.rows().into_iter().map(move |v| (s.id.to_string(), v.id.to_string(), v.label.to_string()))
            })
            .collect(),
    );
    let opts = Options {
        elevate: true,
        latency_log: Some(latency::default_log_path()),
        ..Options::default()
    };
    let background = flags.background;
    let start_rows = if background {
        instance::load_background_list(&instance::background_list_path())
            .into_iter()
            .filter(|r| !uiwin::card_row(r))
            .collect()
    } else {
        Vec::new()
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        // "Start at sign-in": off until the user turns it on; runs this exe with --background
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .setup(move |app| {
            tray::setup(app.handle());
            let handle = app.handle().clone();
            let sink = Arc::new(move |ev: Event| {
                mirrorwin::observe(&ev);
                pairflow::observe(&ev);
                btsession::observe(&ev);
                assistive::observe(&ev);
                let _ = match ev {
                    Event::State { id, state } => {
                        uiwin::on_state(&handle, &id, &state);
                        if let Some(h) = handle.try_state::<Host>() {
                            wired::on_state(h.inner(), &id, &state);
                        }
                        handle.emit("feature-state", StatePayload { id, state })
                    }
                    other => {
                        let mut items = Vec::new();
                        batch_items(other, &mut items);
                        if items.is_empty() {
                            return;
                        }
                        for i in items.iter().filter(|i| i.id == "device-status" && i.kind == "status") {
                            uiwin::on_status(&handle, &i.json);
                        }
                        phonewin::on_batch(&handle, &items);
                        // a notification's body was clicked on the PC
                        for i in items.iter().filter(|i| i.kind == "open") {
                            let h = handle.clone();
                            let phone = i.json.contains("\"phone\"");
                            let _ = std::thread::Builder::new().name("notif-open".into()).spawn(move || {
                                let r = if phone { uiwin::open(&h, uiwin::PHONE) } else { mirrorwin::open_remote(&h) };
                                if let Err(e) = r {
                                    eprintln!("notification open: {e}");
                                }
                            });
                        }
                        handle.emit("feature-batch", items)
                    }
                };
            });
            let host = Host::new(features::registry(), opts, sink);
            app.manage(host.clone());
            datalinkcmds::start(app.handle());
            featuregate::start(app.handle());
            features::contacts::start(app.handle());
            features::photos::start(app.handle());
            phonewin::start(app.handle());
            uiwin::watch_live_name(app.handle());
            pairflow::start(app.handle());
            assistive::start(app.handle());
            // the Bluetooth request: on its own while the Bluetooth link is down
            btpair::start(app.handle());
            connectivity::start(app.handle());
            // the phone's classic authentication requests are answered by Tetherly, not Windows
            bluetooth::authguard::set_target(uiwin::phone_bt_address);
            bluetooth::authguard::set_le_bond_check(pairflow::phone_le_bond);
            bluetooth::authguard::set_on_accepted(|| bluetooth::retry::kick(bluetooth::retry::Source::Event, "classic pairing accepted"));
            let _ = std::thread::Builder::new().name("bt-auth-guard".into()).spawn(bluetooth::authguard::start);
            // this PC's Bluetooth radio: switched on now and whenever it goes off (rate limited);
            // after connectivity::start so its log reaches connectivity.log
            #[cfg(windows)]
            bluetooth::adapter::start_keeper();
            // the phone's driver: Apple's by default, libusb0 only for wired screen mirroring (or
            // the own driver chosen for this PC)
            wired::start(app.handle(), &host);
            // the window is created now (its page loads) but shows once the admin step is over
            uiwin::hold_main(app.handle());
            if !background {
                create_or_show_main(app.handle());
            }
            // one UAC prompt for whatever setup still needs admin; also starts the saved rows
            setup_batch::spawn_startup(app.handle().clone(), host.clone(), start_rows);
            // the cards that are on (all by default) start in the background, then follow the gates
            uiwin::spawn_apply(&host);
            // tel: and callto: links open the Phone window with the number on the keypad
            telurl::spawn_register();
            phonelink::start(app.handle());
            if let Some(n) = telurl::from_args(&std::env::args().skip(1).collect::<Vec<_>>()) {
                telurl::deliver(app.handle(), n);
            }
            let handle = app.handle().clone();
            instance::spawn_listener(signals, move |req| {
                let h = handle.clone();
                match req {
                    instance::Request::Show => {
                        let h2 = h.clone();
                        let _ = h.run_on_main_thread(move || create_or_show_main(&h2));
                    }
                    instance::Request::Quit => begin_shutdown(&h),
                    instance::Request::Dial => telurl::on_signal(&h),
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::Destroyed = event {
                uiwin::destroyed(window.app_handle(), window.label());
            }
            if let WindowEvent::Resized(_) = event {
                uiwin::resized(window.app_handle(), window.label());
            }
            if let WindowEvent::ThemeChanged(theme) = event {
                uiwin::theme_changed(window.app_handle(), window.label(), *theme);
            }
            if let WindowEvent::CloseRequested { api, .. } = event
                && !SHUTTING_DOWN.load(Ordering::SeqCst)
                && uiwin::hide_phone_on_close(window.app_handle(), window.label())
            {
                api.prevent_close();
                return;
            }
            // closing the main window keeps Tetherly in the tray: the window and its WebView2 go,
            // the features keep running (Close in the tray menu exits)
        })
        .invoke_handler(tauri::generate_handler![
            list_features,
            start_feature,
            stop_feature,
            run_action,
            feature_settings,
            set_feature_setting,
            ui_ready,
            admin_status,
            admin_retry,
            admin_dismiss,
            save_background_list,
            update_check,
            update_install,
            uiwin::window_open,
            uiwin::window_system_menu,
            telurl::phone_take_prefill,
            phonelink::phonelink_status,
            phonelink::phonelink_open_settings,
            win::open_apple_id_page,
            uiwin::window_close,
            uiwin::windows_open,
            uiwin::cards_get,
            uiwin::cards_set,
            avsettings::av_settings_get,
            avsettings::av_settings_set,
            avsettings::av_phone_settings,
            avsettings::av_hw_retry,
            uiwin::phone_identity,
            linkprofiles::network_current,
            linkprofiles::profiles_list,
            linkprofiles::profile_for_current_network,
            linkprofiles::profile_rename,
            linkprofiles::profile_delete,
            linkprofiles::profile_set_active,
            linkprofiles::profile_create,
            linkprofiles::linkprobe_list_methods,
            connectivity::connectivity_state,
            connectivity::connectivity_check,
            connectivity::connectivity_dismiss,
            connectivity::connectivity_run_standard,
            datalinkcmds::datalink_connect,
            datalinkcmds::datalink_status,
            datalinkcmds::datalink_probe,
            featuregate::feature_gates,
            features::contacts::contacts_list,
            features::contacts::contacts_get,
            features::contacts::contacts_photo,
            phonewin::phone_start,
            phonewin::phone_call_state,
            phonewin::phone_favorites,
            phonewin::phone_recents,
            phonewin::phone_refresh,
            phonewin::phone_lookup,
            pairflow::pair_status,
            pairflow::pair_qr,
            pairflow::pair_start,
            pairflow::pair_cancel,
            pairflow::pair_skip,
            pairflow::pair_wired,
            pairflow::pair_bluetooth_now,
            pairflow::pair_repair_go,
            pairflow::pair_grants,
            pairflow::pair_remove_iphone,
            pairflow::pair_app_status,
            pairflow::pair_app_done,
            assistive::assistive_state,
            assistive::assistive_prompt,
            features::photos::photos_albums,
            features::photos::photos_list,
            features::photos::photos_thumb,
            features::photos::photos_page_thumb,
            features::photos::photos_page_prefetch,
            features::photos::photos_page_leave,
            features::photos::photos_download,
            features::photos::photos_upload,
            features::photos::photos_cancel,
            features::photos::photos_info,
            features::photos::photos_favorite,
            features::photos::photos_create_album,
            features::photos::photos_open,
            features::photos::photos_file,
            features::photos::photos_pick,
            features::photos::photos_reveal,
            features::phone_audio::phone_audio_settings,
            features::phone_audio::phone_audio_set,
            linkprofiles::reconnect,
            linkprofiles::profile_cancel,
            linkprofiles::transport_default,
            linkprofiles::transport_set_default,
            linkprofiles::profile_set_transport,
            sideloadcmds::sideload_account_sign_in,
            sideloadcmds::sideload_two_factor_answer,
            sideloadcmds::sideload_account_list,
            sideloadcmds::sideload_account_sign_out,
            sideloadcmds::sideload_anisette_check,
            sideloadcmds::sideload_devices_list,
            sideloadcmds::sideload_devices_watch,
            sideloadcmds::sideload_developer_mode_status,
            sideloadcmds::sideload_install_app,
            sideloadcmds::sideload_refresh_app,
            sideloadcmds::sideload_refresh_status,
            sideloadcmds::sideload_refresh_due,
            sideloadcmds::sideload_uninstall_app,
            sideloadcmds::sideload_cancel,
            wired::usb_driver_status,
            wired::usb_driver_launch_app,
            wired::usb_driver_install_app,
            wired::usb_driver_continue,
            wired::usb_driver_use_apple
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // the last window closing frees only the window and WebView2: Tetherly stays in the tray
            RunEvent::ExitRequested {
                code: None, api, ..
            } if !SHUTTING_DOWN.load(Ordering::SeqCst) => {
                api.prevent_exit();
            }
            RunEvent::ExitRequested { api, .. }
                if !SHUTDOWN_DONE.load(Ordering::SeqCst)
                    && !app.state::<Host>().live().is_empty() =>
            {
                api.prevent_exit();
                begin_shutdown(app);
            }
            // last resort when the exit did not come through the window
            RunEvent::Exit if !SHUTDOWN_DONE.load(Ordering::SeqCst) => {
                bluetooth::authguard::stop();
                app.state::<Host>().stop_all();
                wired::on_exit(app.state::<Host>().inner());
                tuning::release_gpu_warm();
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn app_flags() {
        assert_eq!(parse_app_flags(&[]), AppFlags::default());
        let f = parse_app_flags(&a(&["--background", "--run", "camera"]));
        assert_eq!(
            f,
            AppFlags {
                background: true,
                ..AppFlags::default()
            },
            "the console modes are gone: anything else is ignored"
        );
        assert!(parse_app_flags(&a(&["--show"])).show);
        assert!(parse_app_flags(&a(&["--quit"])).quit);
    }

    #[test]
    fn batches_carry_feature_events_only() {
        let mut out = Vec::new();
        batch_items(
            Event::Batch(vec![
                Event::Log {
                    id: "a".into(),
                    stream: host::Stream::Stdout,
                    line: "x".into(),
                },
                Event::Batch(vec![Event::Feature {
                    id: "a".into(),
                    kind: "pin".into(),
                    json: "{}".into(),
                }]),
                Event::Dropped { total: 3 },
            ]),
            &mut out,
        );
        let j = serde_json::to_string(&out).unwrap();
        assert_eq!(j, r#"[{"id":"a","kind":"pin","json":"{}"}]"#);
    }
}
