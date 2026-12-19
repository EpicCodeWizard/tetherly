//! BLE peripheral (WinRT): adapter check, GATT HID server, bonded targets. windows-rs only offers
//! blocking `.join()`, so WinRT work runs on dedicated MTA threads ([`crate::com`]).

pub mod gatt;
pub mod link;
pub mod targets;

use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::Instant;

use tokio::sync::mpsc::UnboundedSender;
pub use crate::adapter::AdapterInfo;
pub use gatt::GattServer;
pub use targets::Target;

use tetherly_windows::thread::HotGuard;

use crate::hid::error::{BleHidError, Result};
use crate::hid::{EncodedReport, GattConfig};

#[derive(Debug, Clone)]
pub enum GattEvent {
    /// Subscriptions across all notifiable reports; >0 means a target is ready for input.
    SubscribersChanged(usize),
    /// The host wrote the mouse Feature report.
    ScrollResolution { wheel: bool, pan: bool },
    Link(LinkInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkInfo {
    /// The parameters in force (read after a request, and on every change).
    Params { interval_us: u32, latency: u16, timeout_ms: u32 },
    /// Outcome of the fast-interval request.
    Requested { ok: bool, detail: String },
}

/// Sent by the BLE thread after each notify returned.
#[derive(Debug, Clone, Copy)]
pub struct Ack {
    /// Time inside the WinRT notify call (submit to accepted), microseconds.
    pub notify_us: u32,
}

/// Runs a blocking WinRT closure on a fresh MTA thread.
pub fn on_winrt<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    crate::com::on_mta_thread(f)
        .ok_or_else(|| BleHidError::Gatt("WinRT worker thread died".into()))?
}

/// The default adapter; [`BleHidError::NoAdapter`] when there is none. Blocking WinRT; call on
/// an MTA thread ([`on_winrt`]).
pub fn get_adapter_info() -> Result<AdapterInfo> {
    crate::adapter::adapter_info()?.ok_or(BleHidError::NoAdapter)
}

/// Present, powered and peripheral-capable, or a specific error.
pub fn require_peripheral_capable(info: &AdapterInfo) -> Result<()> {
    if !info.powered_on {
        return Err(BleHidError::NoAdapter);
    }
    if !info.low_energy_supported || !info.peripheral_supported {
        return Err(BleHidError::PeripheralUnsupported { adapter: info.name.clone() });
    }
    Ok(())
}

pub(crate) enum BleCommand {
    Notify(EncodedReport),
    Battery(u8),
    Stop,
}

/// The GATT peripheral on its own MTA thread; reports go through an ordered channel.
pub struct BleServer {
    cmd_tx: std_mpsc::Sender<BleCommand>,
    thread: Option<JoinHandle<()>>,
}

impl BleServer {
    /// Blocks until the GATT server is up or failed. `hot_thread(config.tuning)` runs first on
    /// the BLE thread (the feature's thread tuning; the guard lives as long as the thread).
    pub fn start(
        config: GattConfig,
        report_map: Vec<u8>,
        events: UnboundedSender<GattEvent>,
        maintain_device_id: Option<String>,
        ack_tx: UnboundedSender<Ack>,
        hot_thread: fn(bool) -> Option<HotGuard>,
    ) -> Result<Self> {
        // HID advertises only after setup's one pairing (or inside its run)
        crate::gate::check().map_err(BleHidError::Gatt)?;
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<BleCommand>();
        let (ready_tx, ready_rx) = std_mpsc::channel::<Result<()>>();

        let thread = std::thread::Builder::new()
            .name("blehid-ble".into())
            .spawn(move || {
                let _ = crate::com::init_mta();
                let _boost = hot_thread(config.tuning);
                let tuner = match link::LinkTuner::start(config.fast_link, events.clone()) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        tracing::warn!("link tuner unavailable: {e}");
                        None
                    }
                };
                let link_tx = tuner.as_ref().map(|t| t.sender());
                let server = match GattServer::start(&config, &report_map, events, link_tx) {
                    Ok(s) => {
                        let _ = ready_tx.send(Ok(()));
                        s
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // diagnostic maintained session; retried, the first attempt may not resolve
                let _link = maintain_device_id.as_deref().and_then(|id| {
                    for attempt in 0..8 {
                        match targets::open_maintained_session(id) {
                            Ok(link) => return Some(link),
                            Err(e) => {
                                tracing::debug!("[LINK] attempt {attempt}: {e}");
                                std::thread::sleep(std::time::Duration::from_millis(700));
                            }
                        }
                    }
                    tracing::warn!("[LINK] could not open a maintained session to the target");
                    None
                });
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        BleCommand::Notify(report) => {
                            // join() returns once the stack accepts it (about one
                            // interval when busy), so the ack paces the loop
                            let t = Instant::now();
                            if let Err(e) = server.notify(&report) {
                                tracing::debug!("notify failed: {e}");
                            }
                            let notify_us = t.elapsed().as_micros().min(u32::MAX as u128) as u32;
                            let _ = ack_tx.send(Ack { notify_us });
                        }
                        BleCommand::Battery(level) => {
                            let _ = server.set_battery(level);
                        }
                        BleCommand::Stop => break,
                    }
                }
                server.stop();
                if let Some(t) = tuner {
                    t.stop();
                }
            })
            .map_err(|e| BleHidError::Gatt(format!("spawn BLE thread: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { cmd_tx, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(BleHidError::Gatt("BLE thread died at startup".into())),
        }
    }

    /// Fire and forget, ordered.
    pub fn notify(&self, report: EncodedReport) {
        let _ = self.cmd_tx.send(BleCommand::Notify(report));
    }

    pub fn set_battery(&self, level: u8) {
        let _ = self.cmd_tx.send(BleCommand::Battery(level));
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.cmd_tx.send(BleCommand::Stop);
            let _ = t.join();
        }
    }
}

/// Still stops advertising and joins when dropped without `stop`.
impl Drop for BleServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
