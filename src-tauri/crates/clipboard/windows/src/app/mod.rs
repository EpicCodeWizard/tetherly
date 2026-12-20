//! App shell: controller and the foreground run loop (settings and pairing are in clipboard-ios).

pub use image_utils::clipboard::{cbpng, photo};
pub mod controller;
pub mod dump;
pub mod image_to_png;
pub mod log;
pub mod platform;
pub use clipboard_ios::app::settings;
pub mod tuning;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use controller::{AppCore, RETRY_DELAYS, RunState};
use log::{AppEventLog, LogSink, RollingFileLog};
use settings::AppPaths;

use crate::core::BridgeMode;

pub fn paths_for(data_dir: Option<&Path>) -> AppPaths {
    let d = data_dir.map(Path::to_path_buf).or_else(|| std::env::var_os("TETHERLY_CLIPBOARD_DATA_DIR").map(PathBuf::from));
    match d {
        Some(d) => AppPaths { roaming_dir: d.join("roaming"), local_dir: d.join("local") },
        None => AppPaths::default_paths(),
    }
}

pub fn paths() -> AppPaths {
    paths_for(None)
}

pub fn open_core(sink: Option<LogSink>, imaging_dir: Option<PathBuf>, data_dir: Option<&Path>) -> Arc<AppCore> {
    let p = paths_for(data_dir);
    let log = Arc::new(AppEventLog::new(Some(RollingFileLog::new(p.log_dir(), "clipboard", 2 * 1024 * 1024, 14)), sink));
    AppCore::new(p, log, imaging_dir)
}

pub struct RunOptions {
    pub mode: Option<BridgeMode>,
    pub exit_after: Option<Duration>,
    pub imaging_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub tuning: controller::Tuning,
}

pub async fn run(o: RunOptions, ctx: tetherly_windows::Ctx) -> i32 {
    let sink_ctx = ctx.clone();
    let core = open_core(Some(Arc::new(move |l: &str| sink_ctx.err(l))), o.imaging_dir.clone(), o.data_dir.as_deref());
    core.log.info("starting");
    let latency_ctx = ctx.clone();
    core.factory.set_tuning(controller::Tuning {
        latency: Some(std::sync::Arc::new(move |json: String| latency_ctx.event("latency", &json))),
        ..o.tuning.clone()
    });
    // Windows may put a windowless background process in efficiency mode
    let _throttling = tuning::no_power_throttling();
    if let Some(m) = o.mode
        && core.settings().mode != m
    {
        core.set_mode(m).await;
    }
    core.start().await;
    let s = core.controller.state();
    let mode = s.mode.wire_name();
    match s.run_state {
        RunState::Running => ctx.ready(mode),
        _ => ctx.ready(&format!("{mode} error: {}", s.error.unwrap_or_default())),
    }

    let stop = tokio_util::sync::CancellationToken::new();

    // once a second: retries after an error
    let tick_task = {
        let core = core.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut retry_index = 0usize;
            let mut next_retry: Option<Instant> = None;
            loop {
                let st = core.controller.state();
                match st.run_state {
                    RunState::Error => {
                        if next_retry.is_none() {
                            next_retry = Some(Instant::now() + RETRY_DELAYS[retry_index.min(RETRY_DELAYS.len() - 1)]);
                            retry_index += 1;
                        }
                    }
                    RunState::Running => {
                        retry_index = 0;
                        next_retry = None;
                    }
                    _ => {}
                }
                if next_retry.is_some_and(|t| Instant::now() >= t) {
                    next_retry = None;
                    core.log.info("restarting the transport after an error");
                    core.controller.retry().await;
                }
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        })
    };

    let failed = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        ctx.stop.on_stop(move || stop.cancel());
    }
    let watchdog = {
        let core = core.clone();
        let stop = stop.clone();
        let failed = failed.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                if core.controller.transport_failed() {
                    core.log.error("a transport task ended unexpectedly");
                    failed.store(true, Ordering::SeqCst);
                    stop.cancel();
                    return;
                }
            }
        })
    };
    match o.exit_after {
        Some(d) => {
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = tokio::time::sleep(d) => {}
            }
        }
        None => stop.cancelled().await,
    }

    core.log.info("shutting down");
    stop.cancel();
    let mut code = 0;
    for t in [tick_task, watchdog] {
        if t.await.is_err() {
            code = 1;
        }
    }
    if failed.load(Ordering::SeqCst) {
        code = 1;
    }
    if tokio::time::timeout(Duration::from_secs(5), core.controller.dispose()).await.is_err() {
        core.log.error("services did not stop within 5 s");
    }
    core.factory.dispose();
    core.log.info("stopped");
    ctx.out("stopped");
    code
}
