//! ANCS GATT client: discover, subscribe to Notification and Data Source,
//! write the Control Point. Notify values go to the engine over an mpsc channel.

use super::ancs_ids::uuid;
use super::error::{AppError, AppResult};
use crate::com::{buffer_from_bytes, bytes_from_buffer};
use std::time::Duration;
use windows::core::{Ref, RuntimeType, GUID};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattValueChangedEventArgs, GattWriteResult,
};
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothLEDevice, GenericAttributeProfile::GattSession,
};
use windows::Foundation::TypedEventHandler;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    NotificationSource,
    DataSource,
}

#[derive(Debug, Clone)]
pub struct Notify {
    pub source: Source,
    pub bytes: Vec<u8>,
    /// Start of the latency timeline.
    pub at: std::time::Instant,
}

/// The longest one GATT request waits for the phone. A request normally answers in under 2 s;
/// right after a new bond one was seen hanging for 91 s, until the phone dropped the link, which
/// held setup's notifications check at "off" the whole time. Past this the attempt fails as
/// "timed out" and the driver reconnects at once.
pub const OP_LIMIT: Duration = Duration::from_secs(8);

/// Awaits a WinRT GATT request for at most `limit`, cancelling it past that. Never blocks the
/// thread (a blocking `join` cannot be timed out).
pub(crate) async fn within<T: RuntimeType + 'static>(
    op: windows_future::IAsyncOperation<T>,
    limit: Duration,
    what: &str,
) -> AppResult<T> {
    let cancel = op.clone();
    match tokio::time::timeout(limit, op).await {
        Ok(r) => Ok(r?),
        Err(_) => {
            let _ = cancel.Cancel();
            Err(AppError::Bluetooth(timed_out_text(what, limit)))
        }
    }
}

/// The error text of a GATT request that got no answer; [`is_timed_out`] knows it.
pub fn timed_out_text(what: &str, limit: Duration) -> String {
    format!("{what} timed out after {} s: the phone did not answer", limit.as_secs())
}

/// A request that got no answer: not an answer about the bond or notification sharing.
pub fn is_timed_out(detail: &str) -> bool {
    detail.contains("timed out after") && detail.contains("the phone did not answer")
}

pub struct AncsClient {
    device: BluetoothLEDevice,
    session: GattSession,
    control_point: GattCharacteristic,
    notification_source: GattCharacteristic,
    data_source: GattCharacteristic,
    ns_token: i64,
    ds_token: i64,
    services_changed_token: i64,
    mtu: u16,
}

impl AncsClient {
    /// AMS rides on this session, so there is only one connection to the phone.
    pub fn session(&self) -> &GattSession {
        &self.session
    }

    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    /// `session` must be acquired with maintain-connection before discovery, or
    /// discovery races a link teardown (0x800704C7); `None` on rediscovery. `service`: the ANCS
    /// service the connection probe already found, so it is not looked up again.
    pub async fn discover_and_subscribe(
        device: BluetoothLEDevice,
        session: Option<GattSession>,
        service: Option<GattDeviceService>,
        tx: tokio::sync::mpsc::UnboundedSender<Notify>,
        services_changed_tx: tokio::sync::mpsc::UnboundedSender<()>,
        discover_timeout: Duration,
    ) -> AppResult<Self> {
        let ancs_uuid = GUID::from_u128(uuid::ANCS_SERVICE);

        let session = match session {
            Some(s) => s,
            None => {
                crate::devices::maintained_session(&device, false)?
            }
        };
        let mtu = session.MaxPduSize().unwrap_or(23);

        let service = match service {
            Some(s) => s,
            None => Self::discover_service(&device, ancs_uuid, discover_timeout).await?,
        };
        super::timing::mark("ANCS service");

        // one lookup for all three, cache first; the per-characteristic retry is the fallback
        let [cp, ns, ds] = Self::all_characteristics(&service).await?;
        // iOS can expose the service before its characteristics are readable (status 3)
        let control_point = match cp {
            Some(c) => c,
            None => Self::find_characteristic(&service, uuid::CONTROL_POINT, "Control Point", discover_timeout).await?,
        };
        let notification_source = match ns {
            Some(c) => c,
            None => Self::find_characteristic(&service, uuid::NOTIFICATION_SOURCE, "Notification Source", discover_timeout).await?,
        };
        let data_source = match ds {
            Some(c) => c,
            None => Self::find_characteristic(&service, uuid::DATA_SOURCE, "Data Source", discover_timeout).await?,
        };
        super::timing::mark("ANCS characteristics");

        // both CCCD writes on the air together
        let ns_sub = Self::start_subscribe(&notification_source, Source::NotificationSource, tx.clone())?;
        let ds_sub = Self::start_subscribe(&data_source, Source::DataSource, tx);
        let ds_sub = match ds_sub {
            Ok(s) => s,
            Err(e) => {
                let _ = notification_source.RemoveValueChanged(ns_sub.0);
                return Err(e);
            }
        };
        let (ns_res, ds_res) = tokio::join!(
            Self::finish_subscribe(&notification_source, ns_sub),
            Self::finish_subscribe(&data_source, ds_sub),
        );
        let (ns_token, ds_token) = match (ns_res, ds_res) {
            (Ok(n), Ok(d)) => (n, d),
            (Ok(n), Err(e)) => {
                let _ = notification_source.RemoveValueChanged(n);
                return Err(e);
            }
            (Err(e), Ok(d)) => {
                let _ = data_source.RemoveValueChanged(d);
                return Err(e);
            }
            (Err(e), Err(_)) => return Err(e),
        };
        super::timing::mark("CCCD writes");

        // Service Changed: rediscover (handles may be stale), not a disconnect
        let sc_tx = services_changed_tx;
        let services_changed_token =
            device.GattServicesChanged(&TypedEventHandler::<
                BluetoothLEDevice,
                windows::core::IInspectable,
            >::new(move |_sender, _args| {
                let _ = sc_tx.send(());
                Ok(())
            }))?;

        Ok(AncsClient {
            device,
            session,
            control_point,
            notification_source,
            data_source,
            ns_token,
            ds_token,
            services_changed_token,
            mtu,
        })
    }

    async fn discover_service(
        device: &BluetoothLEDevice,
        ancs_uuid: GUID,
        timeout: Duration,
    ) -> AppResult<GattDeviceService> {
        // Windows' cache answers without air traffic; a fresh read only when it has nothing
        for mode in [BluetoothCacheMode::Cached, BluetoothCacheMode::Uncached] {
            let op = match device.GetGattServicesForUuidWithCacheModeAsync(ancs_uuid, mode) {
                Ok(op) => op,
                Err(_) => continue,
            };
            // a hang is no answer: the retry loop below has the same bound
            if let Ok(result) = within(op, OP_LIMIT, "ANCS service discovery").await {
                match result.Status()? {
                    GattCommunicationStatus::Success => {
                        let services = result.Services()?;
                        if services.Size()? > 0 {
                            return Ok(services.GetAt(0)?);
                        }
                    }
                    GattCommunicationStatus::AccessDenied => {
                        return Err(AppError::Bluetooth(
                            "ATT access denied discovering ANCS (security error)".into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut last_err: Option<AppError> = None;
        loop {
            match device.GetGattServicesForUuidAsync(ancs_uuid) {
                Ok(op) => match within(op, OP_LIMIT, "ANCS service discovery").await {
                    Ok(result) => {
                        let status = result.Status()?;
                        if status == GattCommunicationStatus::Success {
                            let services = result.Services()?;
                            if services.Size()? > 0 {
                                return Ok(services.GetAt(0)?);
                            }
                        } else if status == GattCommunicationStatus::AccessDenied {
                            return Err(AppError::Bluetooth(
                                "ATT access denied discovering ANCS (security error)".into(),
                            ));
                        }
                    }
                    Err(e) => last_err = Some(e),
                },
                Err(e) => last_err = Some(e.into()),
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(last_err.unwrap_or_else(|| {
                    AppError::Bluetooth("ANCS service not found within discovery window".into())
                }));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn find_characteristic(
        service: &GattDeviceService,
        char_uuid: u128,
        name: &str,
        timeout: Duration,
    ) -> AppResult<GattCharacteristic> {
        let deadline = tokio::time::Instant::now() + timeout;
        let uuid = GUID::from_u128(char_uuid);
        loop {
            let res = match service.GetCharacteristicsForUuidAsync(uuid) {
                Ok(op) => within(op, OP_LIMIT, &format!("{name} characteristic lookup")).await,
                Err(e) => Err(e.into()),
            };
            match res {
                Ok(result) => {
                    let status = result.Status()?;
                    if status == GattCommunicationStatus::Success {
                        let chars = result.Characteristics()?;
                        if chars.Size()? > 0 {
                            return Ok(chars.GetAt(0)?);
                        }
                    } else if status == GattCommunicationStatus::AccessDenied {
                        return Err(AppError::Bluetooth(format!(
                            "ATT access denied reading {name} characteristic (security error)"
                        )));
                    }
                }
                Err(e) => {
                    if is_timed_out(&e.to_string()) || tokio::time::Instant::now() >= deadline {
                        return Err(e);
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(AppError::Bluetooth(format!(
                    "{name} characteristic not readable within discovery window"
                )));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// Control Point, Notification Source and Data Source in one lookup (cache, then the phone);
    /// any missing one is `None`. `Err` only when the phone did not answer at all: the link is
    /// stuck, and a fresh connection does better than more requests on it.
    async fn all_characteristics(service: &GattDeviceService) -> AppResult<[Option<GattCharacteristic>; 3]> {
        let want = [uuid::CONTROL_POINT, uuid::NOTIFICATION_SOURCE, uuid::DATA_SOURCE].map(GUID::from_u128);
        let mut found: [Option<GattCharacteristic>; 3] = [None, None, None];
        for mode in [BluetoothCacheMode::Cached, BluetoothCacheMode::Uncached] {
            let Ok(op) = service.GetCharacteristicsWithCacheModeAsync(mode) else {
                continue;
            };
            // this request hung after a fresh bond
            let result = match within(op, OP_LIMIT, "ANCS characteristics").await {
                Ok(r) => r,
                Err(e) if is_timed_out(&e.to_string()) => return Err(e),
                Err(_) => continue,
            };
            if result.Status() != Ok(GattCommunicationStatus::Success) {
                continue;
            }
            if let Ok(chars) = result.Characteristics() {
                for c in (0..chars.Size().unwrap_or(0)).filter_map(|i| chars.GetAt(i).ok()) {
                    if let Ok(u) = c.Uuid() {
                        if let Some(i) = want.iter().position(|w| *w == u) {
                            found[i].get_or_insert(c);
                        }
                    }
                }
            }
            if found.iter().all(Option::is_some) {
                break;
            }
        }
        Ok(found)
    }

    /// Hooks the value handler and puts the CCCD write on the air; [`Self::finish_subscribe`]
    /// waits for it.
    fn start_subscribe(
        characteristic: &GattCharacteristic,
        source: Source,
        tx: tokio::sync::mpsc::UnboundedSender<Notify>,
    ) -> AppResult<(i64, windows_future::IAsyncOperation<GattWriteResult>)> {
        let handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_sender, args: Ref<GattValueChangedEventArgs>| {
                if let Ok(args) = args.ok() {
                    let at = std::time::Instant::now();
                    if let Ok(buffer) = args.CharacteristicValue() {
                        if let Ok(bytes) = bytes_from_buffer(&buffer) {
                            // receiver gone means shutdown
                            let _ = tx.send(Notify { source, bytes, at });
                        }
                    }
                }
                Ok(())
            },
        );
        let token = characteristic.ValueChanged(&handler)?;

        // with the result: its ATT error says whether the phone still has the bond
        match characteristic.WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
            GattClientCharacteristicConfigurationDescriptorValue::Notify,
        ) {
            Ok(op) => Ok((token, op)),
            Err(e) => {
                let _ = characteristic.RemoveValueChanged(token);
                Err(e.into())
            }
        }
    }

    async fn finish_subscribe(
        characteristic: &GattCharacteristic,
        (token, op): (i64, windows_future::IAsyncOperation<GattWriteResult>),
    ) -> AppResult<i64> {
        let result = match within(op, OP_LIMIT, "enabling notifications").await {
            Ok(r) => r,
            Err(e) => {
                let _ = characteristic.RemoveValueChanged(token);
                return Err(e);
            }
        };
        let status = match result.Status() {
            Ok(s) => s,
            Err(e) => {
                let _ = characteristic.RemoveValueChanged(token);
                return Err(e.into());
            }
        };
        if status != GattCommunicationStatus::Success {
            let _ = characteristic.RemoveValueChanged(token);
            let proto = result.ProtocolError().ok().and_then(|r| r.Value().ok());
            if let Some(code) = proto.filter(|c| crate::nobond::att_code(*c)) {
                let what = if code == 0x05 { "authentication" } else { "encryption" };
                return Err(AppError::Bluetooth(format!(
                    "security error: insufficient {what} enabling notifications, ATT 0x{code:02X} ({})",
                    crate::nobond::MARK
                )));
            }
            if status == GattCommunicationStatus::AccessDenied {
                return Err(AppError::Bluetooth(
                    "ATT access denied enabling notifications (security error)".into(),
                ));
            }
            return Err(AppError::Bluetooth(match proto {
                Some(code) => format!("failed to enable notifications (status {status:?}, ATT 0x{code:02X})"),
                None => format!("failed to enable notifications (status {status:?})"),
            }));
        }
        Ok(token)
    }

    /// The response arrives later on Data Source; the engine correlates it.
    pub async fn write_control_point(&self, command: &[u8]) -> AppResult<()> {
        self.start_control_point_write(command)?.finish()
    }

    /// Hands the write to the Bluetooth stack and returns at once; [`ControlPointWrite::finish`]
    /// waits for the phone's write response. Lets the caller show a toast while the request is
    /// on the air.
    pub fn start_control_point_write(&self, command: &[u8]) -> AppResult<ControlPointWrite> {
        let buffer = buffer_from_bytes(command)?;
        Ok(ControlPointWrite(self.control_point.WriteValueWithResultAsync(&buffer)?))
    }

    pub fn teardown(&self) {
        let _ = self.notification_source.RemoveValueChanged(self.ns_token);
        let _ = self.data_source.RemoveValueChanged(self.ds_token);
        let _ = self
            .device
            .RemoveGattServicesChanged(self.services_changed_token);
    }
}

/// A Control Point write in flight.
pub struct ControlPointWrite(
    windows_future::IAsyncOperation<
        windows::Devices::Bluetooth::GenericAttributeProfile::GattWriteResult,
    >,
);

impl ControlPointWrite {
    /// Blocks until the phone answered the write.
    pub fn finish(self) -> AppResult<()> {
        let status = self.0.join()?;
        let comm = status.Status()?;
        if comm == GattCommunicationStatus::Success {
            Ok(())
        } else if comm == GattCommunicationStatus::AccessDenied {
            Err(AppError::Bluetooth(
                "ATT access denied writing Control Point (security error)".into(),
            ))
        } else if comm == GattCommunicationStatus::Unreachable {
            // the driver matches "unreachable" to reconnect
            Err(AppError::Bluetooth(
                "Control Point write failed: phone unreachable".into(),
            ))
        } else {
            let proto = status.ProtocolError().ok().and_then(|r| r.Value().ok());
            match proto {
                Some(code) => {
                    // the engine matches on the raw code in the message
                    let named = super::ancs_ids::AncsError::from_att_code(code).name();
                    Err(AppError::Bluetooth(format!(
                        "Control Point write protocol error 0x{code:02X} ({named})"
                    )))
                }
                None => Err(AppError::Bluetooth(format!(
                    "Control Point write failed (status {comm:?})"
                ))),
            }
        }
    }

}

impl Drop for AncsClient {
    fn drop(&mut self) {
        self.teardown();
    }
}
