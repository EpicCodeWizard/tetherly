#[cfg(not(windows))]
compile_error!("Tetherly targets Windows only");

pub mod compat;
pub mod feature;
pub mod features;
pub mod host;
pub mod host_settings;
pub mod instance;
pub mod latency;
pub mod connectivity;
pub mod datalinkcmds;
pub mod featuregate;
pub mod linkprobe_tool;
pub mod linkprofiles;
pub mod sideloadcmds;
pub mod setup_batch;
pub mod pipe;
pub mod tuning;
pub mod win;

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{
    AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder, WindowEvent,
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

/// Runs `--tool <feature> <args>` and returns its exit code; None when the app should start.
/// No console: the lines go to `--tool-log`, or to inherited std handles (the child mount's pipe).
pub fn tool_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let at = args.iter().position(|a| a == TOOL_ARG)?;
    win::install_crash_handler();
    linkprobe::ensure_crypto();
    win::pin_com_mta();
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
        return Ok("Already up to date.".into());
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
        Ok(())
    })
    .await?;
    tuning::release_gpu_warm();
    SHUTDOWN_DONE.store(true, Ordering::SeqCst);
    update.install(bytes).map_err(|e| e.to_string())?;
    Ok(format!("Installing {version}."))
}

#[tauri::command]
async fn save_background_list(host: State<'_, Host>) -> Result<String, String> {
    let host = host.inner().clone();
    blocking(move || {
        let rows: Vec<String> = host
            .rows()
            .into_iter()
            .filter(|r| r.status.state == host::State::Running)
            .map(|r| r.id)
            .collect();
        let path = instance::background_list_path();
        instance::save_background_list(&path, &rows)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(if rows.is_empty() {
            format!("Nothing runs: saved an empty list to {}", path.display())
        } else {
            format!("Saved {} to {}", rows.join(", "), path.display())
        })
    })
    .await
}

/// Called by the page after its first render; the window starts hidden so no blank frame shows.
#[tauri::command]
fn ui_ready(window: tauri::WebviewWindow) {
    show_main(&window);
}

fn show_main(window: &tauri::WebviewWindow) {
    if !window.is_visible().unwrap_or(false) {
        let _ = window.show();
    }
    let _ = window.unminimize();
    let _ = window.set_focus();
}

/// Must run on the main thread.
fn create_or_show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        show_main(&w);
        return;
    }
    let built = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
        .title("Tetherly")
        .inner_size(720.0, 820.0)
        .visible(false)
        .build();
    match built {
        Ok(window) => {
            // in case the page never loads and calls `ui_ready`
            let _ = std::thread::Builder::new()
                .name("show-fallback".into())
                .spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    show_main(&window);
                });
        }
        Err(e) => eprintln!("cannot create the window: {e}"),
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
            app.state::<Host>().stop_all();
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = parse_app_flags(&args);
    // one instance per session: a later launch hands its request over and exits
    let signals = match instance::claim() {
        instance::Claim::Primary(s) => s,
        instance::Claim::Secondary => {
            let r = if flags.quit {
                instance::signal_quit()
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
    win::set_dpi_awareness();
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
            let handle = app.handle().clone();
            let sink = Arc::new(move |ev: Event| {
                let _ = match ev {
                    Event::State { id, state } => {
                        handle.emit("feature-state", StatePayload { id, state })
                    }
                    other => {
                        let mut items = Vec::new();
                        batch_items(other, &mut items);
                        if items.is_empty() {
                            return;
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
            connectivity::start(app.handle());
            if !background {
                create_or_show_main(app.handle());
            }
            // one UAC prompt for whatever setup still needs admin; also starts the saved rows
            setup_batch::spawn_startup(app.handle().clone(), host.clone(), start_rows);
            let handle = app.handle().clone();
            instance::spawn_listener(signals, move |req| {
                let h = handle.clone();
                match req {
                    instance::Request::Show => {
                        let h2 = h.clone();
                        let _ = h.run_on_main_thread(move || create_or_show_main(&h2));
                    }
                    instance::Request::Quit => begin_shutdown(&h),
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event
                && !BACKGROUND.load(Ordering::SeqCst)
                && !SHUTDOWN_DONE.load(Ordering::SeqCst)
                && !window.state::<Host>().live().is_empty()
            {
                api.prevent_close();
                begin_shutdown(window.app_handle());
            }
        })
        .invoke_handler(tauri::generate_handler![
            list_features,
            start_feature,
            stop_feature,
            run_action,
            feature_settings,
            set_feature_setting,
            ui_ready,
            save_background_list,
            update_check,
            update_install,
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
            featuregate::feature_gates,
            features::contacts::contacts_list,
            features::contacts::contacts_get,
            features::contacts::contacts_photo,
            features::photos::photos_albums,
            features::photos::photos_list,
            features::photos::photos_thumb,
            features::photos::photos_download,
            features::photos::photos_upload,
            features::photos::photos_cancel,
            features::phone_audio::phone_audio_settings,
            features::phone_audio::phone_audio_set,
            features::remote_control::remote_control_wired_check,
            features::remote_control::remote_control_wired_mount_ddi,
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
            sideloadcmds::sideload_developer_mode_status,
            sideloadcmds::sideload_install_app,
            sideloadcmds::sideload_refresh_app,
            sideloadcmds::sideload_refresh_status,
            sideloadcmds::sideload_refresh_due,
            sideloadcmds::sideload_uninstall_app,
            sideloadcmds::sideload_cancel
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // background mode: the last window closing frees only the window and WebView2
            RunEvent::ExitRequested {
                code: None, api, ..
            } if BACKGROUND.load(Ordering::SeqCst) && !SHUTTING_DOWN.load(Ordering::SeqCst) => {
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
                app.state::<Host>().stop_all();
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
