//! Top-level Windows run: single instance, COM, tokio, preflight, peripheral,
//! media, pairing, then the driver. Runs on a thread that `api` owns.

use crate::cli::Cli;
use crate::config::{self, Settings};
use crate::console;
use crate::driver_link::AncsApp;
use crate::error::{AppError, AppResult, ExitCode};
use crate::output::event::*;
use crate::output::{make_sink, Sink};
use crate::pairing_screen;
use crate::win::{self, pairing, peripheral::Peripheral, preflight, registry, util};
use bluetooth::ancs::driver::Driver;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tetherly_windows::StopToken;
use windows::core::HSTRING;

#[derive(Clone)]
pub struct PinSource {
    /// Prompt on stderr (the exe). Otherwise send a `pin` event and drop
    /// answers given before the code was shown.
    pub console_prompt: bool,
    /// true accepts, false rejects; a closed channel rejects.
    pub decisions: Arc<Mutex<Receiver<bool>>>,
}

/// COM is initialised on the calling thread and released before returning.
pub fn run(cli: Cli, pin: PinSource, stop: StopToken) -> AppResult<ExitCode> {
    // a second instance fights for the phone's subscriptions ("access denied")
    let _instance = if cli.unpair {
        None
    } else {
        match InstanceGuard::acquire() {
            Some(h) => Some(h),
            None => {
                console::err(
                    "ancs-bridge is already running. Close the other instance (Ctrl+C in its window) first.",
                );
                return Ok(ExitCode::AlreadyRunning);
            }
        }
    };

    // before any WinRT call; pins the process MTA
    util::init_mta()?;
    let _com = ComGuard;

    // multi-thread: blocking WinRT joins must not stall the stop and stream
    // tasks, and pairing needs `block_in_place`.
    // above-normal priority, no EcoQoS on every runtime thread; undone on exit
    let tune = !cli.no_thread_tuning;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .on_thread_start(move || {
            if tune {
                tuning::enter();
            }
        })
        .on_thread_stop(tuning::leave)
        .build()
        .map_err(|e| AppError::Other(format!("failed to build tokio runtime: {e}")))?;

    if tune {
        tuning::enter();
    }
    let result = runtime.block_on(async_main(cli, pin, stop));
    tuning::leave();
    // don't wait forever on a stuck blocking task
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

async fn async_main(cli: Cli, pin: PinSource, stop: StopToken) -> AppResult<ExitCode> {
    let file = config::load(&cli)?;
    let settings = Settings::resolve(&cli, &file);
    if let Some(log) = crate::log_control() {
        log.apply_level(settings.log_level());
    }
    let mut sink = make_sink(&settings);

    // before preflight, so it works even when preflight would fail
    if cli.unpair {
        return do_unpair(&mut *sink).await;
    }
    if stop.is_stopped() {
        sink.emit(&OutputEvent::Connection(ConnectionPhase::ShuttingDown));
        return Ok(ExitCode::Ok);
    }

    // through the sink so `--json` stdout stays pure NDJSON
    let checks = preflight::run(registry::check_toast_registration);
    for c in &checks {
        if c.passed {
            let msg = match &c.detail {
                Some(d) => format!("{} ({d})", c.name),
                None => c.name.clone(),
            };
            sink.emit(&OutputEvent::Connection(ConnectionPhase::PreflightPass(
                msg,
            )));
        } else {
            let msg = match &c.hint {
                Some(h) => format!("{}: {h}", c.name),
                None => c.name.clone(),
            };
            sink.emit(&OutputEvent::Connection(ConnectionPhase::PreflightFail(
                msg,
            )));
        }
    }
    if !preflight::all_passed(&checks) {
        return Ok(ExitCode::Preflight);
    }

    let peripheral = Peripheral::start()?;
    sink.emit(&OutputEvent::Connection(ConnectionPhase::PeripheralUp {
        advertised_name: peripheral.advertised_name().to_string(),
    }));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    {
        let tx = shutdown_tx.clone();
        stop.on_stop(move || {
            let _ = tx.send(true);
        });
    }

    // media starts before pairing; one icon cache serves toasts and the flyout
    let icons = crate::icons::IconCache::new(
        settings.icon_map_path.clone(),
        settings.fetch_icons,
        settings.icon_corner_percent,
    );
    icons.set_fetch_wait(Duration::from_millis(settings.icon_wait_ms as u64));
    let media = media_windows::media::MediaRuntime::start(
        &settings.media,
        shutdown_tx.clone(),
        icons.clone(),
    );
    console::ready("");

    let device_id = match pairing::find_bonded()? {
        Some(candidate) => candidate.id,
        None => match run_pairing(&mut *sink, shutdown_rx.clone(), pin, stop.clone()).await? {
            Some(id) => id,
            None => {
                if let Some(m) = media {
                    m.stop();
                }
                peripheral.stop();
                sink.emit(&OutputEvent::Connection(ConnectionPhase::ShuttingDown));
                return Ok(ExitCode::Ok);
            }
        },
    };

    let mut driver = Driver::new(
        AncsApp::new(
            settings.clone(),
            sink,
            media.as_ref().map(|m| m.hub()),
            icons,
        ),
        settings.media.conn_params,
        media.as_ref().map(|m| m.hub().link()),
    );
    let stream_result = driver.run(device_id, shutdown_rx.clone()).await;
    if let Some(m) = media {
        m.stop();
    }

    peripheral.stop();

    match stream_result {
        Ok(()) => Ok(ExitCode::Ok),
        Err(e) => Err(e),
    }
}

async fn do_unpair(sink: &mut dyn Sink) -> AppResult<ExitCode> {
    match pairing::unpair_all_bonded() {
        Ok(0) => {
            console::err(UNPAIR_NONE);
            Ok(ExitCode::Ok)
        }
        Ok(n) => {
            console::err(&unpair_removed(n));
            sink.emit(&OutputEvent::Pairing(PairingPhase::Unpaired));
            Ok(ExitCode::Ok)
        }
        Err(e) => Err(e),
    }
}

pub const UNPAIR_NONE: &str = "No bonded iPhone found; nothing to unpair.";

pub fn unpair_removed(n: usize) -> String {
    format!("Removed {n} Windows-side bond(s).")
}

/// The bonded device id, or `None` if shutdown fired first.
async fn run_pairing(
    sink: &mut dyn Sink,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    pin: PinSource,
    stop: StopToken,
) -> AppResult<Option<HSTRING>> {
    sink.emit(&OutputEvent::Pairing(PairingPhase::ShowingPairingHelp {
        advertised_name: win::ADVERTISED_NAME.to_string(),
    }));
    pairing_screen::print(win::ADVERTISED_NAME);

    // iOS drives ConfirmPinMatch once the user taps the device in Settings
    loop {
        if *shutdown.borrow() {
            return Ok(None);
        }

        // a bond made in Windows Settings must work too
        if let Some(c) = pairing::find_bonded()? {
            sink.emit(&OutputEvent::Pairing(PairingPhase::Completed));
            return Ok(Some(c.id));
        }

        let candidates = pairing::enumerate_ble_devices().unwrap_or_default();
        for cand in candidates.into_iter().filter(|c| !c.is_paired) {
            let id = cand.id.clone();
            tracing::debug!(name = %cand.name, "attempting pairing with candidate");
            // the callback runs on a WinRT thread; its events are emitted here afterwards
            let (evt_tx, evt_rx) = std::sync::mpsc::channel::<PairingPhase>();
            let confirm = make_confirm_callback(evt_tx, pin.clone(), stop.clone());
            // the confirm callback blocks on the decision channel
            let pair_id = id.clone();
            let outcome =
                tokio::task::block_in_place(|| pairing::pair_with_confirmation(&pair_id, confirm));
            while let Ok(phase) = evt_rx.try_recv() {
                sink.emit(&OutputEvent::Pairing(phase));
            }
            match outcome {
                Ok(pairing::PairOutcome::Paired) | Ok(pairing::PairOutcome::AlreadyPaired) => {
                    sink.emit(&OutputEvent::Pairing(PairingPhase::Completed));
                    return Ok(Some(id));
                }
                Ok(pairing::PairOutcome::Declined) => {
                    sink.emit(&OutputEvent::Pairing(PairingPhase::Declined));
                }
                Ok(pairing::PairOutcome::Failed(reason)) => {
                    sink.emit(&OutputEvent::Pairing(PairingPhase::Failed { reason }));
                }
                Err(e) => {
                    if pairing::is_security_error_msg(&e) {
                        sink.emit(&OutputEvent::Pairing(PairingPhase::SecurityError {
                            detail: format!("{e}"),
                        }));
                    }
                    tracing::debug!("pairing attempt error: {e}");
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() { return Ok(None); }
            }
        }
    }
}

fn make_confirm_callback(
    evt_tx: std::sync::mpsc::Sender<PairingPhase>,
    pin: PinSource,
    stop: StopToken,
) -> pairing::ConfirmFn {
    Box::new(move |code: &str| {
        let _ = evt_tx.send(PairingPhase::ConfirmRequested {
            pin: code.to_string(),
        });
        let accepted = confirm_pin(&pin, &stop, code);
        let _ = evt_tx.send(if accepted {
            PairingPhase::Confirmed
        } else {
            PairingPhase::Declined
        });
        accepted
    })
}

/// Blocks until a decision. Stop or a closed channel rejects.
pub fn confirm_pin(pin: &PinSource, stop: &StopToken, code: &str) -> bool {
    let Ok(rx) = pin.decisions.lock() else {
        return false;
    };
    if pin.console_prompt {
        console::err_text(&pairing_screen::render_pin_prompt(code));
    } else {
        // an answer queued before this code was shown is not about it
        while rx.try_recv().is_ok() {}
        console::event(
            "pin",
            &serde_json::json!({ "type": "pin", "pin": code }).to_string(),
        );
    }
    loop {
        if stop.is_stopped() {
            return false;
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(d) => return d,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// Per-thread priority and power throttling; the power plan is never touched.
mod tuning {
    use std::cell::RefCell;
    use tetherly_windows::thread::{self, HotGuard, HotThread, Mmcss};

    const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;

    thread_local! {
        static GUARD: RefCell<Option<HotGuard>> = const { RefCell::new(None) };
    }

    pub fn enter() {
        let cfg = HotThread {
            mmcss: Mmcss::None,
            critical: false,
            fallback_priority: Some(THREAD_PRIORITY_ABOVE_NORMAL),
            power_throttling_off: true,
            cpus: Vec::new(),
        };
        let g = thread::hot(&cfg);
        tracing::debug!("thread tuning: {}", g.report());
        let _ = GUARD.try_with(|s| *s.borrow_mut() = Some(g));
    }

    pub fn leave() {
        let _ = GUARD.try_with(|s| s.borrow_mut().take());
    }
}

/// Balances `util::init_mta` on this thread.
pub struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the successful CoInitializeEx in `run`.
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
}

pub struct InstanceGuard(windows::Win32::Foundation::HANDLE);

impl InstanceGuard {
    /// `None` when another run, in any process, holds it.
    pub fn acquire() -> Option<Self> {
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        // SAFETY: plain named-mutex creation; released in Drop.
        unsafe {
            let h = CreateMutexW(
                None,
                true,
                windows::core::w!(r"Local\AncsBridge.SingleInstance"),
            )
            .ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = windows::Win32::Foundation::CloseHandle(h);
                return None;
            }
            Some(InstanceGuard(h))
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        // SAFETY: our own handle, created owned by the thread that drops it.
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(self.0);
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}
