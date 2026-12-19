//! WinRT GATT server: HID Service (HOGP), Device Information, Battery, advertising, notify.
//! Blocking; must run on an MTA thread. The advertised name comes from the system, not `device_name`.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;
use windows::core::{IInspectable, GUID};
use windows::Devices::Bluetooth::BluetoothError;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters,
    GattLocalDescriptorParameters, GattLocalService, GattProtectionLevel,
    GattReadRequestedEventArgs, GattServiceProvider, GattServiceProviderAdvertisingParameters,
    GattWriteRequestedEventArgs,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};

use super::link::LinkCmd;
use super::GattEvent;
use crate::hid::error::{BleHidError, Result};
use crate::hid::report_map;
use crate::hid::usage::*;
use crate::hid::{EncodedReport, GattConfig};

/// Base Bluetooth UUID: 0000xxxx-0000-1000-8000-00805F9B34FB.
fn uuid16(x: u16) -> GUID {
    GUID::from_values(x as u32, 0x0000, 0x1000, [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB])
}

fn to_ibuffer(bytes: &[u8]) -> Result<IBuffer> {
    Ok(crate::com::buffer_from_bytes(bytes)?)
}

/// windows::core::Result variant for use inside event-handler closures.
fn to_ibuffer_core(bytes: &[u8]) -> windows::core::Result<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    writer.DetachBuffer()
}

const PROP_READ: GattCharacteristicProperties = GattCharacteristicProperties::Read;
const PROP_NOTIFY: GattCharacteristicProperties = GattCharacteristicProperties::Notify;
const PROP_WRITE_NR: GattCharacteristicProperties = GattCharacteristicProperties::WriteWithoutResponse;
const PROP_WRITE: GattCharacteristicProperties = GattCharacteristicProperties::Write;

/// Lives entirely on one WinRT thread.
pub struct GattServer {
    hid_provider: GattServiceProvider,
    dis_provider: Option<GattServiceProvider>,
    battery_provider: Option<GattServiceProvider>,

    keyboard_report: GattLocalCharacteristic,
    /// None for a keyboard-only accessory (`GattConfig::mouse` off).
    mouse_report: Option<GattLocalCharacteristic>,
    consumer_report: Option<GattLocalCharacteristic>,
    battery_level: Option<GattLocalCharacteristic>,
    _mouse_feature: Option<GattLocalCharacteristic>,
}

impl GattServer {
    pub fn start(
        config: &GattConfig,
        report_map: &[u8],
        events: UnboundedSender<GattEvent>,
        link_tx: Option<std_mpsc::Sender<LinkCmd>>,
    ) -> Result<Self> {
        let hid_provider = create_provider(UUID_HID_SERVICE)?;
        let hid = hid_provider.Service()?;

        // HID Information: bcdHID=0x0101, country=0, flags=0x02 (NormallyConnectable)
        create_char_read_logged(
            &hid,
            UUID_HID_INFORMATION,
            PROP_READ,
            GattProtectionLevel::Plain,
            vec![0x01, 0x01, 0x00, 0x02],
            "HID Information",
        )?;
        create_char_read_logged(
            &hid,
            UUID_REPORT_MAP,
            PROP_READ,
            GattProtectionLevel::Plain,
            report_map.to_vec(),
            "Report Map",
        )?;
        let ctrl = create_static_char(&hid, UUID_HID_CONTROL_POINT, PROP_WRITE_NR, &[0x00])?;
        register_write_sink(&ctrl, "HID Control Point")?;
        // starts in report protocol; the host may write boot
        let proto = create_char_read_logged(
            &hid,
            UUID_PROTOCOL_MODE,
            PROP_READ | PROP_WRITE_NR,
            GattProtectionLevel::Plain,
            vec![0x01],
            "Protocol Mode",
        )?;
        register_write_sink(&proto, "Protocol Mode")?;

        // encrypted: HOGP needs a bonded link, iOS refuses HID otherwise
        let keyboard_report =
            create_report_char(&hid, REPORT_ID_KEYBOARD, &[0u8; report_map::KEYBOARD_REPORT_LEN])?;
        let mouse_report = if config.mouse {
            Some(create_report_char(&hid, REPORT_ID_MOUSE, &[0u8; report_map::MOUSE_REPORT_LEN])?)
        } else {
            None
        };
        // the LED output report the map declares on ID 1: HOGP wants a Report characteristic for
        // every report in the map, and iOS writes Caps Lock state here when it takes a keyboard
        create_output_report_char(&hid, REPORT_ID_KEYBOARD)?;
        let consumer_report = if config.consumer {
            Some(create_report_char(&hid, REPORT_ID_CONSUMER, &[0u8; report_map::CONSUMER_REPORT_LEN])?)
        } else {
            None
        };

        let resolution = Arc::new(AtomicU8::new(config.initial_resolution));
        let mouse_feature = if config.mouse && config.hires_scroll {
            Some(create_feature_char(&hid, REPORT_ID_MOUSE, resolution.clone(), events.clone())?)
        } else {
            None
        };

        // Boot reports for boot-protocol hosts (TVs / BIOS).
        let boot_kbd = create_char(
            &hid,
            UUID_BOOT_KEYBOARD_INPUT,
            PROP_READ | PROP_NOTIFY,
            GattProtectionLevel::EncryptionRequired,
            Some(&[0u8; report_map::BOOT_KEYBOARD_REPORT_LEN]),
        )?;
        let boot_kbd_out = create_char(
            &hid,
            UUID_BOOT_KEYBOARD_OUTPUT,
            PROP_READ | PROP_WRITE_NR,
            GattProtectionLevel::EncryptionRequired,
            Some(&[0u8]),
        )?;
        register_write_sink(&boot_kbd_out, "Boot Keyboard Output")?;
        let mut watched: Vec<(&'static str, GattLocalCharacteristic)> = vec![("keyboard", keyboard_report.clone())];
        if let Some(m) = &mouse_report {
            watched.push(("mouse", m.clone()));
        }
        watched.push(("boot-keyboard", boot_kbd.clone()));
        if config.mouse {
            let boot_mouse = create_char(
                &hid,
                UUID_BOOT_MOUSE_INPUT,
                PROP_READ | PROP_NOTIFY,
                GattProtectionLevel::EncryptionRequired,
                Some(&[0u8; report_map::BOOT_MOUSE_REPORT_LEN]),
            )?;
            watched.push(("boot-mouse", boot_mouse));
        }
        if let Some(c) = &consumer_report {
            watched.push(("consumer", c.clone()));
        }
        register_subscribe_watch_all(&watched, events, link_tx, resolution, config.initial_resolution)?;
        crate::hid_diag!(
            "gatt: HID service up: report map {} bytes, keyboard in+out (id {REPORT_ID_KEYBOARD}), mouse {} (id {REPORT_ID_MOUSE}), consumer {}, boot keyboard{}",
            report_map.len(),
            config.mouse,
            config.consumer,
            if config.mouse { " and mouse" } else { "" }
        );

        // DIS and Battery are best effort: Windows may reserve them (DisabledByPolicy)
        let dis_provider = match build_dis(config) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("Device Information Service unavailable ({e}); continuing without it (Windows publishes a system DIS)");
                None
            }
        };

        let (battery_provider, battery_level) = match build_battery(config) {
            Ok((p, level)) => (Some(p), Some(level)),
            Err(e) => {
                tracing::warn!("Battery Service unavailable ({e}); continuing without it");
                (None, None)
            }
        };

        start_advertising(&hid_provider, true)?;
        if let Some(p) = &dis_provider {
            let _ = start_advertising(p, false);
        }
        if let Some(p) = &battery_provider {
            let _ = start_advertising(p, false);
        }
        tracing::info!("GATT HID server advertising (service 0x1812); waiting for a central to connect + subscribe");

        Ok(Self {
            hid_provider,
            dis_provider,
            battery_provider,
            keyboard_report,
            mouse_report,
            consumer_report,
            battery_level,
            _mouse_feature: mouse_feature,
        })
    }

    pub fn notify(&self, report: &EncodedReport) -> Result<()> {
        let ch = match report.report_id {
            REPORT_ID_KEYBOARD => &self.keyboard_report,
            REPORT_ID_MOUSE => match &self.mouse_report {
                Some(c) => c,
                None => return Ok(()),
            },
            REPORT_ID_CONSUMER => match &self.consumer_report {
                Some(c) => c,
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        let buf = to_ibuffer(&report.payload)?;
        let results = ch.NotifyValueAsync(&buf)?.join()?;
        // consumer reports too: volume and media keys are the ones the phone acts on by itself
        let kind = match report.report_id {
            REPORT_ID_KEYBOARD => Some("key"),
            REPORT_ID_CONSUMER => Some("consumer"),
            _ => None,
        };
        if let Some(kind) = kind.filter(|_| super::super::diag::enabled()) {
            let subs = ch.SubscribedClients().and_then(|v| v.Size()).unwrap_or(0);
            let mut outcome = Vec::new();
            for r in results {
                let status = r.Status().map(|s| format!("{s:?}")).unwrap_or_else(|e| e.to_string());
                match r.ProtocolError().and_then(|p| p.Value()) {
                    Ok(p) => outcome.push(format!("{status} (protocol error {p:#04x})")),
                    Err(_) => outcome.push(status),
                }
            }
            super::super::diag::log(format!(
                "{kind} report {:02x?} -> {subs} subscriber(s): [{}]",
                report.payload,
                outcome.join(", ")
            ));
        }
        Ok(())
    }

    /// No-op if the Battery Service could not be published.
    pub fn set_battery(&self, level: u8) -> Result<()> {
        if let Some(ch) = &self.battery_level {
            let buf = to_ibuffer(&[level.min(100)])?;
            ch.NotifyValueAsync(&buf)?.join()?;
        }
        Ok(())
    }

    pub fn stop(&self) {
        let _ = self.hid_provider.StopAdvertising();
        if let Some(p) = &self.dis_provider {
            let _ = p.StopAdvertising();
        }
        if let Some(p) = &self.battery_provider {
            let _ = p.StopAdvertising();
        }
    }
}

fn build_dis(config: &GattConfig) -> Result<GattServiceProvider> {
    let dis_provider = create_provider(UUID_DEVICE_INFORMATION_SERVICE)?;
    let dis = dis_provider.Service()?;
    let mut pnp = Vec::with_capacity(7);
    pnp.push(0x02u8); // USB Implementer's Forum
    pnp.extend_from_slice(&config.vid.to_le_bytes());
    pnp.extend_from_slice(&config.pid.to_le_bytes());
    pnp.extend_from_slice(&config.version.to_le_bytes());
    create_static_char(&dis, UUID_PNP_ID, PROP_READ, &pnp)?;
    create_static_char(&dis, UUID_MANUFACTURER_NAME, PROP_READ, b"blehid")?;
    create_static_char(&dis, UUID_MODEL_NUMBER, PROP_READ, b"blehid-forwarder")?;
    Ok(dis_provider)
}

fn build_battery(config: &GattConfig) -> Result<(GattServiceProvider, GattLocalCharacteristic)> {
    let battery_provider = create_provider(UUID_BATTERY_SERVICE)?;
    let bat = battery_provider.Service()?;
    let battery_level = create_char(
        &bat,
        UUID_BATTERY_LEVEL,
        PROP_READ | PROP_NOTIFY,
        GattProtectionLevel::Plain,
        Some(&[config.battery_level.min(100)]),
    )?;
    Ok((battery_provider, battery_level))
}

fn create_provider(service_uuid: u16) -> Result<GattServiceProvider> {
    let result = GattServiceProvider::CreateAsync(uuid16(service_uuid))?.join()?;
    if result.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!(
            "CreateAsync(service {service_uuid:#06x}) -> {:?}",
            result.Error()?
        )));
    }
    Ok(result.ServiceProvider()?)
}

fn create_char(
    service: &GattLocalService,
    uuid: u16,
    props: GattCharacteristicProperties,
    read_protection: GattProtectionLevel,
    static_value: Option<&[u8]>,
) -> Result<GattLocalCharacteristic> {
    let params = GattLocalCharacteristicParameters::new()?;
    params.SetCharacteristicProperties(props)?;
    params.SetReadProtectionLevel(read_protection)?;
    if let Some(v) = static_value {
        params.SetStaticValue(&to_ibuffer(v)?)?;
    }
    let result = service.CreateCharacteristicAsync(uuid16(uuid), &params)?.join()?;
    if result.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!(
            "CreateCharacteristicAsync({uuid:#06x}) -> {:?}",
            result.Error()?
        )));
    }
    Ok(result.Characteristic()?)
}

fn create_static_char(
    service: &GattLocalService,
    uuid: u16,
    props: GattCharacteristicProperties,
    value: &[u8],
) -> Result<GattLocalCharacteristic> {
    create_char(service, uuid, props, GattProtectionLevel::Plain, Some(value))
}

/// No static value: reads go through a logged handler so a host's HID discovery shows at `-vv`.
fn create_char_read_logged(
    service: &GattLocalService,
    uuid: u16,
    props: GattCharacteristicProperties,
    read_protection: GattProtectionLevel,
    value: Vec<u8>,
    label: &'static str,
) -> Result<GattLocalCharacteristic> {
    let params = GattLocalCharacteristicParameters::new()?;
    params.SetCharacteristicProperties(props)?;
    params.SetReadProtectionLevel(read_protection)?;
    let result = service.CreateCharacteristicAsync(uuid16(uuid), &params)?.join()?;
    if result.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!(
            "CreateCharacteristicAsync({uuid:#06x}) -> {:?}",
            result.Error()?
        )));
    }
    let ch = result.Characteristic()?;
    ch.ReadRequested(&TypedEventHandler::new(
        move |_sender: windows::core::Ref<'_, GattLocalCharacteristic>,
              args: windows::core::Ref<'_, GattReadRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let deferral = args.GetDeferral();
                if let Ok(req) = args.GetRequestAsync()?.join() {
                    let offset = req.Offset().unwrap_or(0) as usize;
                    let slice: &[u8] = if offset < value.len() { &value[offset..] } else { &[] };
                    tracing::info!("[GATT] READ  {label} (offset {offset}, {} bytes) \u{2190} host is discovering our HID service", slice.len());
                    crate::hid_diag!("gatt: host read {label} (offset {offset}, {} bytes)", slice.len());
                    let buf = to_ibuffer_core(slice)?;
                    let _ = req.RespondWithValue(&buf);
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        },
    ))?;
    Ok(ch)
}

/// Input Report with a Report Reference [id, Input]. The stack adds the CCCD; never create it.
fn create_report_char(
    service: &GattLocalService,
    report_id: u8,
    initial: &[u8],
) -> Result<GattLocalCharacteristic> {
    let ch = create_char(
        service,
        UUID_REPORT,
        PROP_READ | PROP_NOTIFY,
        GattProtectionLevel::EncryptionRequired,
        Some(initial),
    )?;

    let dp = GattLocalDescriptorParameters::new()?;
    dp.SetStaticValue(&to_ibuffer(&[report_id, REPORT_TYPE_INPUT])?)?;
    let dres = ch.CreateDescriptorAsync(uuid16(UUID_REPORT_REFERENCE), &dp)?.join()?;
    if dres.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!(
            "report-reference descriptor -> {:?}",
            dres.Error()?
        )));
    }
    Ok(ch)
}

/// Output Report [id, Output]: encrypted read and write (with and without response).
fn create_output_report_char(service: &GattLocalService, report_id: u8) -> Result<GattLocalCharacteristic> {
    let params = GattLocalCharacteristicParameters::new()?;
    params.SetCharacteristicProperties(PROP_READ | PROP_WRITE | PROP_WRITE_NR)?;
    params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    params.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    let result = service.CreateCharacteristicAsync(uuid16(UUID_REPORT), &params)?.join()?;
    if result.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!("output report -> {:?}", result.Error()?)));
    }
    let ch = result.Characteristic()?;
    let dp = GattLocalDescriptorParameters::new()?;
    dp.SetStaticValue(&to_ibuffer(&[report_id, REPORT_TYPE_OUTPUT])?)?;
    let dres = ch.CreateDescriptorAsync(uuid16(UUID_REPORT_REFERENCE), &dp)?.join()?;
    if dres.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!("output report reference -> {:?}", dres.Error()?)));
    }
    // the LEDs: nothing lights here, the value is only kept for the host to read back
    let leds = Arc::new(AtomicU8::new(0));
    let read_leds = leds.clone();
    ch.ReadRequested(&TypedEventHandler::new(
        move |_sender: windows::core::Ref<'_, GattLocalCharacteristic>,
              args: windows::core::Ref<'_, GattReadRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let deferral = args.GetDeferral();
                if let Ok(req) = args.GetRequestAsync()?.join() {
                    let _ = req.RespondWithValue(&to_ibuffer_core(&[read_leds.load(Ordering::Relaxed)])?);
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        },
    ))?;
    ch.WriteRequested(&TypedEventHandler::new(
        move |_sender: windows::core::Ref<'_, GattLocalCharacteristic>,
              args: windows::core::Ref<'_, GattWriteRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let deferral = args.GetDeferral();
                if let Ok(req) = args.GetRequestAsync()?.join() {
                    let byte = req
                        .Value()
                        .and_then(|b| DataReader::FromBuffer(&b))
                        .and_then(|r| r.ReadByte())
                        .unwrap_or(0);
                    leds.store(byte, Ordering::Relaxed);
                    tracing::info!("[GATT] WRITE keyboard LEDs = {byte:#04x}");
                    crate::hid_diag!("gatt: host wrote keyboard LED output report {byte:#04x} (the host treats us as a keyboard)");
                    // answered for both write kinds; the stack ignores it for write without response
                    let _ = req.Respond();
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        },
    ))?;
    Ok(ch)
}

/// Feature Report [id, Feature]: encrypted one-byte read and write; writes go to the coordinator.
fn create_feature_char(
    service: &GattLocalService,
    report_id: u8,
    value: Arc<AtomicU8>,
    events: UnboundedSender<GattEvent>,
) -> Result<GattLocalCharacteristic> {
    let params = GattLocalCharacteristicParameters::new()?;
    params.SetCharacteristicProperties(PROP_READ | PROP_WRITE)?;
    params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    params.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    let result = service.CreateCharacteristicAsync(uuid16(UUID_REPORT), &params)?.join()?;
    if result.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!("feature report -> {:?}", result.Error()?)));
    }
    let ch = result.Characteristic()?;

    let dp = GattLocalDescriptorParameters::new()?;
    dp.SetStaticValue(&to_ibuffer(&[report_id, REPORT_TYPE_FEATURE])?)?;
    let dres = ch.CreateDescriptorAsync(uuid16(UUID_REPORT_REFERENCE), &dp)?.join()?;
    if dres.Error()? != BluetoothError::Success {
        return Err(BleHidError::Gatt(format!("feature report reference -> {:?}", dres.Error()?)));
    }

    let read_value = value.clone();
    ch.ReadRequested(&TypedEventHandler::new(
        move |_sender: windows::core::Ref<'_, GattLocalCharacteristic>,
              args: windows::core::Ref<'_, GattReadRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let deferral = args.GetDeferral();
                if let Ok(req) = args.GetRequestAsync()?.join() {
                    let v = read_value.load(Ordering::Relaxed);
                    tracing::info!("[GATT] READ  scroll resolution feature = {v:#04x}");
                    let _ = req.RespondWithValue(&to_ibuffer_core(&[v])?);
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        },
    ))?;
    ch.WriteRequested(&TypedEventHandler::new(
        move |_sender: windows::core::Ref<'_, GattLocalCharacteristic>,
              args: windows::core::Ref<'_, GattWriteRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let deferral = args.GetDeferral();
                if let Ok(req) = args.GetRequestAsync()?.join() {
                    let byte = req
                        .Value()
                        .and_then(|b| DataReader::FromBuffer(&b))
                        .and_then(|r| r.ReadByte())
                        .unwrap_or(0);
                    value.store(byte, Ordering::Relaxed);
                    tracing::info!("[GATT] WRITE scroll resolution feature = {byte:#04x}");
                    let _ = events.send(GattEvent::ScrollResolution {
                        wheel: byte & 0b0011 != 0,
                        pan: byte & 0b1100 != 0,
                    });
                    let _ = req.Respond();
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        },
    ))?;
    Ok(ch)
}

fn start_advertising(provider: &GattServiceProvider, discoverable: bool) -> Result<()> {
    let params = GattServiceProviderAdvertisingParameters::new()?;
    params.SetIsConnectable(true)?;
    params.SetIsDiscoverable(discoverable)?;
    provider.StartAdvertisingWithParameters(&params)?;
    Ok(())
}

/// Accepts and logs writes (Protocol Mode, HID Control Point, boot keyboard LEDs).
fn register_write_sink(ch: &GattLocalCharacteristic, label: &'static str) -> Result<()> {
    ch.WriteRequested(&TypedEventHandler::new(
        move |_sender: windows::core::Ref<'_, GattLocalCharacteristic>,
              args: windows::core::Ref<'_, GattWriteRequestedEventArgs>|
              -> windows::core::Result<()> {
            if let Some(args) = args.as_ref() {
                let deferral = args.GetDeferral();
                if let Ok(req) = args.GetRequestAsync()?.join() {
                    tracing::info!("[GATT] WRITE {label} \u{2190} host wrote (HID setup in progress)");
                    if super::super::diag::enabled() {
                        let bytes = req
                            .Value()
                            .and_then(|b| {
                                let r = DataReader::FromBuffer(&b)?;
                                let mut v = vec![0u8; r.UnconsumedBufferLength()? as usize];
                                r.ReadBytes(&mut v)?;
                                Ok(v)
                            })
                            .unwrap_or_default();
                        super::super::diag::log(format!("gatt: host wrote {label} {bytes:02x?}"));
                    }
                    // a write with response that is never answered stalls the host's setup
                    let _ = req.Respond();
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        },
    ))?;
    Ok(())
}

/// On any subscription change: log it, tell the link tuner, send the total to the coordinator.
fn register_subscribe_watch_all(
    watched: &[(&'static str, GattLocalCharacteristic)],
    events: UnboundedSender<GattEvent>,
    link_tx: Option<std_mpsc::Sender<LinkCmd>>,
    resolution: Arc<AtomicU8>,
    initial: u8,
) -> Result<()> {
    for (label, ch) in watched {
        let all: Vec<GattLocalCharacteristic> = watched.iter().map(|(_, c)| c.clone()).collect();
        let events = events.clone();
        let link_tx = link_tx.clone();
        let resolution = resolution.clone();
        let label = *label;
        ch.SubscribedClientsChanged(&TypedEventHandler::new(
            move |sender: windows::core::Ref<'_, GattLocalCharacteristic>,
                  _args: windows::core::Ref<'_, IInspectable>|
                  -> windows::core::Result<()> {
                let this = sender
                    .as_ref()
                    .and_then(|c| c.SubscribedClients().ok())
                    .and_then(|v| v.Size().ok())
                    .unwrap_or(0);
                let total: u32 = all
                    .iter()
                    .map(|c| c.SubscribedClients().and_then(|v| v.Size()).unwrap_or(0))
                    .sum();
                tracing::info!(
                    "[GATT] SUBSCRIBE change on '{label}': this report has {this} subscriber(s), total {total} \u{2192} host {} notifications",
                    if this > 0 { "ENABLED" } else { "disabled" }
                );
                crate::hid_diag!("gatt: subscription on '{label}': {this} subscriber(s), {total} over all input reports");
                if total == 0 {
                    // The host sets the multiplier again on its next connection.
                    resolution.store(initial, Ordering::Relaxed);
                }
                if let Some(tx) = &link_tx {
                    let _ = tx.send(LinkCmd::Clients(client_ids(&all)));
                }
                let _ = events.send(GattEvent::SubscribersChanged(total as usize));
                Ok(())
            },
        ))?;
    }
    Ok(())
}

/// Device ids of every central subscribed to any of `chars`, without repeats.
fn client_ids(chars: &[GattLocalCharacteristic]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for c in chars {
        let Ok(clients) = c.SubscribedClients() else { continue };
        for client in clients {
            let id = client.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id());
            if let Ok(id) = id {
                let id = id.to_string_lossy();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}
