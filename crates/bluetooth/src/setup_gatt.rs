//! The PC's Tetherly pairing service, for the one Bluetooth pairing of setup. The PC is the
//! peripheral here and the iPhone app the central, like Phone Link: the app connects with
//! `CBConnectPeripheralOptionEnableTransportBridgingKey` (after the LE pairing iOS pages the PC's
//! BR/EDR side and brings up the classic profiles, keys derived by CTKD) and
//! `CBConnectPeripheralOptionRequiresANCS` (iOS asks for notification sharing right after the
//! pairing). The service sits in the system's one local GATT database with the HID service, so the
//! phone sees one device.
//!
//! Service `8B1F5A20-...`: token `...5A21` (write with response, plain: the code is checked
//! before any bond, a wrong one gets ATT error 0x80; a write that starts with `?` only asks
//! whether the code is this PC's, on a plain connection, and starts nothing) and info `...5A22` (read, encryption
//! required: the PC's version byte, its 6-byte address and name; the read the phone makes after
//! the token, which pairs if the PC's own pairing did not start first). Diagnostics, both plain:
//! status `...5A23` (notify; the phone subscribes first thing, so a subscription marks its
//! connection) and log `...5A24` (write: the phone's setup log lines, into the PC's log).
//!
//! Messages `...5A25` (plain, notify and write): setup's own channel both ways before any data
//! link exists, the same newline-terminated JSON lines as `_pair` on the data link. The PC
//! notifies its lines (progress, permission requests, the setup state), split into chunks of at
//! most the client's notification size; the phone writes its lines (hello, permission answers,
//! permission states, foreground) the same way, and the PC joins each device's chunks on `\n`.
//!
//! The advertising address is Windows' choice: `GattServiceProviderAdvertisingParameters` has no
//! address option (only connectable, discoverable and, on Windows 11, service data), and Windows
//! advertises from a random address. The identity the phone keeps is the one SMP distributes
//! (the adapter's public address), which is also the address Windows connects from as a central.

/// Service and characteristic UUIDs (the iPhone's `Setup.swift` has the same).
/// 16-bit (0xFFF0): Windows aborts every discoverable advertisement carrying a 128-bit service
/// UUID (probed: 128-bit Aborted, 16-bit Started), and only a discoverable one is seen by a phone
/// that never paired. The phone still checks the code, so other 0xFFF0 gadgets don't matter.
pub const SERVICE_UUID: &str = "0000FFF0-0000-1000-8000-00805F9B34FB";
pub const TOKEN_UUID: &str = "8B1F5A21-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const INFO_UUID: &str = "8B1F5A22-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const STATUS_UUID: &str = "8B1F5A23-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const LOG_UUID: &str = "8B1F5A24-6C2D-4E37-9A41-7D5E0C3B2F10";
pub const MESSAGE_UUID: &str = "8B1F5A25-6C2D-4E37-9A41-7D5E0C3B2F10";

/// A notification's payload when the client's size is not known (ATT MTU 23).
pub const MIN_CHUNK: usize = 20;
/// The largest chunk sent, whatever the client allows.
pub const MAX_CHUNK: usize = 244;

/// One line as the chunks of its notifications: the line plus `\n`, `size` bytes at most each.
pub fn chunks(line: &str, size: usize) -> Vec<Vec<u8>> {
    let size = size.clamp(MIN_CHUNK, MAX_CHUNK);
    let mut b = line.as_bytes().to_vec();
    b.push(b'\n');
    b.chunks(size).map(<[u8]>::to_vec).collect()
}

/// Adds one written chunk to a device's buffer and returns the lines it completed. A line that
/// grows past 64 KiB without its `\n` is dropped (a stray writer, not the app).
pub fn take_lines(buf: &mut Vec<u8>, chunk: &[u8]) -> Vec<String> {
    buf.extend_from_slice(chunk);
    let mut out = Vec::new();
    while let Some(i) = buf.iter().position(|b| *b == b'\n') {
        let line: Vec<u8> = buf.drain(..=i).collect();
        let text = String::from_utf8_lossy(&line[..line.len() - 1]).trim().to_string();
        if !text.is_empty() {
            out.push(text);
        }
    }
    if buf.len() > 64 * 1024 {
        buf.clear();
    }
    out
}

/// ATT application error for a wrong code.
pub const WRONG_TOKEN: u8 = 0x80;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    Ok,
    /// Another PC's code (32 hex digits, not ours).
    Wrong,
    Malformed,
}

/// Starts a token write that only checks the code: the phone asks before it connects with the
/// options that pair and prompt, so a code this PC no longer shows never makes a bond.
pub const CHECK_PREFIX: u8 = b'?';

/// A token write: the code checked, and whether it only asked ([`CHECK_PREFIX`]).
pub fn read_token_write(written: &[u8], ours: &str) -> (Token, bool) {
    match written.split_first() {
        Some((&CHECK_PREFIX, rest)) => (check_token(rest, ours), true),
        _ => (check_token(written, ours), false),
    }
}

/// The token write, against the code this PC shows.
pub fn check_token(written: &[u8], ours: &str) -> Token {
    let Ok(s) = std::str::from_utf8(written) else { return Token::Malformed };
    let s = s.trim();
    if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Token::Malformed;
    }
    if !ours.is_empty() && s.eq_ignore_ascii_case(ours) {
        Token::Ok
    } else {
        Token::Wrong
    }
}

/// The info value: version 1, the address most significant byte first (zeros when unknown), the
/// name in UTF-8.
pub fn info_value(addr: Option<u64>, name: &str) -> Vec<u8> {
    let mut v = vec![1u8];
    v.extend_from_slice(&addr.unwrap_or(0).to_be_bytes()[2..]);
    v.extend_from_slice(name.as_bytes());
    v
}

/// What the service saw. `device` is the Windows device id of the connected phone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupEvent {
    Token { device: String, ok: bool },
    /// A check of the code only ([`CHECK_PREFIX`]): nothing starts on it.
    TokenCheck { device: String, ok: bool },
    /// The encrypted read went through: the link is encrypted with a bond.
    InfoRead { device: String },
    /// Centrals subscribed to the status characteristic (the phone connected or left).
    Subscribers { devices: Vec<String> },
    /// The advertisement's status as Windows reports it.
    Advertising { status: String, error: String },
    /// A line of the phone's setup log.
    PhoneLog { device: String, line: String },
    /// Centrals subscribed to the message characteristic: who hears the PC's lines now.
    Listening { devices: Vec<String> },
    /// One whole line the phone wrote on the message characteristic.
    Message { device: String, line: String },
}

pub type Sink = std::sync::Arc<dyn Fn(SetupEvent) + Send + Sync>;

/// The bonded phone as Windows records it after the pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LePhone {
    pub address: u64,
    /// `BluetoothAddressType`: 0 public, 1 random.
    pub address_type: i32,
    pub name: String,
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use windows::core::GUID;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters, GattProtectionLevel,
        GattReadRequestedEventArgs, GattServiceProvider, GattServiceProviderAdvertisementStatus, GattServiceProviderAdvertisementStatusChangedEventArgs,
        GattServiceProviderAdvertisingParameters, GattWriteRequestedEventArgs,
    };
    use windows::Devices::Bluetooth::{BluetoothError, BluetoothLEDevice};
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::DataReader;

    fn guid(s: &str) -> GUID {
        GUID::from_u128(u128::from_str_radix(&s.replace('-', ""), 16).unwrap_or(0))
    }

    /// Runs the service on its own MTA thread until dropped.
    pub struct SetupServer {
        token: Arc<Mutex<String>>,
        listeners: Arc<std::sync::atomic::AtomicUsize>,
        cmd: Option<mpsc::Sender<Cmd>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl SetupServer {
        /// Publishes and advertises the service (connectable, discoverable). Fails when the radio
        /// is off or the adapter has no peripheral role.
        pub fn start(token: String, info: Vec<u8>, sink: Sink) -> Result<SetupServer, String> {
            let token = Arc::new(Mutex::new(token));
            let t = token.clone();
            let listeners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let l = listeners.clone();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
            let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
            let thread = std::thread::Builder::new()
                .name("bt-setup-gatt".into())
                .spawn(move || {
                    crate::com::ensure_mta();
                    match publish(t, info, l, sink.clone()) {
                        Ok((p, msg)) => {
                            let _ = ready_tx.send(Ok(()));
                            supervise(p, msg, cmd_rx, sink);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(SetupServer { token, listeners, cmd: Some(cmd_tx), thread: Some(thread) }),
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => Err("Bluetooth setup service did not start".into()),
            }
        }

        /// The pairing is made: stop advertising (the phone stays connected; HID advertises next).
        pub fn quiet(&self) {
            if let Some(c) = &self.cmd {
                let _ = c.send(Cmd::Quiet);
            }
        }

        /// Advertising again after [`quiet`](Self::quiet) (setup needs a phone to find it).
        pub fn loud(&self) {
            if let Some(c) = &self.cmd {
                let _ = c.send(Cmd::Loud);
            }
        }

        /// A new code on screen.
        pub fn set_token(&self, t: String) {
            *self.token.lock().unwrap_or_else(|e| e.into_inner()) = t;
        }

        /// One line to every phone subscribed to the message characteristic, in order after the
        /// lines before it. Nothing when none is.
        pub fn send(&self, line: String) {
            if let Some(c) = &self.cmd {
                let _ = c.send(Cmd::Send(line));
            }
        }

        /// Phones subscribed to the message characteristic now.
        pub fn listeners(&self) -> usize {
            self.listeners.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for SetupServer {
        fn drop(&mut self) {
            if let Some(c) = self.cmd.take() {
                let _ = c.send(Cmd::Stop);
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Hardware probe: which advertisement shapes Windows actually starts. Ignored by default.
    #[cfg(test)]
    pub(crate) fn probe_advertising() -> Vec<(String, i32)> {
        let mut out = Vec::new();
        let try_one = |label: &str, uuid: &str, chars: bool, discoverable: bool| -> (String, i32) {
            crate::com::ensure_mta();
            let r = match GattServiceProvider::CreateAsync(guid(uuid)).and_then(|op| op.join()) {
                Ok(r) => r,
                Err(e) => return (format!("{label}: create {e}"), -2),
            };
            let Ok(p) = r.ServiceProvider() else { return (format!("{label}: no provider {:?}", r.Error()), -2) };
            if chars {
                let svc = p.Service().unwrap();
                let cp = GattLocalCharacteristicParameters::new().unwrap();
                cp.SetCharacteristicProperties(GattCharacteristicProperties::Read).unwrap();
                let _ = svc.CreateCharacteristicAsync(guid("8B1F5A21-6C2D-4E37-9A41-7D5E0C3B2F10"), &cp).and_then(|op| op.join());
            }
            let ap = GattServiceProviderAdvertisingParameters::new().unwrap();
            ap.SetIsConnectable(true).unwrap();
            ap.SetIsDiscoverable(discoverable).unwrap();
            let started = p.StartAdvertisingWithParameters(&ap);
            std::thread::sleep(std::time::Duration::from_secs(3));
            let st = p.AdvertisementStatus().map(|s| s.0).unwrap_or(-1);
            let _ = p.StopAdvertising();
            std::thread::sleep(std::time::Duration::from_millis(500));
            (format!("{label}: start {:?}", started.err()), st)
        };
        out.push(try_one("setup uuid, chars, discoverable", SERVICE_UUID, true, true));
        out.push(try_one("setup uuid, chars, not discoverable", SERVICE_UUID, true, false));
        out.push(try_one("setup uuid, no chars, discoverable", SERVICE_UUID, false, true));
        out.push(try_one("other uuid, chars, discoverable", "0D0C0B0A-1111-2222-3333-444455556666", true, true));
        out.push(try_one("battery 180F, chars, discoverable", "0000180F-0000-1000-8000-00805F9B34FB", true, true));
        out.push(try_one("vendor FFF0, chars, discoverable", "0000FFF0-0000-1000-8000-00805F9B34FB", true, true));
        out.push(try_one("vendor FEF3-ish FD00, chars, discoverable", "0000FD00-0000-1000-8000-00805F9B34FB", true, true));
        out
    }

    fn publish(token: Arc<Mutex<String>>, info: Vec<u8>, listeners: Arc<std::sync::atomic::AtomicUsize>, sink: Sink) -> Result<(GattServiceProvider, GattLocalCharacteristic), String> {
        let e = |w: windows::core::Error| format!("Bluetooth setup service: {w}");
        let r = GattServiceProvider::CreateAsync(guid(SERVICE_UUID)).and_then(|op| op.join()).map_err(e)?;
        let err = r.Error().map_err(e)?;
        if err != BluetoothError::Success {
            return Err(format!("Bluetooth setup service: {err:?}"));
        }
        let provider = r.ServiceProvider().map_err(e)?;
        let svc = provider.Service().map_err(e)?;

        let tp = GattLocalCharacteristicParameters::new().map_err(e)?;
        tp.SetCharacteristicProperties(GattCharacteristicProperties::Write).map_err(e)?;
        tp.SetWriteProtectionLevel(GattProtectionLevel::Plain).map_err(e)?;
        let tc = svc.CreateCharacteristicAsync(guid(TOKEN_UUID), &tp).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let s1 = sink.clone();
        tc.WriteRequested(&TypedEventHandler::new(move |_: windows::core::Ref<'_, GattLocalCharacteristic>, a: windows::core::Ref<'_, GattWriteRequestedEventArgs>| {
            if let Some(a) = a.as_ref() {
                let deferral = a.GetDeferral();
                let device = a.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id()).map(|h| h.to_string_lossy()).unwrap_or_default();
                if let Ok(req) = a.GetRequestAsync().and_then(|op| op.join()) {
                    let bytes = req
                        .Value()
                        .and_then(|b| {
                            let r = DataReader::FromBuffer(&b)?;
                            let mut v = vec![0u8; r.UnconsumedBufferLength()? as usize];
                            r.ReadBytes(&mut v)?;
                            Ok(v)
                        })
                        .unwrap_or_default();
                    let ours = token.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    let (t, check) = read_token_write(&bytes, &ours);
                    let ok = t == Token::Ok;
                    let _ = if ok { req.Respond() } else { req.RespondWithProtocolError(WRONG_TOKEN) };
                    s1(if check { SetupEvent::TokenCheck { device, ok } } else { SetupEvent::Token { device, ok } });
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        }))
        .map_err(e)?;

        let ip = GattLocalCharacteristicParameters::new().map_err(e)?;
        ip.SetCharacteristicProperties(GattCharacteristicProperties::Read).map_err(e)?;
        ip.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired).map_err(e)?;
        let ic = svc.CreateCharacteristicAsync(guid(INFO_UUID), &ip).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let s0 = sink.clone();
        ic.ReadRequested(&TypedEventHandler::new(move |_: windows::core::Ref<'_, GattLocalCharacteristic>, a: windows::core::Ref<'_, GattReadRequestedEventArgs>| {
            if let Some(a) = a.as_ref() {
                let deferral = a.GetDeferral();
                let device = a.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id()).map(|h| h.to_string_lossy()).unwrap_or_default();
                if let Ok(req) = a.GetRequestAsync().and_then(|op| op.join()) {
                    if let Ok(b) = crate::com::buffer_from_bytes(&info) {
                        let _ = req.RespondWithValue(&b);
                    }
                    s0(SetupEvent::InfoRead { device });
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        }))
        .map_err(e)?;

        let sp = GattLocalCharacteristicParameters::new().map_err(e)?;
        sp.SetCharacteristicProperties(GattCharacteristicProperties::Notify | GattCharacteristicProperties::Read).map_err(e)?;
        sp.SetReadProtectionLevel(GattProtectionLevel::Plain).map_err(e)?;
        sp.SetStaticValue(&crate::com::buffer_from_bytes(&[1]).map_err(e)?).map_err(e)?;
        let sc = svc.CreateCharacteristicAsync(guid(STATUS_UUID), &sp).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let s2 = sink.clone();
        sc.SubscribedClientsChanged(&TypedEventHandler::new(move |c: windows::core::Ref<'_, GattLocalCharacteristic>, _: windows::core::Ref<'_, windows::core::IInspectable>| {
            let devices = c
                .as_ref()
                .and_then(|c| c.SubscribedClients().ok())
                .map(|v| v.into_iter().filter_map(|cl| cl.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id()).ok()).map(|h| h.to_string_lossy()).collect())
                .unwrap_or_default();
            s2(SetupEvent::Subscribers { devices });
            Ok(())
        }))
        .map_err(e)?;

        let lp = GattLocalCharacteristicParameters::new().map_err(e)?;
        lp.SetCharacteristicProperties(GattCharacteristicProperties::Write | GattCharacteristicProperties::WriteWithoutResponse).map_err(e)?;
        lp.SetWriteProtectionLevel(GattProtectionLevel::Plain).map_err(e)?;
        let lc = svc.CreateCharacteristicAsync(guid(LOG_UUID), &lp).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let s3 = sink.clone();
        lc.WriteRequested(&TypedEventHandler::new(move |_: windows::core::Ref<'_, GattLocalCharacteristic>, a: windows::core::Ref<'_, GattWriteRequestedEventArgs>| {
            if let Some(a) = a.as_ref() {
                let deferral = a.GetDeferral();
                let device = a.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id()).map(|h| h.to_string_lossy()).unwrap_or_default();
                if let Ok(req) = a.GetRequestAsync().and_then(|op| op.join()) {
                    let bytes = req
                        .Value()
                        .and_then(|b| {
                            let r = DataReader::FromBuffer(&b)?;
                            let mut v = vec![0u8; r.UnconsumedBufferLength()? as usize];
                            r.ReadBytes(&mut v)?;
                            Ok(v)
                        })
                        .unwrap_or_default();
                    let _ = req.Respond();
                    s3(SetupEvent::PhoneLog { device, line: String::from_utf8_lossy(&bytes).chars().take(512).collect() });
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        }))
        .map_err(e)?;

        let mp = GattLocalCharacteristicParameters::new().map_err(e)?;
        mp.SetCharacteristicProperties(GattCharacteristicProperties::Notify | GattCharacteristicProperties::Write | GattCharacteristicProperties::WriteWithoutResponse).map_err(e)?;
        mp.SetWriteProtectionLevel(GattProtectionLevel::Plain).map_err(e)?;
        mp.SetReadProtectionLevel(GattProtectionLevel::Plain).map_err(e)?;
        let mc = svc.CreateCharacteristicAsync(guid(MESSAGE_UUID), &mp).and_then(|op| op.join()).map_err(e)?.Characteristic().map_err(e)?;
        let s5 = sink.clone();
        mc.SubscribedClientsChanged(&TypedEventHandler::new(move |c: windows::core::Ref<'_, GattLocalCharacteristic>, _: windows::core::Ref<'_, windows::core::IInspectable>| {
            let devices: Vec<String> = c
                .as_ref()
                .and_then(|c| c.SubscribedClients().ok())
                .map(|v| v.into_iter().filter_map(|cl| cl.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id()).ok()).map(|h| h.to_string_lossy()).collect())
                .unwrap_or_default();
            listeners.store(devices.len(), std::sync::atomic::Ordering::SeqCst);
            s5(SetupEvent::Listening { devices });
            Ok(())
        }))
        .map_err(e)?;
        let s6 = sink.clone();
        let bufs: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>> = Arc::default();
        mc.WriteRequested(&TypedEventHandler::new(move |_: windows::core::Ref<'_, GattLocalCharacteristic>, a: windows::core::Ref<'_, GattWriteRequestedEventArgs>| {
            if let Some(a) = a.as_ref() {
                let deferral = a.GetDeferral();
                let device = a.Session().and_then(|s| s.DeviceId()).and_then(|d| d.Id()).map(|h| h.to_string_lossy()).unwrap_or_default();
                if let Ok(req) = a.GetRequestAsync().and_then(|op| op.join()) {
                    let bytes = req
                        .Value()
                        .and_then(|b| {
                            let r = DataReader::FromBuffer(&b)?;
                            let mut v = vec![0u8; r.UnconsumedBufferLength()? as usize];
                            r.ReadBytes(&mut v)?;
                            Ok(v)
                        })
                        .unwrap_or_default();
                    let _ = req.Respond();
                    let lines = {
                        let mut g = bufs.lock().unwrap_or_else(|e| e.into_inner());
                        take_lines(g.entry(device.clone()).or_default(), &bytes)
                    };
                    for line in lines {
                        s6(SetupEvent::Message { device: device.clone(), line });
                    }
                }
                if let Ok(d) = deferral {
                    let _ = d.Complete();
                }
            }
            Ok(())
        }))
        .map_err(e)?;

        // every status change once, tagged with this provider (the HID and ANCS providers are
        // held until setup completes, so this is the only one advertising)
        let last = Arc::new(Mutex::new(None::<i32>));
        let s4 = sink.clone();
        provider
            .AdvertisementStatusChanged(&TypedEventHandler::new(move |_: windows::core::Ref<'_, GattServiceProvider>, a: windows::core::Ref<'_, GattServiceProviderAdvertisementStatusChangedEventArgs>| {
                if let Some(a) = a.as_ref() {
                    let st = a.Status().map(|x| x.0).unwrap_or(-1);
                    let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                    if *l != Some(st) {
                        *l = Some(st);
                        drop(l);
                        s4(SetupEvent::Advertising {
                            status: format!("setup provider: {}", status_name(st)),
                            error: a.Error().map(|x| format!("{x:?}")).unwrap_or_default(),
                        });
                    }
                }
                Ok(())
            }))
            .map_err(e)?;
        Ok((provider, mc))
    }

    /// One line to the subscribed phones, chunk by chunk, each sent before the next.
    fn notify_line(c: &GattLocalCharacteristic, line: &str) {
        let Ok(clients) = c.SubscribedClients() else { return };
        let sizes: Vec<usize> = clients.into_iter().filter_map(|cl| cl.MaxNotificationSize().ok()).map(usize::from).collect();
        if sizes.is_empty() {
            return;
        }
        let size = sizes.into_iter().min().unwrap_or(MIN_CHUNK);
        for chunk in chunks(line, size) {
            let Ok(buf) = crate::com::buffer_from_bytes(&chunk) else { return };
            if c.NotifyValueAsync(&buf).and_then(|op| op.join()).is_err() {
                return;
            }
        }
    }

    fn status_name(s: i32) -> &'static str {
        match s {
            0 => "Created",
            1 => "Stopped",
            2 => "Started",
            3 => "Aborted",
            4 => "StartedWithoutAllAdvertisementData",
            _ => "Unknown",
        }
    }

    fn started(s: i32) -> bool {
        s == GattServiceProviderAdvertisementStatus::Started.0 || s == GattServiceProviderAdvertisementStatus::StartedWithoutAllAdvertisementData.0
    }

    /// Starts advertising and waits (at most 2 s) for the stack to settle: it reports Aborted for
    /// the first moments of a start before Started, so an early Aborted is not a failure, and
    /// stopping on it (what an Aborted handler that restarts does) is what kept it from starting.
    /// Connectable and always discoverable (a phone that never paired sees nothing else). Service
    /// data puts the 128-bit UUID on the air as its own AD structure (Windows 11); refused, the
    /// plain service UUID list is used.
    fn start_settled(provider: &GattServiceProvider, discoverable: bool) -> (i32, String) {
        let started_call = GattServiceProviderAdvertisingParameters::new().and_then(|ap| {
            ap.SetIsConnectable(true)?;
            ap.SetIsDiscoverable(discoverable)?;
            provider.StartAdvertisingWithParameters(&ap)
        });
        let note = String::new();
        if let Err(e) = started_call {
            return (-1, format!("start failed ({e})"));
        }
        if !discoverable {
            // published, not advertised: the status stays Created
            return (provider.AdvertisementStatus().map(|s| s.0).unwrap_or(-1), note);
        }
        let mut st = -1;
        for _ in 0..40 {
            st = provider.AdvertisementStatus().map(|s| s.0).unwrap_or(-1);
            if started(st) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        (st, note)
    }

    enum Cmd {
        /// Stop advertising, keep the service (the phone stays connected; HID may advertise).
        Quiet,
        /// Advertise again.
        Loud,
        /// A line to the phones on the message characteristic.
        Send(String),
        Stop,
    }

    /// The server thread: publish, start, then check every 5 s (the background retry) that the
    /// advertisement is still up, starting it again when it is not. Never gives up while the
    /// server lives.
    fn supervise(provider: GattServiceProvider, msg: GattLocalCharacteristic, cmd: mpsc::Receiver<Cmd>, sink: Sink) {
        let report = |what: String, st: i32, note: String| {
            sink(SetupEvent::Advertising { status: format!("setup provider: {what} -> {}", status_name(st)), error: note });
        };
        // the setup service itself goes on the air (16-bit UUID, discoverable, with the PC's name)
        let beacon = Some(provider.clone());
        let air = |p: &GattServiceProvider| start_settled(p, true);
        if let Some(b) = &beacon {
            let (st, note) = air(b);
            report("start".into(), st, note);
        }
        let mut quiet = false;
        let mut restarts = 0u32;
        loop {
            match cmd.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(Cmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Cmd::Quiet) => {
                    quiet = true;
                    if let Some(b) = &beacon {
                        let _ = b.StopAdvertising();
                    }
                    report("quiet".into(), beacon.as_ref().and_then(|b| b.AdvertisementStatus().ok()).map(|s| s.0).unwrap_or(-1), String::new());
                }
                Ok(Cmd::Loud) => {
                    if quiet {
                        quiet = false;
                        if let Some(b) = &beacon {
                            let (st, note) = air(b);
                            report("loud".into(), st, note);
                        }
                    }
                }
                Ok(Cmd::Send(line)) => notify_line(&msg, &line),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let Some(b) = &beacon else { continue };
                    if quiet {
                        continue;
                    }
                    let st = b.AdvertisementStatus().map(|s| s.0).unwrap_or(-1);
                    if started(st) {
                        continue;
                    }
                    restarts += 1;
                    let _ = b.StopAdvertising();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    let (st, note) = air(b);
                    report(format!("restart {restarts}"), st, note);
                }
            }
        }
        if let Some(b) = &beacon {
            let _ = b.StopAdvertising();
        }
        let _ = provider.StopAdvertising();
    }

    /// The phone that wrote the right code, as a device.
    pub fn open(device: &str) -> Result<BluetoothLEDevice, String> {
        crate::com::ensure_mta();
        BluetoothLEDevice::FromIdAsync(&windows::core::HSTRING::from(device)).and_then(|op| op.join()).map_err(|e| format!("Bluetooth: {e}"))
    }

    /// Bonds with the connected phone from the PC (the PC accepts its side of the ceremony; the
    /// iPhone shows the one pairing request), or returns at once when the bond exists. Through
    /// the process's pairing gate.
    pub fn bond(device: &str, notes: &crate::bond::Notes) -> Result<LePhone, String> {
        let dev = open(device)?;
        crate::bond::allow_setup_pairing(true);
        let r = crate::bond::pair_le(&dev, notes);
        crate::bond::allow_setup_pairing(false);
        r?;
        Ok(describe(&dev))
    }

    pub fn describe(dev: &BluetoothLEDevice) -> LePhone {
        LePhone {
            address: dev.BluetoothAddress().unwrap_or(0),
            address_type: dev.BluetoothAddressType().map(|t| t.0).unwrap_or(-1),
            name: dev.Name().map(|n| n.to_string_lossy()).unwrap_or_default(),
        }
    }

    /// The device is bonded now (the phone's own pairing may have finished it).
    pub fn bonded(device: &str) -> Option<LePhone> {
        let dev = open(device).ok()?;
        crate::bond::is_bonded(&dev).then(|| describe(&dev))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn probe_setup_advertising() {
        for (label, st) in win::probe_advertising() {
            println!("PROBE {label} -> status {st}");
        }
    }

    #[test]
    fn only_this_pcs_code_passes() {
        let ours = "0123456789abcdef0123456789abcdef";
        assert_eq!(check_token(ours.as_bytes(), ours), Token::Ok);
        assert_eq!(check_token(ours.to_uppercase().as_bytes(), ours), Token::Ok);
        assert_eq!(check_token(format!("{ours}\n").as_bytes(), ours), Token::Ok);
        assert_eq!(check_token(b"ffffffffffffffffffffffffffffffff", ours), Token::Wrong);
        assert_eq!(check_token(b"short", ours), Token::Malformed);
        assert_eq!(check_token(&[0xff, 0xfe], ours), Token::Malformed);
        // no code on screen: nothing passes
        assert_eq!(check_token(ours.as_bytes(), ""), Token::Wrong);
    }

    #[test]
    fn a_check_only_asks() {
        let ours = "0123456789abcdef0123456789abcdef";
        assert_eq!(read_token_write(ours.as_bytes(), ours), (Token::Ok, false));
        assert_eq!(read_token_write(format!("?{ours}").as_bytes(), ours), (Token::Ok, true));
        assert_eq!(read_token_write(b"?ffffffffffffffffffffffffffffffff", ours), (Token::Wrong, true));
        assert_eq!(read_token_write(b"ffffffffffffffffffffffffffffffff", ours), (Token::Wrong, false));
        assert_eq!(read_token_write(b"?", ours), (Token::Malformed, true));
    }

    #[test]
    fn a_line_goes_out_in_chunks_and_comes_back_whole() {
        let line = r#"{"type":"progress","steps":[{"id":"perm_photos","state":"needs"}]}"#;
        let parts = chunks(line, 20);
        assert!(parts.iter().all(|c| c.len() <= 20));
        assert_eq!(parts.concat().last(), Some(&b'\n'));
        // a size below the ATT minimum still makes progress; a large one is capped
        assert!(chunks(line, 0).iter().all(|c| c.len() <= MIN_CHUNK));
        assert!(chunks(&"x".repeat(1000), 4096).iter().all(|c| c.len() <= MAX_CHUNK));
        let mut buf = Vec::new();
        let mut got = Vec::new();
        for c in &parts {
            got.extend(take_lines(&mut buf, c));
        }
        assert_eq!(got, vec![line.to_string()]);
        assert!(buf.is_empty());
        // two lines in one write, then a partial one kept for the next write
        assert_eq!(take_lines(&mut buf, b"{\"a\":1}\n{\"b\":2}\n{\"c\""), vec!["{\"a\":1}", "{\"b\":2}"]);
        assert_eq!(take_lines(&mut buf, b":3}\n"), vec!["{\"c\":3}"]);
    }

    #[test]
    fn info_carries_version_address_and_name() {
        let v = info_value(Some(0xA4C3F0112233), "DESK");
        assert_eq!(v, vec![1, 0xA4, 0xC3, 0xF0, 0x11, 0x22, 0x33, b'D', b'E', b'S', b'K']);
        assert_eq!(info_value(None, "").len(), 7);
    }

    #[test]
    fn uuids_share_the_tetherly_base() {
        for u in [TOKEN_UUID, INFO_UUID, STATUS_UUID, LOG_UUID, MESSAGE_UUID] {
            assert!(u.starts_with("8B1F5A2") && u.ends_with("-6C2D-4E37-9A41-7D5E0C3B2F10"), "{u}");
        }
        // the service is 16-bit so Windows can advertise it discoverably
        assert!(SERVICE_UUID.starts_with("0000") && SERVICE_UUID.ends_with("-0000-1000-8000-00805F9B34FB"));
    }
}
