//! Asks each connected central for the fastest connection interval preset and reports the
//! parameters in force, through [`crate::link`].

use std::collections::HashMap;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use tokio::sync::mpsc::UnboundedSender;
use windows::core::HSTRING;
use windows::Devices::Bluetooth::BluetoothLEDevice;

use super::{GattEvent, LinkInfo};
use crate::link::{self, ConnParams, FastLink, FastLinkError, ParamsWatch};

pub enum LinkCmd {
    /// Device ids of every central subscribed right now.
    Clients(Vec<String>),
    /// A central's parameters changed (from its watch).
    Params(String, ConnParams),
    Stop,
}

/// Fields drop in order: the watch is removed before the request is closed.
struct Tuned {
    _watch: Option<ParamsWatch>,
    // Windows keeps the preference only while the request lives
    request: Option<FastLink>,
    device: BluetoothLEDevice,
    renewal: link::Renewal,
}

/// Own MTA thread, so a slow `FromIdAsync` never holds up a notify.
pub struct LinkTuner {
    tx: std_mpsc::Sender<LinkCmd>,
    thread: Option<JoinHandle<()>>,
}

impl LinkTuner {
    pub fn start(fast: bool, events: UnboundedSender<GattEvent>) -> std::io::Result<Self> {
        let (tx, rx) = std_mpsc::channel::<LinkCmd>();
        let own_tx = tx.clone();
        let thread = std::thread::Builder::new().name("blehid-link".into()).spawn(move || {
            let _ = crate::com::init_mta();
            let mut tuned: HashMap<String, Tuned> = HashMap::new();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    LinkCmd::Clients(ids) => {
                        tuned.retain(|id, _| ids.contains(id));
                        for id in ids {
                            if tuned.contains_key(&id) {
                                continue;
                            }
                            match tune(&id, fast, &events, &own_tx) {
                                Ok(t) => {
                                    tuned.insert(id, t);
                                }
                                Err(e) => {
                                    let _ = events.send(GattEvent::Link(LinkInfo::Requested {
                                        ok: false,
                                        detail: format!("could not open the connected device: {e}"),
                                    }));
                                }
                            }
                        }
                    }
                    LinkCmd::Params(id, p) => {
                        // iOS picks its own interval after a while; ask again, bounded
                        let Some(t) = tuned.get_mut(&id) else { continue };
                        if t.request.is_some() && t.renewal.should_renew(&p, std::time::Instant::now()) {
                            let (ok, detail) = match FastLink::renew(&t.device, &mut t.request) {
                                Ok(()) => (true, format!("asked again at {} ms", p.interval_ms)),
                                Err(e) => (false, format!("renewal failed: {e:?}")),
                            };
                            let _ = events.send(GattEvent::Link(LinkInfo::Requested { ok, detail }));
                        }
                    }
                    LinkCmd::Stop => break,
                }
            }
            drop(tuned);
        })?;
        Ok(Self { tx, thread: Some(thread) })
    }

    pub fn sender(&self) -> std_mpsc::Sender<LinkCmd> {
        self.tx.clone()
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.tx.send(LinkCmd::Stop);
            let _ = t.join();
        }
    }
}

impl Drop for LinkTuner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn link_info(p: ConnParams) -> LinkInfo {
    LinkInfo::Params { interval_us: p.interval_us(), latency: p.latency, timeout_ms: p.timeout_ms }
}

fn params_of(device: &BluetoothLEDevice) -> Option<LinkInfo> {
    link::current(device).map(link_info)
}

fn tune(
    id: &str,
    fast: bool,
    events: &UnboundedSender<GattEvent>,
    tuner: &std_mpsc::Sender<LinkCmd>,
) -> windows::core::Result<Tuned> {
    let device = crate::devices::open_le(&HSTRING::from(id))?;
    let ev = events.clone();
    let (tuner, key) = (tuner.clone(), id.to_string());
    let watch = ParamsWatch::start(&device, move |p| {
        if let Some(p) = p {
            let _ = ev.send(GattEvent::Link(link_info(p)));
            let _ = tuner.send(LinkCmd::Params(key.clone(), p));
        }
    });

    let mut request = None;
    if fast {
        let (ok, detail) = match request_fast(&device) {
            Ok((req, detail)) => {
                request = Some(req);
                (true, detail)
            }
            Err(detail) => (false, detail),
        };
        let _ = events.send(GattEvent::Link(LinkInfo::Requested { ok, detail }));
    }
    if let Some(info) = params_of(&device) {
        let _ = events.send(GattEvent::Link(info));
    }
    Ok(Tuned { _watch: watch, request, device, renewal: link::fast_renewal() })
}

fn request_fast(device: &BluetoothLEDevice) -> Result<(FastLink, String), String> {
    let range = link::fast_preset_range().unwrap_or_else(|| "preset range unknown".into());
    let req = FastLink::request(device).map_err(|e| match e {
        FastLinkError::Unavailable(e) => format!("fast parameters unavailable (Windows 11 only): {e}"),
        FastLinkError::Request(e) => format!("request failed: {e}"),
        FastLinkError::StatusUnreadable(e) => format!("request status unreadable: {e}"),
        FastLinkError::Refused(status) => format!("request refused (status {status}), asked for {range}"),
    })?;
    Ok((req, format!("asked for {range}")))
}
