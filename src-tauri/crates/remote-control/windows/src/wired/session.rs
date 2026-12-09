//! One wired control session: usbmux -> lockdown CoreDeviceProxy tunnel (userspace TCP/IP in
//! this process, no driver, no OS socket) -> RemoteXPC service discovery -> the screen-sharing
//! gate and the Indigo HID service. Everything here talks to iOS's own services; no Tetherly app.
//!
//! Needs: iOS 17.4+ for the lockdown tunnel, Developer Mode on, and a Developer Disk Image that
//! has `dtuhidd` mounted (the Xcode 27 ones; Xcode 26's lack it). Device Hub, which this mirrors,
//! controls only iOS 27 and later, so [`probe`] names that when the services are missing.

use std::time::Duration;

use idevice::amfi::AmfiClient;
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::lockdown::LockdownClient;
use idevice::mobile_image_mounter::ImageMounter;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::{AdapterHandle, UdpSocketHandle};
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::xpc::Dictionary;
use idevice::{IdeviceService, ReadWrite, RemoteXpcClient};
use serde::Serialize;
use tokio::task::JoinHandle;

use super::gate::{self, Endpoints, Seen};
use super::indigo;
use super::input::Action;

const LABEL: &str = "tetherly_remote_control";
/// Every request to the phone gets this long.
const STEP: Duration = Duration::from_secs(10);
/// backboardd re-matches the HID surfaces after the stream starts; an iPhone 11 needed 0.4 s.
const GATE_SETTLE: Duration = Duration::from_millis(500);
/// The first iOS with Device Hub remote control.
pub const MIN_IOS_MAJOR: u32 = 27;

/// What the phone offers for wired control, and why not when it does not.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Probe {
    pub attached: bool,
    pub udid: Option<String>,
    pub ios_version: Option<String>,
    pub developer_mode: Option<bool>,
    /// A personalized Developer Disk Image is mounted.
    pub ddi_mounted: Option<bool>,
    /// `com.apple.coredevice.hid.indigo` is advertised (only with the DDI's `dtuhidd`).
    pub hid_service: bool,
    /// `com.apple.coredevice.displayservice`, which opens the HID gate.
    pub display_service: bool,
    pub ready: bool,
    /// Why not ready; None when ready.
    pub reason: Option<String>,
}

fn major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

impl Probe {
    /// The reason text, from the most basic missing piece up.
    pub fn explain(&mut self) {
        self.ready = self.hid_service;
        if self.ready {
            self.reason = None;
            return;
        }
        let ios = self.ios_version.clone().unwrap_or_else(|| "unknown".into());
        self.reason = Some(if !self.attached {
            "The phone is not connected by cable.".into()
        } else if self.developer_mode == Some(false) {
            "Turn on Developer Mode on the phone (Settings > Privacy & Security > Developer Mode). \
             Wired control uses Apple's developer HID service."
                .into()
        } else if self.ddi_mounted != Some(true) {
            "Mount the Developer Disk Image (Xcode 27 or later). It provides Apple's remote HID \
             service and is unmounted by every phone restart."
                .into()
        } else if self.ios_version.as_deref().and_then(major).is_some_and(|m| m < MIN_IOS_MAJOR) {
            format!(
                "Wired control needs iOS {MIN_IOS_MAJOR} or later (the phone has iOS {ios}). Apple's \
                 remote HID control (Xcode Device Hub) does not reach earlier versions; Bluetooth \
                 control works meanwhile."
            )
        } else {
            "The mounted Developer Disk Image has no remote HID service (an Xcode 26 or older \
             image). Replace it with an Xcode 27 one."
                .into()
        });
    }
}

#[derive(Debug)]
pub enum OpenError {
    /// Wired control cannot work with this phone as it is; the probe says why.
    Unavailable(Probe),
    /// It should work but a step failed (phone locked, not trusted, transient).
    Failed(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Unavailable(p) => f.write_str(p.reason.as_deref().unwrap_or("wired control is unavailable")),
            OpenError::Failed(e) => write!(f, "wired control failed: {e}"),
        }
    }
}

fn failed<E: std::fmt::Debug>(what: &str) -> impl FnOnce(E) -> OpenError + '_ {
    move |e| OpenError::Failed(format!("{what}: {e:?}"))
}

async fn step<T, E: std::fmt::Debug>(what: &str, f: impl std::future::Future<Output = Result<T, E>>) -> Result<T, OpenError> {
    match tokio::time::timeout(STEP, f).await {
        Ok(r) => r.map_err(failed(what)),
        Err(_) => Err(OpenError::Failed(format!("{what}: the phone did not answer"))),
    }
}

/// The first phone on USB, or the one with `udid`.
pub async fn provider(udid: Option<&str>) -> Result<Option<UsbmuxdProvider>, OpenError> {
    let mut c = step("usbmux", UsbmuxdConnection::default()).await?;
    let devices = step("usbmux list", c.get_devices()).await?;
    Ok(devices
        .into_iter()
        .find(|d| matches!(d.connection_type, Connection::Usb) && udid.is_none_or(|u| d.udid == u))
        .map(|d| d.to_provider(UsbmuxdAddr::default(), LABEL)))
}

/// The lockdown facts: version, Developer Mode, DDI. Each is None when unreadable.
async fn lockdown_facts(p: &UsbmuxdProvider, probe: &mut Probe) {
    if let Ok(Ok(mut l)) = tokio::time::timeout(STEP, LockdownClient::connect(p)).await {
        probe.ios_version = l.get_value(Some("ProductVersion"), None).await.ok().and_then(|v| v.as_string().map(str::to_owned));
    }
    if let Ok(Ok(mut a)) = tokio::time::timeout(STEP, AmfiClient::connect(p)).await {
        probe.developer_mode = a.get_developer_mode_status().await.ok();
    }
    if let Ok(Ok(mut m)) = tokio::time::timeout(STEP, ImageMounter::connect(p)).await {
        probe.ddi_mounted = Some(m.lookup_image("Personalized").await.is_ok());
    }
}

struct Tunnel {
    adapter: AdapterHandle,
    rsd: RsdHandshake,
}

async fn tunnel(p: &UsbmuxdProvider) -> Result<Tunnel, OpenError> {
    let proxy = step("CoreDeviceProxy (needs iOS 17.4+)", CoreDeviceProxy::connect(p)).await?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let adapter = proxy.create_software_tunnel().map_err(failed("software tunnel"))?;
    let mut adapter = adapter.to_async_handle();
    let stream = step("RSD connect", adapter.connect(rsd_port)).await?;
    let rsd = step("RSD handshake", RsdHandshake::new(stream)).await?;
    Ok(Tunnel { adapter, rsd })
}

async fn xpc(t: &mut Tunnel, service: &str) -> Result<RemoteXpcClient<Box<dyn ReadWrite>>, OpenError> {
    let port = t.rsd.services.get(service).map(|s| s.port).ok_or_else(|| OpenError::Failed(format!("{service} is not offered")))?;
    let stream = step(service, t.adapter.connect(port)).await?;
    let mut c = step(service, RemoteXpcClient::new(Box::new(stream) as Box<dyn ReadWrite>)).await?;
    step(service, c.do_handshake()).await?;
    Ok(c)
}

/// What the phone offers, without starting anything.
pub async fn probe(udid: Option<&str>) -> Probe {
    let mut probe = Probe::default();
    match provider(udid).await {
        Ok(Some(p)) => {
            probe.attached = true;
            probe.udid = Some(p.udid.clone());
            lockdown_facts(&p, &mut probe).await;
            if let Ok(t) = tunnel(&p).await {
                probe.hid_service = t.rsd.services.contains_key(indigo::SERVICE);
                probe.display_service = t.rsd.services.contains_key(gate::SERVICE);
            }
        }
        Ok(None) | Err(_) => {}
    }
    probe.explain();
    probe
}

/// The running stream that holds the HID gate open.
struct Gate {
    client: RemoteXpcClient<Box<dyn ReadWrite>>,
    tasks: Vec<JoinHandle<()>>,
}

/// Reads and drops the device's RTP, answering with receiver reports.
fn drain(sock: UdpSocketHandle) -> JoinHandle<()> {
    tokio::spawn(async move {
        let ours = uuid::Uuid::new_v4().as_u128() as u32;
        let mut seen = Seen::default();
        let mut keepalive = tokio::time::interval(gate::KEEPALIVE);
        loop {
            tokio::select! {
                d = sock.recv() => match d {
                    Ok(d) => seen.datagram(d.source_port, &d.data),
                    Err(_) => break,
                },
                _ = keepalive.tick() => {
                    if let (Some(port), Some(rr)) = (seen.rtcp_port, gate::receiver_report(ours, &seen)) {
                        if sock.send_to(port, rr).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    })
}

async fn invoke(c: &mut RemoteXpcClient<Box<dyn ReadWrite>>, req: Dictionary) -> Result<plist::Value, String> {
    c.send_object(req, true).await.map_err(|e| format!("{e:?}"))?;
    let reply = c.recv().await.map_err(|e| format!("{e:?}"))?;
    match reply.as_dictionary() {
        Some(d) if d.contains_key("CoreDevice.output") => Ok(reply),
        Some(d) => Err(format!("{:?}", d.get("CoreDevice.error"))),
        None => Err("reply was not a dictionary".into()),
    }
}

async fn start_gate(t: &mut Tunnel) -> Result<Gate, OpenError> {
    let mut client = xpc(t, gate::SERVICE).await?;
    let audio = step("bind audio receiver", t.adapter.bind_udp(0)).await?;
    let video = step("bind video receiver", t.adapter.bind_udp(0)).await?;
    let host = t.adapter.host_ip().to_string();
    let peer = t.adapter.peer_ip().to_string();
    let session = uuid::Uuid::new_v4();
    let call = || uuid::Uuid::new_v4().to_string().to_uppercase();

    let ntp = gate::ntp_now();
    let audio_offer = gate::offer(&call(), &gate::audio_blob(uuid::Uuid::new_v4().as_u128() as u32, ntp), gate::MODE_AUDIO)
        .map_err(failed("audio offer"))?;
    let ends = Endpoints { receiver_ip: &host, receiver_port: audio.local_port(), sender_ip: &peer, sender_port: gate::AUDIO_SENDER_PORT };
    let input = gate::start_parameters("audio", &ends, audio_offer, session, None);
    step("audio stream", invoke(&mut client, gate::invocation(gate::FEATURE_START, input, None))).await?;

    let video_offer = gate::offer(&call(), &gate::video_blob(uuid::Uuid::new_v4().as_u128() as u32, ntp), gate::MODE_SCREEN)
        .map_err(failed("video offer"))?;
    let ends = Endpoints { receiver_ip: &host, receiver_port: video.local_port(), sender_ip: &peer, sender_port: gate::VIDEO_SENDER_PORT };
    let input = gate::start_parameters("video", &ends, video_offer, session, Some(1));
    step("video stream", invoke(&mut client, gate::invocation(gate::FEATURE_START, input, None))).await?;

    let tasks = vec![drain(audio), drain(video)];
    tokio::time::sleep(GATE_SETTLE).await;
    Ok(Gate { client, tasks })
}

pub struct Session {
    pub probe: Probe,
    /// Holds the tunnel up; dropping it closes every stream.
    _adapter: AdapterHandle,
    indigo: RemoteXpcClient<Box<dyn ReadWrite>>,
    gate: Option<Gate>,
    /// Why the gate did not start, when it did not.
    pub gate_error: Option<String>,
}

impl Session {
    /// Opens the tunnel and the HID service. `use_gate`: start the screen-sharing stream first.
    pub async fn open(udid: Option<&str>, use_gate: bool) -> Result<Session, OpenError> {
        let mut probe = Probe::default();
        let Some(p) = provider(udid).await? else {
            probe.explain();
            return Err(OpenError::Unavailable(probe));
        };
        probe.attached = true;
        probe.udid = Some(p.udid.clone());
        let mut t = match tunnel(&p).await {
            Ok(t) => t,
            Err(e) => {
                lockdown_facts(&p, &mut probe).await;
                if probe.developer_mode == Some(false) {
                    probe.explain();
                    return Err(OpenError::Unavailable(probe));
                }
                return Err(e);
            }
        };
        probe.hid_service = t.rsd.services.contains_key(indigo::SERVICE);
        probe.display_service = t.rsd.services.contains_key(gate::SERVICE);
        if !probe.hid_service {
            lockdown_facts(&p, &mut probe).await;
            probe.explain();
            return Err(OpenError::Unavailable(probe));
        }
        probe.ddi_mounted = Some(true);
        probe.developer_mode = Some(true);
        probe.explain();

        let (gate, gate_error) = if use_gate && probe.display_service {
            match start_gate(&mut t).await {
                Ok(g) => (Some(g), None),
                // pymobiledevice3 sends Indigo touches with no stream; keep going without it
                Err(e) => (None, Some(e.to_string())),
            }
        } else if use_gate {
            (None, Some(format!("{} is not offered", gate::SERVICE)))
        } else {
            (None, None)
        };
        let indigo = xpc(&mut t, indigo::SERVICE).await?;
        Ok(Session { probe, _adapter: t.adapter, indigo, gate, gate_error })
    }

    pub fn gated(&self) -> bool {
        self.gate.is_some()
    }

    /// One-way: Indigo events get no reply. An error means the tunnel is gone.
    pub async fn send(&mut self, a: &Action) -> Result<(), String> {
        let msg = indigo::message(a);
        match tokio::time::timeout(STEP, self.indigo.send_object(msg, false)).await {
            Ok(r) => r.map_err(|e| format!("{e:?}")),
            Err(_) => Err("the phone stopped reading HID events".into()),
        }
    }

    /// Stops the stream so the phone drops its screen-sharing indicator.
    pub async fn close(mut self) {
        if let Some(mut g) = self.gate.take() {
            for t in &g.tasks {
                t.abort();
            }
            let mut input = Dictionary::new();
            input.insert("stopAll".into(), idevice::xpc::XPCObject::Bool(true));
            let req = gate::invocation(gate::FEATURE_STOP, input, Some(gate::ACTION_STOP));
            let _ = tokio::time::timeout(Duration::from_secs(2), invoke(&mut g.client, req)).await;
        }
    }
}

/// Mounts the personalized Developer Disk Image from a Restore folder (`Image.dmg`,
/// `Image.dmg.trustcache`, `BuildManifest.plist`, as in Xcode's `iOS_DDI\Restore`). Apple's TSS
/// server signs it for this phone, so the PC must be online. Lasts until the phone restarts.
pub async fn mount_ddi(udid: Option<&str>, dir: &std::path::Path) -> Result<(), String> {
    let read = |name: &str| std::fs::read(dir.join(name)).map_err(|e| format!("{}: {e}", dir.join(name).display()));
    let image = read("Image.dmg")?;
    let trust = read("Image.dmg.trustcache")?;
    let manifest = read("BuildManifest.plist")?;
    let p = provider(udid).await.map_err(|e| e.to_string())?.ok_or("The phone is not connected by cable.")?;
    let mut l = LockdownClient::connect(&p).await.map_err(|e| format!("lockdown: {e:?}"))?;
    let pairing = p.get_pairing_file().await.map_err(|e| format!("pairing record: {e:?}"))?;
    l.start_session(&pairing).await.map_err(|e| format!("lockdown session: {e:?}"))?;
    let ecid = l
        .get_value(Some("UniqueChipID"), None)
        .await
        .ok()
        .and_then(|v| v.as_unsigned_integer().or_else(|| v.as_signed_integer().map(|i| i as u64)))
        .ok_or("the phone did not report its chip id")?;
    let mut m = ImageMounter::connect(&p).await.map_err(|e| format!("image mounter: {e:?}"))?;
    if m.lookup_image("Personalized").await.is_ok() {
        return Ok(());
    }
    m.mount_personalized(&p, image, trust, &manifest, None, ecid).await.map_err(|e| format!("mount: {e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(f: impl FnOnce(&mut Probe)) -> Probe {
        let mut p = Probe { attached: true, ..Default::default() };
        f(&mut p);
        p.explain();
        p
    }

    #[test]
    fn reasons_go_from_the_cable_up() {
        let mut none = Probe::default();
        none.explain();
        assert!(none.reason.unwrap().contains("not connected"));
        assert!(p(|p| p.developer_mode = Some(false)).reason.unwrap().contains("Developer Mode"));
        assert!(p(|p| p.ddi_mounted = Some(false)).reason.unwrap().contains("Developer Disk Image"));
        let old = p(|p| {
            p.ddi_mounted = Some(true);
            p.ios_version = Some("26.4.2".into());
        });
        assert!(old.reason.as_deref().unwrap().contains("iOS 27"), "{old:?}");
        assert!(old.reason.unwrap().contains("26.4.2"));
        let stale = p(|p| {
            p.ddi_mounted = Some(true);
            p.ios_version = Some("27.1".into());
        });
        assert!(stale.reason.unwrap().contains("Xcode 27"));
        let ok = p(|p| p.hid_service = true);
        assert!(ok.ready && ok.reason.is_none());
    }
}
