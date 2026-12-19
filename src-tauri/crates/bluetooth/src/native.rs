//! The iPhone's own GATT services, read as a bonded central: no Tetherly app involved. iOS serves
//! Battery (0x180F), Device Information (0x180A), Current Time (0x1805) and Generic Access
//! (0x1800) to a bonded central next to ANCS/AMS; every characteristic needs the bond
//! (encryption), which is why the device must be the paired iPhone.
//!
//! The parsing here is platform free and unit tested; the WinRT [`Watcher`] (Windows only) rides
//! the shared maintained `GattSession` (`devices::maintained_session`), so ANCS/AMS, the data
//! link and this all use one LE link. It is event driven: connection changes, Service Changed and
//! notifications (Battery Level, Current Time) drive every read; nothing polls.

use serde::Serialize;

/// The Bluetooth base UUID with a 16-bit assigned number.
pub const fn uuid16(short: u16) -> u128 {
    ((short as u128) << 96) | 0x0000_1000_8000_0080_5F9B_34FB
}

/// The 16-bit assigned number of a base UUID, `None` for vendor UUIDs.
pub fn short_of(u: u128) -> Option<u16> {
    (u & ((1u128 << 96) - 1) == uuid16(0) && u >> 112 == 0).then_some((u >> 96) as u16)
}

/// `180F` for assigned numbers, the full lowercase UUID otherwise.
pub fn uuid_text(u: u128) -> String {
    match short_of(u) {
        Some(s) => format!("{s:04X}"),
        None => {
            let h = format!("{u:032x}");
            format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
        }
    }
}

pub mod ids {
    pub const GAP: u16 = 0x1800;
    pub const CURRENT_TIME_SERVICE: u16 = 0x1805;
    pub const DEVICE_INFORMATION: u16 = 0x180A;
    pub const BATTERY_SERVICE: u16 = 0x180F;

    pub const DEVICE_NAME: u16 = 0x2A00;
    pub const LOCAL_TIME_INFORMATION: u16 = 0x2A0F;
    pub const BATTERY_LEVEL: u16 = 0x2A19;
    pub const BATTERY_POWER_STATE: u16 = 0x2A1A;
    pub const MODEL_NUMBER: u16 = 0x2A24;
    pub const SERIAL_NUMBER: u16 = 0x2A25;
    pub const FIRMWARE_REVISION: u16 = 0x2A26;
    pub const HARDWARE_REVISION: u16 = 0x2A27;
    pub const SOFTWARE_REVISION: u16 = 0x2A28;
    pub const MANUFACTURER_NAME: u16 = 0x2A29;
    pub const CURRENT_TIME: u16 = 0x2A2B;
    pub const BATTERY_LEVEL_STATUS: u16 = 0x2BED;

    /// The characteristics read on attach, per service.
    pub const READ: &[(u16, &[u16])] = &[
        (BATTERY_SERVICE, &[BATTERY_LEVEL, BATTERY_LEVEL_STATUS, BATTERY_POWER_STATE]),
        (
            DEVICE_INFORMATION,
            &[MANUFACTURER_NAME, MODEL_NUMBER, SERIAL_NUMBER, HARDWARE_REVISION, FIRMWARE_REVISION, SOFTWARE_REVISION],
        ),
        (CURRENT_TIME_SERVICE, &[CURRENT_TIME, LOCAL_TIME_INFORMATION]),
        (GAP, &[DEVICE_NAME]),
    ];

    /// Subscribed to when the characteristic offers notify.
    pub const NOTIFY: &[u16] = &[BATTERY_LEVEL, BATTERY_LEVEL_STATUS, BATTERY_POWER_STATE, CURRENT_TIME];
}

/// Power source facts from Battery Level Status (0x2BED) or the older Battery Power State (0x2A1A).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerState {
    pub plugged_in: Option<bool>,
    pub charging: Option<bool>,
}

/// Current Time (0x2A2B): the phone's local wall clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// 1 Monday to 7 Sunday, 0 unknown.
    pub weekday: u8,
    /// 1/256 s.
    pub fraction: u8,
    pub adjust_reason: u8,
}

impl CurrentTime {
    /// Seconds since 1970 of this wall clock read as if it were UTC.
    pub fn local_secs(&self) -> f64 {
        let days = days_from_civil(self.year as i64, self.month as i64, self.day as i64);
        (days * 86_400 + self.hour as i64 * 3600 + self.minute as i64 * 60 + self.second as i64) as f64
            + self.fraction as f64 / 256.0
    }
}

/// Local Time Information (0x2A0F).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalTime {
    /// Standard offset from UTC in 15 min steps.
    pub tz_quarters: Option<i8>,
    /// DST offset in 15 min steps.
    pub dst_quarters: Option<u8>,
}

impl LocalTime {
    /// The phone's whole UTC offset in seconds; an unknown DST counts as none.
    pub fn offset_secs(&self) -> Option<i32> {
        Some((self.tz_quarters? as i32 + self.dst_quarters.unwrap_or(0) as i32) * 900)
    }
}

/// Everything read from the phone's own services on one LE connection.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeStatus {
    /// Windows' name for the paired record.
    pub device: Option<String>,
    /// GAP Device Name, the phone's own name: iOS answers with the user-assigned name (Settings >
    /// General > About > Name) even where `UIDevice.name` is a generic "iPhone", and Windows lets
    /// a bonded central read it (checked on Windows 11 26300 with an iPhone 14 Plus).
    pub device_name: Option<String>,
    pub battery_level: Option<u8>,
    pub power: Option<PowerState>,
    pub manufacturer: Option<String>,
    pub model_number: Option<String>,
    pub serial_number: Option<String>,
    pub hardware_revision: Option<String>,
    pub firmware_revision: Option<String>,
    pub software_revision: Option<String>,
    pub current_time: Option<CurrentTime>,
    pub local_time: Option<LocalTime>,
    /// Every primary service the phone listed, as [`uuid_text`].
    pub services: Vec<String>,
    /// When `current_time` was read or notified; the clock runs on from here.
    #[serde(skip)]
    pub time_received: Option<std::time::SystemTime>,
    #[serde(skip)]
    power_from_status: bool,
}

impl NativeStatus {
    /// Applies one characteristic value; true when something changed.
    pub fn apply(&mut self, characteristic: u16, v: &[u8], now: std::time::SystemTime) -> bool {
        use ids::*;
        let before = self.clone();
        match characteristic {
            BATTERY_LEVEL => self.battery_level = parse_battery_level(v).or(self.battery_level),
            BATTERY_LEVEL_STATUS => {
                if let Some(p) = parse_level_status(v) {
                    self.power = Some(p);
                    self.power_from_status = true;
                }
            }
            // the newer 0x2BED wins when both exist
            BATTERY_POWER_STATE if self.power_from_status => {}
            BATTERY_POWER_STATE => self.power = parse_power_state(v).or(self.power),
            CURRENT_TIME => {
                if let Some(t) = parse_current_time(v) {
                    self.current_time = Some(t);
                    self.time_received = Some(now);
                }
            }
            LOCAL_TIME_INFORMATION => self.local_time = parse_local_time(v).or(self.local_time),
            DEVICE_NAME => self.device_name = parse_text(v).or(self.device_name.take()),
            MANUFACTURER_NAME => self.manufacturer = parse_text(v).or(self.manufacturer.take()),
            MODEL_NUMBER => self.model_number = parse_text(v).or(self.model_number.take()),
            SERIAL_NUMBER => self.serial_number = parse_text(v).or(self.serial_number.take()),
            HARDWARE_REVISION => self.hardware_revision = parse_text(v).or(self.hardware_revision.take()),
            FIRMWARE_REVISION => self.firmware_revision = parse_text(v).or(self.firmware_revision.take()),
            SOFTWARE_REVISION => self.software_revision = parse_text(v).or(self.software_revision.take()),
            _ => return false,
        }
        // a re-notified identical time still moves time_received, which is not a visible change
        *self != before && !(characteristic == CURRENT_TIME && self.current_time == before.current_time)
    }

    /// The phone's clock now: (unix seconds, UTC offset seconds). Needs Local Time Information
    /// for the true instant; `None` without Current Time.
    pub fn time_at(&self, now: std::time::SystemTime) -> Option<(f64, Option<i32>)> {
        let t = self.current_time?;
        let since = now
            .duration_since(self.time_received?)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let off = self.local_time.and_then(|l| l.offset_secs());
        Some((t.local_secs() - off.unwrap_or(0) as f64 + since, off))
    }
}

pub fn parse_battery_level(v: &[u8]) -> Option<u8> {
    v.first().copied().filter(|p| *p <= 100)
}

/// Battery Level Status: flags, then Power State (u16 LE).
pub fn parse_level_status(v: &[u8]) -> Option<PowerState> {
    let ps = u16::from_le_bytes([*v.get(1)?, *v.get(2)?]);
    let wired = (ps >> 1) & 3;
    let wireless = (ps >> 3) & 3;
    let plugged_in = match (wired, wireless) {
        (1, _) | (_, 1) => Some(true),
        (0, 0) => Some(false),
        _ => None,
    };
    let charging = match (ps >> 5) & 3 {
        1 => Some(true),
        2 | 3 => Some(false),
        _ => None,
    };
    Some(PowerState { plugged_in, charging })
}

/// Battery Power State (deprecated, one byte of 2-bit fields).
pub fn parse_power_state(v: &[u8]) -> Option<PowerState> {
    let b = *v.first()?;
    let plugged_in = match (b >> 2) & 3 {
        2 => Some(false),
        3 => Some(true),
        _ => None,
    };
    let charging = match (b >> 4) & 3 {
        2 => Some(true),
        3 => Some(false),
        _ => None,
    };
    Some(PowerState { plugged_in, charging })
}

pub fn parse_current_time(v: &[u8]) -> Option<CurrentTime> {
    if v.len() < 7 {
        return None;
    }
    let t = CurrentTime {
        year: u16::from_le_bytes([v[0], v[1]]),
        month: v[2],
        day: v[3],
        hour: v[4],
        minute: v[5],
        second: v[6],
        weekday: v.get(7).copied().unwrap_or(0),
        fraction: v.get(8).copied().unwrap_or(0),
        adjust_reason: v.get(9).copied().unwrap_or(0),
    };
    let valid = (1582..=9999).contains(&t.year)
        && (1..=12).contains(&t.month)
        && (1..=31).contains(&t.day)
        && t.hour < 24
        && t.minute < 60
        && t.second < 60;
    valid.then_some(t)
}

pub fn parse_local_time(v: &[u8]) -> Option<LocalTime> {
    let tz = *v.first()? as i8;
    let dst = *v.get(1)?;
    Some(LocalTime {
        tz_quarters: (tz != -128 && (-48..=56).contains(&tz)).then_some(tz),
        dst_quarters: matches!(dst, 0 | 2 | 4 | 8).then_some(dst),
    })
}

/// UTF-8 strings, trailing NULs and spaces dropped; empty is `None`.
pub fn parse_text(v: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(v);
    let s = s.trim_matches(char::from(0)).trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// Days from 1970-01-01 (Howard Hinnant's days_from_civil).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(windows)]
pub use win::{Update, Watcher};

#[cfg(windows)]
mod win {
    use super::{ids, short_of, uuid_text, NativeStatus};
    use crate::com::bytes_from_buffer;
    use crate::devices;
    use std::sync::mpsc;
    use std::time::SystemTime;
    use windows::core::{IInspectable, Ref, GUID};
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattCharacteristicProperties, GattClientCharacteristicConfigurationDescriptorValue,
        GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    };
    use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice};
    use windows::Foundation::TypedEventHandler;

    /// What the watcher reports.
    #[derive(Clone, Debug)]
    pub enum Update {
        /// The LE link is up and these are the phone's values (sent on attach and on each change).
        Status(NativeStatus),
        /// No LE link (or no bonded iPhone); the reason is for the log.
        Down(String),
    }

    enum Msg {
        Connection(bool),
        ServicesChanged,
        Value(u16, Vec<u8>),
        Rescan,
        Stop,
    }

    /// Follows the bonded iPhone's own GATT services on a worker thread. Dropping it stops.
    pub struct Watcher {
        tx: mpsc::Sender<Msg>,
    }

    impl Watcher {
        /// `name_hint`: part of the paired phone's name ("iphone"), as the data link uses.
        pub fn start(name_hint: &str, on: impl Fn(Update) + Send + 'static) -> Watcher {
            let (tx, rx) = mpsc::channel();
            let hint = name_hint.to_ascii_lowercase();
            let tx2 = tx.clone();
            let _ = std::thread::Builder::new()
                .name("ble-native-status".into())
                .spawn(move || worker(hint, tx2, rx, on));
            Watcher { tx }
        }

        /// Look for the phone again if none was found (call on link or radio events).
        pub fn rescan(&self) {
            let _ = self.tx.send(Msg::Rescan);
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            let _ = self.tx.send(Msg::Stop);
        }
    }

    struct Phone {
        dev: BluetoothLEDevice,
        _session: Option<GattSession>,
        conn_token: Option<i64>,
        sc_token: Option<i64>,
        /// Services and subscriptions of the current connection.
        services: Vec<GattDeviceService>,
        subs: Vec<(GattCharacteristic, i64)>,
    }

    impl Phone {
        fn detach(&mut self) {
            for (c, t) in self.subs.drain(..) {
                let _ = c.RemoveValueChanged(t);
            }
            self.services.clear();
        }
    }

    impl Drop for Phone {
        fn drop(&mut self) {
            self.detach();
            if let Some(t) = self.conn_token.take() {
                let _ = self.dev.RemoveConnectionStatusChanged(t);
            }
            if let Some(t) = self.sc_token.take() {
                let _ = self.dev.RemoveGattServicesChanged(t);
            }
        }
    }

    fn worker(hint: String, tx: mpsc::Sender<Msg>, rx: mpsc::Receiver<Msg>, on: impl Fn(Update)) {
        crate::com::ensure_mta();
        let mut phone: Option<Phone> = None;
        let mut st = NativeStatus::default();
        let mut find = true;
        loop {
            if find && phone.is_none() {
                phone = open_phone(&hint, &tx);
                match &phone {
                    Some(p) if devices::le_connected(&p.dev) => {
                        st = attach(&mut phone, &tx);
                        on(Update::Status(st.clone()));
                    }
                    Some(_) => on(Update::Down("the phone is not connected over Bluetooth LE".into())),
                    None => on(Update::Down("no paired iPhone over Bluetooth LE".into())),
                }
            }
            find = false;
            let Ok(msg) = rx.recv() else { return };
            match msg {
                Msg::Stop => return,
                Msg::Rescan => find = true,
                Msg::Connection(true) | Msg::ServicesChanged => {
                    if let Some(p) = phone.as_mut() {
                        p.detach();
                        if devices::le_connected(&p.dev) {
                            st = attach(&mut phone, &tx);
                            on(Update::Status(st.clone()));
                        }
                    }
                }
                Msg::Connection(false) => {
                    if let Some(p) = phone.as_mut() {
                        p.detach();
                    }
                    st = NativeStatus::default();
                    on(Update::Down("the Bluetooth LE link to the phone dropped".into()));
                }
                Msg::Value(c, v) => {
                    if !st.services.is_empty() && st.apply(c, &v, SystemTime::now()) {
                        on(Update::Status(st.clone()));
                    }
                }
            }
        }
    }

    /// The paired iPhone's LE record: by name (connected first, then paired), else the ANCS
    /// probe. Takes the shared maintained session and follows connection and Service Changed.
    fn open_phone(hint: &str, tx: &mpsc::Sender<Msg>) -> Option<Phone> {
        let mut named = Vec::new();
        for di in devices::find_le().unwrap_or_default() {
            let name = di.Name().map(|n| n.to_string().to_ascii_lowercase()).unwrap_or_default();
            if !name.contains(hint) {
                continue;
            }
            if let Ok(dev) = di.Id().and_then(|id| devices::open_le(&id)) {
                named.push(dev);
            }
        }
        named.sort_by_key(|d| (!devices::le_connected(d), devices::le_paired(d) != Some(true)));
        let dev = match named.into_iter().next() {
            Some(d) => d,
            None => {
                let c = crate::ancs::pairing::find_bonded().ok()??;
                devices::open_le(&c.id).ok()?
            }
        };
        let session = devices::maintained_session(&dev, false).ok();
        let t1 = tx.clone();
        let conn_token = dev
            .ConnectionStatusChanged(&TypedEventHandler::<BluetoothLEDevice, IInspectable>::new(move |d: Ref<BluetoothLEDevice>, _| {
                let up = d.ok().map(|d| d.ConnectionStatus() == Ok(BluetoothConnectionStatus::Connected)).unwrap_or(false);
                let _ = t1.send(Msg::Connection(up));
                Ok(())
            }))
            .ok();
        let t2 = tx.clone();
        let sc_token = dev
            .GattServicesChanged(&TypedEventHandler::<BluetoothLEDevice, IInspectable>::new(move |_, _| {
                let _ = t2.send(Msg::ServicesChanged);
                Ok(())
            }))
            .ok();
        Some(Phone { dev, _session: session, conn_token, sc_token, services: Vec::new(), subs: Vec::new() })
    }

    fn guid_u128(g: GUID) -> u128 {
        g.to_u128()
    }

    /// Lists the services, reads every known characteristic and subscribes to the notifying ones.
    fn attach(phone: &mut Option<Phone>, tx: &mpsc::Sender<Msg>) -> NativeStatus {
        let mut st = NativeStatus::default();
        let Some(p) = phone.as_mut() else { return st };
        st.device = p.dev.Name().ok().map(|n| n.to_string()).filter(|n| !n.is_empty());
        let services = list_services(&p.dev);
        st.services = services.iter().filter_map(|s| s.Uuid().ok()).map(|g| uuid_text(guid_u128(g))).collect();
        let now = SystemTime::now();
        let mut wanted_chars: Vec<(u16, GattCharacteristic)> = Vec::new();
        for svc in services {
            let Some(short) = svc.Uuid().ok().and_then(|g| short_of(guid_u128(g))) else { continue };
            let Some((_, wanted)) = ids::READ.iter().find(|(s, _)| *s == short) else { continue };
            let Ok(r) = svc.GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Cached).and_then(|op| op.join()) else {
                continue;
            };
            if r.Status() != Ok(GattCommunicationStatus::Success) {
                continue;
            }
            let Ok(chars) = r.Characteristics() else { continue };
            for c in (0..chars.Size().unwrap_or(0)).filter_map(|i| chars.GetAt(i).ok()) {
                let Some(cs) = c.Uuid().ok().and_then(|g| short_of(guid_u128(g))) else { continue };
                if wanted.contains(&cs) {
                    wanted_chars.push((cs, c));
                }
            }
            p.services.push(svc);
        }
        // every request is queued in the stack before the first answer comes back, so they go
        // out back to back instead of one round trip through this thread each
        let mut subs = Vec::new();
        for (cs, c) in &wanted_chars {
            // the handler goes in before the CCCD write so no first notification is missed
            if ids::NOTIFY.contains(cs) && can_notify(c) {
                if let Some(s) = subscribe_start(c, *cs, tx) {
                    subs.push(s);
                }
            }
        }
        let reads: Vec<_> = wanted_chars.iter().map(|(cs, c)| (*cs, read_start(c))).collect();
        for (cs, op) in reads {
            if let Some(v) = op.and_then(read_finish) {
                st.apply(cs, &v, now);
            }
        }
        for s in subs {
            if let Some(sub) = subscribe_finish(s) {
                p.subs.push(sub);
            }
        }
        st
    }

    fn list_services(dev: &BluetoothLEDevice) -> Vec<GattDeviceService> {
        // cached first: an uncached discovery can itself raise GattServicesChanged, which would
        // attach again; a stale table is fixed by that same event when iOS changes its services
        for mode in [BluetoothCacheMode::Cached, BluetoothCacheMode::Uncached] {
            let Ok(r) = dev.GetGattServicesWithCacheModeAsync(mode).and_then(|op| op.join()) else { continue };
            if r.Status() != Ok(GattCommunicationStatus::Success) {
                continue;
            }
            let Ok(s) = r.Services() else { continue };
            let v: Vec<_> = (0..s.Size().unwrap_or(0)).filter_map(|i| s.GetAt(i).ok()).collect();
            if !v.is_empty() {
                return v;
            }
        }
        Vec::new()
    }

    fn can_notify(c: &GattCharacteristic) -> bool {
        c.CharacteristicProperties()
            .map(|p| (p & GattCharacteristicProperties::Notify) == GattCharacteristicProperties::Notify)
            .unwrap_or(false)
    }

    type ReadOp = windows_future::IAsyncOperation<windows::Devices::Bluetooth::GenericAttributeProfile::GattReadResult>;
    type CccdOp = windows_future::IAsyncOperation<GattCommunicationStatus>;

    fn read_start(c: &GattCharacteristic) -> Option<ReadOp> {
        c.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached).ok()
    }

    fn read_finish(op: ReadOp) -> Option<Vec<u8>> {
        let r = op.join().ok()?;
        if r.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        bytes_from_buffer(&r.Value().ok()?).ok()
    }

    /// Handler in, CCCD write started; [`subscribe_finish`] keeps it or takes it out again.
    fn subscribe_start(c: &GattCharacteristic, short: u16, tx: &mpsc::Sender<Msg>) -> Option<(GattCharacteristic, i64, Option<CccdOp>)> {
        let tx = tx.clone();
        let token = c
            .ValueChanged(&TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
                move |_, a: Ref<GattValueChangedEventArgs>| {
                    if let Some(bytes) = a.ok().ok().and_then(|a| a.CharacteristicValue().ok()).and_then(|b| bytes_from_buffer(&b).ok()) {
                        let _ = tx.send(Msg::Value(short, bytes));
                    }
                    Ok(())
                },
            ))
            .ok()?;
        let op = c.WriteClientCharacteristicConfigurationDescriptorAsync(GattClientCharacteristicConfigurationDescriptorValue::Notify).ok();
        Some((c.clone(), token, op))
    }

    fn subscribe_finish((c, token, op): (GattCharacteristic, i64, Option<CccdOp>)) -> Option<(GattCharacteristic, i64)> {
        let ok = op.map(|op| op.join()) == Some(Ok(GattCommunicationStatus::Success));
        if !ok {
            let _ = c.RemoveValueChanged(token);
            return None;
        }
        Some((c, token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn uuids() {
        assert_eq!(uuid16(0x180F), 0x0000180F_0000_1000_8000_00805F9B34FB);
        assert_eq!(short_of(uuid16(0x2A19)), Some(0x2A19));
        assert_eq!(uuid_text(uuid16(0x180a)), "180A");
        let ancs = 0x7905F431_B5CE_4E99_A40F_4B1E122D00D0u128;
        assert_eq!(short_of(ancs), None);
        assert_eq!(uuid_text(ancs), "7905f431-b5ce-4e99-a40f-4b1e122d00d0");
    }

    #[test]
    fn battery_level() {
        assert_eq!(parse_battery_level(&[87]), Some(87));
        assert_eq!(parse_battery_level(&[100]), Some(100));
        assert_eq!(parse_battery_level(&[101]), None);
        assert_eq!(parse_battery_level(&[]), None);
    }

    #[test]
    fn level_status() {
        // present, wired connected (01 at bits 1-2), charging (01 at bits 5-6)
        let ps: u16 = 1 | (1 << 1) | (1 << 5);
        let b = ps.to_le_bytes();
        assert_eq!(parse_level_status(&[0, b[0], b[1]]), Some(PowerState { plugged_in: Some(true), charging: Some(true) }));
        // nothing connected, discharging active
        let ps: u16 = 1 | (2 << 5);
        let b = ps.to_le_bytes();
        assert_eq!(parse_level_status(&[0, b[0], b[1]]), Some(PowerState { plugged_in: Some(false), charging: Some(false) }));
        // unknown wired source, unknown charge state
        let ps: u16 = 2 << 1;
        let b = ps.to_le_bytes();
        assert_eq!(parse_level_status(&[0, b[0], b[1]]), Some(PowerState { plugged_in: None, charging: None }));
        assert_eq!(parse_level_status(&[0, 1]), None);
    }

    #[test]
    fn power_state() {
        // present(2), not discharging(3), charging(2), good(2)
        let b = 2 | (3 << 2) | (2 << 4) | (2 << 6);
        assert_eq!(parse_power_state(&[b]), Some(PowerState { plugged_in: Some(true), charging: Some(true) }));
        let b = 2 | (2 << 2) | (3 << 4);
        assert_eq!(parse_power_state(&[b]), Some(PowerState { plugged_in: Some(false), charging: Some(false) }));
        assert_eq!(parse_power_state(&[0]), Some(PowerState::default()));
    }

    const CT: [u8; 10] = [0xEA, 0x07, 12, 8, 14, 30, 5, 2, 128, 1]; // 2026-12-08 14:30:05 Tue +0.5 s

    #[test]
    fn current_time() {
        let t = parse_current_time(&CT).unwrap();
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second, t.weekday), (2026, 12, 8, 14, 30, 5, 2));
        assert_eq!(t.adjust_reason, 1);
        // 2026-12-08T14:30:05Z
        assert_eq!(t.local_secs(), 1_796_740_205.5);
        assert!(parse_current_time(&CT[..6]).is_none());
        let mut bad = CT;
        bad[2] = 0;
        assert!(parse_current_time(&bad).is_none());
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }

    #[test]
    fn local_time() {
        let l = parse_local_time(&[(-20i8) as u8, 4]).unwrap();
        assert_eq!(l.offset_secs(), Some(-4 * 3600));
        let l = parse_local_time(&[0x80, 255]).unwrap();
        assert_eq!((l.tz_quarters, l.dst_quarters, l.offset_secs()), (None, None, None));
        assert_eq!(parse_local_time(&[4, 255]).unwrap().offset_secs(), Some(3600));
        assert!(parse_local_time(&[4]).is_none());
    }

    #[test]
    fn text() {
        assert_eq!(parse_text(b"Apple Inc.\0"), Some("Apple Inc.".into()));
        assert_eq!(parse_text(b"iPhone15,2"), Some("iPhone15,2".into()));
        assert_eq!(parse_text(b"\0\0"), None);
    }

    #[test]
    fn apply_and_time() {
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        let mut s = NativeStatus::default();
        assert!(s.apply(ids::BATTERY_LEVEL, &[50], t0));
        assert!(!s.apply(ids::BATTERY_LEVEL, &[50], t0));
        assert!(!s.apply(ids::BATTERY_LEVEL, &[200], t0), "a bad value keeps the last one");
        assert_eq!(s.battery_level, Some(50));
        assert!(s.apply(ids::MODEL_NUMBER, b"iPhone15,2", t0));
        assert!(s.apply(ids::MANUFACTURER_NAME, b"Apple Inc.", t0));
        assert!(!s.apply(0x2A50, &[1, 2], t0));
        assert_eq!(s.time_at(t0), None);
        assert!(s.apply(ids::CURRENT_TIME, &CT, t0));
        // the same time again is no visible change
        assert!(!s.apply(ids::CURRENT_TIME, &CT, t0 + Duration::from_secs(1)));
        assert_eq!(s.time_received, Some(t0 + Duration::from_secs(1)));
        assert_eq!(s.time_at(t0 + Duration::from_secs(1)), Some((1_796_740_205.5, None)));
        assert!(s.apply(ids::LOCAL_TIME_INFORMATION, &[4, 0], t0));
        let (t, off) = s.time_at(t0 + Duration::from_secs(11)).unwrap();
        assert_eq!(off, Some(3600));
        assert_eq!(t, 1_796_740_205.5 - 3600.0 + 10.0);
        // 2BED arrives first; the deprecated 2A1A does not override it
        let ps: u16 = 1 | (1 << 1) | (1 << 5);
        let b = ps.to_le_bytes();
        assert!(s.apply(ids::BATTERY_LEVEL_STATUS, &[0, b[0], b[1]], t0));
        assert!(!s.apply(ids::BATTERY_POWER_STATE, &[2 | (2 << 2) | (3 << 4)], t0));
        assert_eq!(s.power, Some(PowerState { plugged_in: Some(true), charging: Some(true) }));
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["batteryLevel"], 50);
        assert_eq!(j["modelNumber"], "iPhone15,2");
        assert!(j.get("timeReceived").is_none());
    }
}
