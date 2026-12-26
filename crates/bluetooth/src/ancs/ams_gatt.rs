//! WinRT transport for the AMS hub, on the ANCS device and `GattSession`
//! (never a second connection). Discovery runs on its own thread.

use super::ams_ids::uuid;
use super::ams_link::{
    AmsChar, AmsLink, AmsTransport, CharInfo, Characteristics, ConnParams, GattError, WriteMode,
};
use crate::com::{buffer_from_bytes, bytes_from_buffer};
use crate::link::{self, FastLink, FastLinkError, ParamsWatch};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{IInspectable, Interface, Ref, GUID};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattCharacteristicProperties,
    GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
    GattDeviceService, GattSession, GattValueChangedEventArgs, GattWriteOption, GattWriteResult,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::IBuffer;
use windows::Win32::System::WinRT::IBufferByteAccess;

const DISCOVERY_WINDOW: Duration = Duration::from_secs(3);

pub struct WinAmsTransport {
    device: BluetoothLEDevice,
    session: GattSession,
    _service: GattDeviceService,
    rc: Option<GattCharacteristic>,
    eu: Option<GattCharacteristic>,
    ea: Option<GattCharacteristic>,
    chars: Characteristics,
    /// Windows reverts the parameters when the request is closed.
    ll_request: Mutex<Option<FastLink>>,
}

struct Guard {
    device: BluetoothLEDevice,
    session: GattSession,
    handlers: Vec<(GattCharacteristic, i64)>,
    pdu_token: Option<i64>,
    conn_watch: Option<ParamsWatch>,
    name_token: Option<i64>,
    transport: Arc<WinAmsTransport>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        for (c, t) in &self.handlers {
            let _ = c.RemoveValueChanged(*t);
        }
        if let Some(t) = self.pdu_token {
            let _ = self.session.RemoveMaxPduSizeChanged(t);
        }
        drop(self.conn_watch.take());
        if let Some(t) = self.name_token {
            let _ = self.device.RemoveNameChanged(t);
        }
        self.transport.release_low_latency();
    }
}

impl WinAmsTransport {
    fn char(&self, c: AmsChar) -> Result<&GattCharacteristic, GattError> {
        match c {
            AmsChar::RemoteCommand => self.rc.as_ref(),
            AmsChar::EntityUpdate => self.eu.as_ref(),
            AmsChar::EntityAttribute => self.ea.as_ref(),
        }
        .ok_or_else(|| GattError::Other(format!("{} characteristic absent", c.tag())))
    }

    fn release_low_latency(&self) {
        // dropping the request closes it
        drop(self.ll_request.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

/// ATT errors arrive as HRESULT `0x8065_00XX`, XX being the ATT code.
fn map_hresult(e: windows::core::Error) -> GattError {
    let code = e.code().0 as u32;
    match code {
        0x8065_0005 | 0x8065_000F | 0x8065_0008 | 0x8007_0005 => {
            GattError::Security(format!("{e} (0x{code:08X})"))
        }
        c if c & 0xFFFF_FF00 == 0x8065_0000 => GattError::Att((c & 0xFF) as u8),
        // ERROR_DEVICE_NOT_CONNECTED, ERROR_CANCELLED (link dropped mid-op)
        0x8007_048F | 0x8007_04C7 => GattError::NotConnected,
        _ => GattError::Other(format!("{e} (0x{code:08X})")),
    }
}

fn map_status(
    status: GattCommunicationStatus,
    proto: Option<u8>,
    what: &str,
) -> Result<(), GattError> {
    if status == GattCommunicationStatus::Success {
        Ok(())
    } else if status == GattCommunicationStatus::ProtocolError {
        match proto {
            Some(c) => Err(GattError::Att(c)),
            None => Err(GattError::Other(format!("{what}: protocol error"))),
        }
    } else if status == GattCommunicationStatus::AccessDenied {
        Err(GattError::Security(format!("{what}: access denied")))
    } else if status == GattCommunicationStatus::Unreachable {
        Err(GattError::NotConnected)
    } else {
        Err(GattError::Other(format!("{what}: status {}", status.0)))
    }
}

fn check_write(r: &GattWriteResult, what: &str) -> Result<(), GattError> {
    let status = r.Status().map_err(map_hresult)?;
    let proto = r.ProtocolError().ok().and_then(|v| v.Value().ok());
    map_status(status, proto, what)
}

impl AmsTransport for WinAmsTransport {
    fn characteristics(&self) -> Characteristics {
        self.chars
    }

    fn enable_notifications(&self, ch: AmsChar) -> Result<(), GattError> {
        let c = self.char(ch)?;
        let r = c
            .WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .and_then(|op| op.join())
            .map_err(map_hresult)?;
        check_write(&r, "enable notifications")
    }

    fn write(&self, ch: AmsChar, data: &[u8], mode: WriteMode) -> Result<Instant, GattError> {
        let c = self.char(ch)?;
        let buf = buffer_from_bytes(data).map_err(|e| GattError::Other(e.to_string()))?;
        let opt = match mode {
            WriteMode::WithResponse => GattWriteOption::WriteWithResponse,
            WriteMode::WithoutResponse => GattWriteOption::WriteWithoutResponse,
        };
        let op = c
            .WriteValueWithResultAndOptionAsync(&buf, opt)
            .map_err(map_hresult)?;
        let submitted = Instant::now();
        let r = op.join().map_err(map_hresult)?;
        check_write(&r, "write")?;
        Ok(submitted)
    }

    fn read(&self, ch: AmsChar) -> Result<Vec<u8>, GattError> {
        let c = self.char(ch)?;
        let r = c
            .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .and_then(|op| op.join())
            .map_err(map_hresult)?;
        let status = r.Status().map_err(map_hresult)?;
        let proto = r.ProtocolError().ok().and_then(|v| v.Value().ok());
        map_status(status, proto, "read")?;
        let v = r.Value().map_err(map_hresult)?;
        bytes_from_buffer(&v).map_err(|e| GattError::Other(e.to_string()))
    }

    fn set_low_latency(&self, on: bool) -> Result<Option<ConnParams>, GattError> {
        if on && !link::stable_needed_now(&self.device) {
            // the phone's own timeout is long enough: asking would only cut it
        } else if on {
            // the stable preset: a request outside Apple's rules makes iOS renegotiate the link
            let req = FastLink::request_stable(&self.device).map_err(|e| match e {
                FastLinkError::Unavailable(e) => GattError::Other(format!(
                    "ThroughputOptimized unavailable (Windows 11 only): {e}"
                )),
                FastLinkError::Request(e) | FastLinkError::StatusUnreadable(e) => map_hresult(e),
                FastLinkError::Refused(status) => {
                    GattError::Other(format!("connection parameter request status {status}"))
                }
            })?;
            let mut slot = self.ll_request.lock().unwrap_or_else(|e| e.into_inner());
            // replacing closes the old request
            drop(slot.replace(req));
        } else {
            self.release_low_latency();
        }
        Ok(link::current(&self.device))
    }

    fn connection_parameters(&self) -> Option<ConnParams> {
        link::current(&self.device)
    }

    fn mtu(&self) -> u16 {
        self.session.MaxPduSize().unwrap_or(23)
    }
}

/// Call `f` with the buffer's bytes, borrowed in place when possible.
fn with_bytes(buf: &IBuffer, f: impl FnOnce(&[u8])) {
    let len = buf.Length().unwrap_or(0) as usize;
    if len == 0 {
        f(&[]);
        return;
    }
    if let Ok(access) = buf.cast::<IBufferByteAccess>() {
        // SAFETY: IBufferByteAccess::Buffer returns the buffer's backing store,
        // valid for `Length()` bytes while `buf` is alive (it is, for the
        // duration of this call); we never write through it.
        if let Ok(ptr) = unsafe { access.Buffer() } {
            if !ptr.is_null() {
                let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
                f(bytes);
                return;
            }
        }
    }
    if let Ok(v) = bytes_from_buffer(buf) {
        f(&v);
    }
}

fn subscribe(hub: &Arc<dyn AmsLink>, c: &GattCharacteristic, kind: AmsChar) -> Option<i64> {
    let hub = hub.clone();
    let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
        move |_s, args: Ref<GattValueChangedEventArgs>| {
            let t_rx = Instant::now();
            if let Ok(args) = args.ok() {
                if let Ok(buf) = args.CharacteristicValue() {
                    with_bytes(&buf, |b| hub.on_notify(kind, b, t_rx));
                }
            }
            Ok(())
        },
    );
    c.ValueChanged(&handler).ok()
}

/// Start AMS on the current connection in the background. Returns at once.
pub fn spawn_attach(hub: &Arc<dyn AmsLink>, device: BluetoothLEDevice, session: GattSession) {
    let epoch = hub.begin_connection();
    let hub = hub.clone();
    let _ = std::thread::Builder::new()
        .name("ams-setup".into())
        .spawn(move || {
            let _ = crate::com::init_mta();
            match read_phone_name(&device) {
                Some((name, source)) => {
                    tracing::info!(source, "phone name: {name}");
                    if source == LIVE_SOURCE {
                        if let Some(f) = NAME_LISTENER.get() {
                            f(name.clone());
                        }
                    }
                    hub.set_phone_name(Some(name));
                }
                None => {
                    tracing::warn!("the phone did not report a name; media flyout left unnamed")
                }
            }
            match attach_blocking(&hub, device, session, epoch) {
                Ok(()) => {}
                Err(e) if e.is_security() => {
                    tracing::error!(
                        "AMS subscription refused by the phone's security ({e}). Media control \
                         needs the existing bond; if this persists, re-pair (see --unpair)."
                    );
                }
                Err(GattError::NotConnected) => {
                    tracing::debug!("AMS attach abandoned (link changed)");
                }
                Err(e) => tracing::warn!("AMS unavailable on this connection: {e}"),
            }
        });
}

/// Who hears the phone's name read live over GAP (the app's identity, for its status bar).
static NAME_LISTENER: std::sync::OnceLock<Box<dyn Fn(String) + Send + Sync>> = std::sync::OnceLock::new();

/// Called with the phone's GAP Device Name each time it is read live (never Windows' record
/// name). Set once, by the app.
pub fn on_live_name(f: impl Fn(String) + Send + Sync + 'static) {
    let _ = NAME_LISTENER.set(Box::new(f));
}

const GAP_SERVICE: u128 = 0x00001800_0000_1000_8000_00805F9B34FB;
const GAP_DEVICE_NAME: u128 = 0x00002A00_0000_1000_8000_00805F9B34FB;

const LIVE_SOURCE: &str = "GAP Device Name (read from phone)";

/// Hands a GAP Device Name read elsewhere (setup reads it right after the bond, before ANCS is
/// up) to the app's listener.
pub fn report_live_name(name: &str) {
    if let Some(f) = NAME_LISTENER.get() {
        f(name.to_string());
    }
}

fn clean_name(s: String) -> Option<String> {
    let s = s.trim_matches(char::from(0)).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The phone's GAP Device Name (0x2A00) read live over LE: the user-assigned name on iOS. Blocks
/// the calling thread (run it on its own); `None` when the phone did not serve it.
pub fn read_live_name(device: &BluetoothLEDevice) -> Option<String> {
    let live = (|| -> Option<String> {
        let r = device
            .GetGattServicesForUuidWithCacheModeAsync(
                GUID::from_u128(GAP_SERVICE),
                BluetoothCacheMode::Uncached,
            )
            .ok()?
            .join()
            .ok()?;
        if r.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        let svc = r.Services().ok()?.GetAt(0).ok()?;
        let cr = svc
            .GetCharacteristicsForUuidWithCacheModeAsync(
                GUID::from_u128(GAP_DEVICE_NAME),
                BluetoothCacheMode::Uncached,
            )
            .ok()?
            .join()
            .ok()?;
        let ch = cr.Characteristics().ok()?.GetAt(0).ok()?;
        let v = ch
            .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .ok()?
            .join()
            .ok()?;
        if v.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        let bytes = bytes_from_buffer(&v.Value().ok()?).ok()?;
        clean_name(String::from_utf8_lossy(&bytes).into_owned())
    })();
    live
}

/// GAP Device Name read live (Windows may restrict GAP), else Windows' name for it.
fn read_phone_name(device: &BluetoothLEDevice) -> Option<(String, &'static str)> {
    let clean = clean_name;
    if let Some(n) = read_live_name(device) {
        return Some((n, LIVE_SOURCE));
    }
    device
        .Name()
        .ok()
        .and_then(|n| clean(n.to_string_lossy()))
        .map(|n| (n, "Bluetooth device name (as reported by Windows)"))
}

fn find_service(
    hub: &Arc<dyn AmsLink>,
    device: &BluetoothLEDevice,
    epoch: u64,
) -> Result<Option<GattDeviceService>, GattError> {
    let guid = GUID::from_u128(uuid::SERVICE);
    let deadline = Instant::now() + DISCOVERY_WINDOW;
    loop {
        if hub.current_epoch() != epoch {
            return Err(GattError::NotConnected);
        }
        let r = device
            .GetGattServicesForUuidAsync(guid)
            .and_then(|op| op.join())
            .map_err(map_hresult)?;
        let status = r.Status().map_err(map_hresult)?;
        if status == GattCommunicationStatus::Success {
            let s = r.Services().map_err(map_hresult)?;
            if s.Size().map_err(map_hresult)? > 0 {
                return Ok(Some(s.GetAt(0).map_err(map_hresult)?));
            }
        } else if status == GattCommunicationStatus::AccessDenied {
            return Err(GattError::Security("access denied discovering AMS".into()));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn attach_blocking(
    hub: &Arc<dyn AmsLink>,
    device: BluetoothLEDevice,
    session: GattSession,
    epoch: u64,
) -> Result<(), GattError> {
    let _ = session.SetMaintainConnection(true);
    let Some(service) = find_service(hub, &device, epoch)? else {
        tracing::info!("phone exposes no Apple Media Service; media control unavailable");
        hub.set_no_media_service(epoch);
        return Ok(());
    };

    let r = service
        .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .and_then(|op| op.join())
        .map_err(map_hresult)?;
    map_status(
        r.Status().map_err(map_hresult)?,
        None,
        "AMS characteristics",
    )?;
    let list = r.Characteristics().map_err(map_hresult)?;
    let (mut rc, mut eu, mut ea) = (None, None, None);
    let mut chars = Characteristics::default();
    for i in 0..list.Size().map_err(map_hresult)? {
        let c = list.GetAt(i).map_err(map_hresult)?;
        let id = c.Uuid().map_err(map_hresult)?.to_u128();
        let props = c
            .CharacteristicProperties()
            .unwrap_or(GattCharacteristicProperties::None);
        let info = CharInfo {
            present: true,
            write_without_response: props.0 & GattCharacteristicProperties::WriteWithoutResponse.0
                != 0,
        };
        match id {
            uuid::REMOTE_COMMAND => {
                chars.remote_command = info;
                rc = Some(c);
            }
            uuid::ENTITY_UPDATE => {
                chars.entity_update = info;
                eu = Some(c);
            }
            uuid::ENTITY_ATTRIBUTE => {
                chars.entity_attribute = info;
                ea = Some(c);
            }
            _ => {}
        }
    }

    let transport = Arc::new(WinAmsTransport {
        device: device.clone(),
        session: session.clone(),
        _service: service,
        rc: rc.clone(),
        eu: eu.clone(),
        ea,
        chars,
        ll_request: Mutex::new(None),
    });

    // handlers before the CCCD writes so no initial value is missed
    let mut handlers = Vec::new();
    for (c, kind) in [(&eu, AmsChar::EntityUpdate), (&rc, AmsChar::RemoteCommand)] {
        if let Some(c) = c {
            if let Some(t) = subscribe(hub, c, kind) {
                handlers.push((c.clone(), t));
            }
        }
    }
    let pdu_hub = hub.clone();
    let pdu_token = session
        .MaxPduSizeChanged(&TypedEventHandler::<GattSession, IInspectable>::new(
            move |s, _| {
                if let Some(s) = s.as_ref() {
                    if let Ok(m) = s.MaxPduSize() {
                        pdu_hub.set_mtu(m);
                    }
                }
                Ok(())
            },
        ))
        .ok();
    let cp_hub = hub.clone();
    // Windows 11+; the call just fails on older builds
    let conn_watch = ParamsWatch::start(&device, move |p| cp_hub.set_conn_params(p));

    let name_hub = hub.clone();
    let name_token = device
        .NameChanged(&TypedEventHandler::<BluetoothLEDevice, IInspectable>::new(
            move |d, _| {
                if let Some(d) = d.as_ref() {
                    if let Ok(n) = d.Name() {
                        tracing::info!("phone renamed: {}", n.to_string_lossy());
                        name_hub.set_phone_name(Some(n.to_string_lossy()));
                    }
                }
                Ok(())
            },
        ))
        .ok();

    let guard = Guard {
        device,
        session,
        handlers,
        pdu_token,
        conn_watch,
        name_token,
        transport: transport.clone(),
    };
    hub.attach(transport, Some(Box::new(guard)), epoch)
}
