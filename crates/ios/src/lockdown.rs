//! The exact battery percentage the status bar shows, from lockdownd's `com.apple.mobile.battery`
//! domain, and the wired general info (name, model, iOS version, clock, storage) from the global
//! values and `com.apple.disk_usage`, read once per session. The pair record stays in memory for
//! the TLS client identity; never written or printed.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rustls::pki_types::ServerName;
use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tokio::time::{Instant, timeout, timeout_at};

use crate::Event;
use crate::log::Logger;
use crate::usbmux;
use usb::lockdown::aio::{read_pair_record, request as lockdown_request};
use usb::lockdown::tls::{Io, tls_config};
use usb::plist::{Node, Writer};

pub const LOCKDOWN_PORT: u16 = usb::lockdown::PORT;

/// Whether usbmux has a usable pairing record for this phone. The record itself is dropped
/// unread.
pub async fn pair_record_present(mux: &str, udid: &str) -> std::io::Result<bool> {
    usb::lockdown::aio::pair_record_present(mux, &usbmux::LOCKDOWN, udid).await
}

pub const DOMAIN: &str = "com.apple.mobile.battery";
pub const DISK_DOMAIN: &str = "com.apple.disk_usage";
const LABEL: &str = "statusmirror";
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_EVERY: Duration = Duration::from_secs(1);
/// The background retry; a cable coming up on the data link looks at once.
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub percent: i32,
    pub charging: bool,
    pub external_connected: bool,
    pub fully_charged: bool,
}

impl Reading {
    /// The `Value` dict of a GetValue reply for the battery domain.
    pub fn from_value(d: Option<&Node>) -> Option<Reading> {
        let d = d?;
        Some(Reading {
            percent: usbmux::get_int(d, "BatteryCurrentCapacity")? as i32,
            charging: d.is_true("BatteryIsCharging"),
            external_connected: d.is_true("ExternalConnected"),
            fully_charged: d.is_true("FullyCharged"),
        })
    }
}

/// Lockdown's general values for the wired column, read once when the session opens.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub name: Option<String>,
    /// `iPhone15,2`.
    pub product_type: Option<String>,
    /// The marketing part number, `MQ0T3` plus `RegionInfo` (`LL/A`).
    pub model_number: Option<String>,
    pub ios_version: Option<String>,
    pub build: Option<String>,
    pub hardware_model: Option<String>,
    pub device_class: Option<String>,
    /// `00:11:22:33:44:55`: the phone's BR/EDR address (onboarding pages it for classic pairing).
    pub bluetooth_address: Option<String>,
    /// `UniqueDeviceID`, the UDID: with `bluetooth_address`, the key the PC caches the name by.
    pub unique_device_id: Option<String>,
    pub time_zone: Option<String>,
    /// Unix seconds when read.
    pub time: Option<f64>,
    /// Seconds east of UTC, DST included.
    pub tz_offset: Option<i32>,
    pub uses_24h: Option<bool>,
    pub storage_total: Option<i64>,
    pub storage_free: Option<i64>,
    #[serde(skip)]
    pub received: Option<std::time::SystemTime>,
}

fn real(n: &Node) -> Option<f64> {
    match n {
        Node::Int(i) => Some(*i as f64),
        Node::Real(t) => t.trim().parse().ok(),
        _ => None,
    }
}

impl DeviceInfo {
    /// From the `Value` dicts of a global GetValue and of the disk usage domain.
    pub fn from_values(global: Option<&Node>, disk: Option<&Node>) -> DeviceInfo {
        let s = |k: &str| global.and_then(|g| g.get_string(k)).map(str::to_owned).filter(|v| !v.is_empty());
        let model_number = match (s("ModelNumber"), s("RegionInfo")) {
            (Some(m), Some(r)) => Some(format!("{m}{r}")),
            (m, _) => m,
        };
        let d = |k: &str| disk.and_then(|d| usbmux::get_int(d, k));
        DeviceInfo {
            name: s("DeviceName"),
            product_type: s("ProductType"),
            model_number,
            ios_version: s("ProductVersion"),
            build: s("BuildVersion"),
            hardware_model: s("HardwareModel"),
            device_class: s("DeviceClass"),
            bluetooth_address: s("BluetoothAddress"),
            unique_device_id: s("UniqueDeviceID"),
            time_zone: s("TimeZone"),
            time: global.and_then(|g| g.get("TimeIntervalSince1970")).and_then(real),
            tz_offset: global.and_then(|g| g.get("TimeZoneOffsetFromUTC")).and_then(real).map(|v| v as i32),
            uses_24h: global.and_then(|g| match g.get("Uses24HourClock")? {
                Node::Bool(b) => Some(*b),
                _ => None,
            }),
            storage_total: d("TotalDiskCapacity").or_else(|| d("TotalDataCapacity")),
            storage_free: d("AmountDataAvailable").or_else(|| d("TotalDataAvailable")),
            received: Some(std::time::SystemTime::now()),
        }
    }

    pub fn is_empty(&self) -> bool {
        DeviceInfo { received: None, ..self.clone() } == DeviceInfo::default()
    }

    /// .NET time pattern from the 24-hour setting, as the app's `timePattern`.
    pub fn time_pattern(&self) -> Option<&'static str> {
        self.uses_24h.map(|h| if h { "HH:mm" } else { "h:mm" })
    }

    /// Unix seconds now on the phone's clock, run on from when it was read.
    pub fn time_at(&self, now: std::time::SystemTime) -> Option<f64> {
        let since = now.duration_since(self.received?).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        Some(self.time? + since)
    }
}

/// Retries every 2 s until `stop` flips to true; sends StopSession before returning.
pub async fn run(mux: String, tx: UnboundedSender<Event>, log: Logger, mut stop: watch::Receiver<bool>) {
    let mut events = datalink::Link::global().events();
    while !*stop.borrow() {
        if let Err(e) = session(&mux, &tx, &log, &mut stop).await {
            log.log(format!("battery: {e:#}"));
        }
        if tx.send(Event::Lockdown(None)).is_err() || tx.send(Event::Info(None)).is_err() {
            return;
        }
        // a stop the session saw is marked read: `changed` below would sit out the whole retry
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            _ = stop.changed() => {}
            _ = tokio::time::sleep(RETRY) => {}
            _ = cable_event(&mut events) => {}
        }
    }
}

/// The data link saw the cable come up or become active (AMDS sees the phone by then).
async fn cable_event(events: &mut tokio::sync::broadcast::Receiver<datalink::Event>) {
    use datalink::{Event as E, Kind};
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match events.recv().await {
            Ok(E::Up { transport, .. }) | Ok(E::Active { transport: Some(transport), .. }) if transport.kind == Kind::Wired => return,
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            // no link events: the timer alone
            Err(RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

async fn step<T>(deadline: Instant, what: &str, f: impl Future<Output = std::io::Result<T>>) -> Result<T> {
    match timeout_at(deadline, f).await {
        Err(_) => bail!("{what} timed out"),
        Ok(r) => r.with_context(|| what.to_owned()),
    }
}

async fn session(mux: &str, tx: &UnboundedSender<Event>, log: &Logger, stop: &mut watch::Receiver<bool>) -> Result<()> {
    let opened = tokio::select! {
        r = open_session(mux, log) => r?,
        // no session yet, so nothing to end: a stop does not wait for the phone's answers
        _ = stop.wait_for(|s| *s) => return Ok(()),
    };
    let Some((mut s, session_id)) = opened else { return Ok(()) };

    log.log("battery: lockdown session open");
    let result = match read_info(&mut s, log).await {
        Ok(info) => {
            if !info.is_empty() {
                let _ = tx.send(Event::Info(Some(info)));
            }
            poll(&mut s, tx, log, stop).await
        }
        Err(e) => Err(e),
    };

    let bye = Writer::default()
        .kv("Label", LABEL)
        .kv("Request", "StopSession")
        .kv("SessionID", session_id.as_str())
        .finish();
    let _ = timeout(Duration::from_secs(2), lockdown_request(&mut s, bye.as_bytes())).await;
    result
}

/// usbmux, the pairing record, StartSession and TLS: the open session and its id, or None when
/// there is no phone, no pairing or lockdown said no (logged).
async fn open_session(mux: &str, log: &Logger) -> Result<Option<(Box<dyn Io>, String)>> {
    let deadline = Instant::now() + SETUP_TIMEOUT;

    let device = step(deadline, "listing devices", async {
        let mut c = usbmux::connect_tcp(mux).await?;
        let r = usbmux::exchange(&mut c, usbmux::LOCKDOWN.request_with("ListDevices", &[]).as_bytes(), 1).await?;
        Ok(usbmux::first_usb_device(&r))
    })
    .await?;
    let Some((device_id, udid)) = device.and_then(|d| Some((d.id, d.serial?))) else {
        log.log("battery: no phone");
        return Ok(None);
    };

    // the pairing record and the lockdown connection are independent usbmux exchanges: one wait for both
    let (pair, raw) = tokio::join!(
        step(deadline, "reading the pairing record", read_pair_record(mux, &usbmux::LOCKDOWN, &udid)),
        step(deadline, "connecting to lockdown", async {
            let mut c = usbmux::connect_tcp(mux).await?;
            let msg = usbmux::LOCKDOWN.request_with(
                "Connect",
                &[
                    ("DeviceID", Node::Int(device_id)),
                    ("PortNumber", Node::Int(LOCKDOWN_PORT.swap_bytes() as i64)),
                ],
            );
            let r = usbmux::exchange(&mut c, msg.as_bytes(), 3).await?;
            Ok((usbmux::get_int(&r, "Number") == Some(0)).then_some(c))
        }),
    );
    let Some(pair) = pair? else {
        log.log("battery: no pairing record");
        return Ok(None);
    };
    let Some(pair) = pair else {
        log.log("battery: pairing record incomplete");
        return Ok(None);
    };
    let Some(mut raw_stream) = raw? else {
        log.log("battery: lockdown refused");
        return Ok(None);
    };

    let start = step(
        deadline,
        "starting the lockdown session",
        lockdown_request(
            &mut raw_stream,
            Writer::default()
                .kv("Label", LABEL)
                .kv("ProtocolVersion", "2")
                .kv("Request", "StartSession")
                .kv("HostID", pair.host_id.as_str())
                .kv("SystemBUID", pair.system_buid.as_str())
                .finish()
                .as_bytes(),
        ),
    )
    .await?;
    if let Some(err) = start.get_string("Error") {
        log.log(format!("battery: StartSession {err}"));
        return Ok(None);
    }
    let session_id = start.get_string("SessionID").unwrap_or("").to_owned();

    let s: Box<dyn Io> = if start.is_true("EnableSessionSSL") {
        let config = tls_config(&pair.host_cert_pem, &pair.host_key_pem)?;
        drop(pair);
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        // an IP address server name means no SNI
        let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
        let tls = step(
            deadline,
            "TLS handshake with lockdown",
            connector.connect(name, raw_stream),
        )
        .await?;
        Box::new(tls)
    } else {
        drop(pair);
        Box::new(raw_stream)
    };

    Ok(Some((s, session_id)))
}

async fn poll(
    s: &mut Box<dyn Io>,
    tx: &UnboundedSender<Event>,
    log: &Logger,
    stop: &mut watch::Receiver<bool>,
) -> Result<()> {
    let get = get_value_request();
    loop {
        let v = match timeout(POLL_TIMEOUT, lockdown_request(s, get.as_bytes())).await {
            Err(_) => bail!("GetValue got no answer within 5 s"),
            Ok(r) => r.context("GetValue")?,
        };
        if let Some(e) = v.get_string("Error") {
            log.log(format!("battery: GetValue {e}"));
            return Ok(());
        }
        // every poll, so the reading's age stays fresh
        if let Some(r) = Reading::from_value(v.get("Value"))
            && tx.send(Event::Lockdown(Some(r))).is_err()
        {
            return Ok(());
        }
        tokio::select! {
            _ = stop.changed() => return Ok(()),
            _ = tokio::time::sleep(POLL_EVERY) => {}
        }
    }
}

/// The global values and disk usage, once. A refused domain only leaves its fields empty.
async fn read_info(s: &mut Box<dyn Io>, log: &Logger) -> Result<DeviceInfo> {
    let mut values = Vec::new();
    for domain in [None, Some(DISK_DOMAIN)] {
        let req = info_request(domain);
        let v = match timeout(POLL_TIMEOUT, lockdown_request(s, req.as_bytes())).await {
            Err(_) => bail!("GetValue {} got no answer within 5 s", domain.unwrap_or("(global)")),
            Ok(r) => r.context("GetValue")?,
        };
        if let Some(e) = v.get_string("Error") {
            log.log(format!("info: GetValue {} {e}", domain.unwrap_or("(global)")));
        }
        values.push(v);
    }
    Ok(DeviceInfo::from_values(values[0].get("Value"), values[1].get("Value")))
}

fn info_request(domain: Option<&str>) -> String {
    let mut w = Writer::default();
    w.kv("Label", LABEL).kv("Request", "GetValue");
    if let Some(d) = domain {
        w.kv("Domain", d);
    }
    w.finish()
}

fn get_value_request() -> String {
    Writer::default()
        .kv("Label", LABEL)
        .kv("Request", "GetValue")
        .kv("Domain", DOMAIN)
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shape of a real GetValue reply for com.apple.mobile.battery (iOS 26).
    const GET_VALUE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Domain</key>
	<string>com.apple.mobile.battery</string>
	<key>Request</key>
	<string>GetValue</string>
	<key>Value</key>
	<dict>
		<key>BatteryCurrentCapacity</key>
		<integer>83</integer>
		<key>BatteryIsCharging</key>
		<true/>
		<key>ExternalChargeCapable</key>
		<true/>
		<key>ExternalConnected</key>
		<true/>
		<key>FullyCharged</key>
		<false/>
		<key>GasGaugeCapability</key>
		<true/>
		<key>HasBattery</key>
		<true/>
	</dict>
</dict>
</plist>
"#;

    #[test]
    fn reads_battery_domain() {
        let v = usb::plist::parse_any(GET_VALUE.as_bytes()).unwrap();
        let r = Reading::from_value(v.get("Value")).unwrap();
        assert_eq!(
            r,
            Reading {
                percent: 83,
                charging: true,
                external_connected: true,
                fully_charged: false
            }
        );
    }

    #[test]
    fn no_capacity_no_reading() {
        let v = usb::plist::parse_any(GET_VALUE.replace("BatteryCurrentCapacity", "Other").as_bytes()).unwrap();
        assert!(Reading::from_value(v.get("Value")).is_none());
        assert!(Reading::from_value(None).is_none());
    }

    const GLOBAL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Request</key><string>GetValue</string><key>Value</key><dict>
<key>BluetoothAddress</key><string>a4:c3:f0:11:22:33</string>
<key>BuildVersion</key><string>23B85</string>
<key>DeviceClass</key><string>iPhone</string>
<key>DeviceName</key><string>Sam's iPhone</string>
<key>HardwareModel</key><string>D73AP</string>
<key>ModelNumber</key><string>MQ0T3</string>
<key>ProductType</key><string>iPhone15,2</string>
<key>ProductVersion</key><string>26.1</string>
<key>RegionInfo</key><string>LL/A</string>
<key>TimeIntervalSince1970</key><real>1796740205.25</real>
<key>TimeZone</key><string>America/New_York</string>
<key>TimeZoneOffsetFromUTC</key><real>-18000</real>
<key>Uses24HourClock</key><false/>
</dict></dict></plist>"#;
    const DISK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Domain</key><string>com.apple.disk_usage</string><key>Value</key><dict>
<key>AmountDataAvailable</key><integer>51234567890</integer>
<key>TotalDiskCapacity</key><integer>128000000000</integer>
</dict></dict></plist>"#;

    #[test]
    fn reads_device_info() {
        let g = usb::plist::parse_any(GLOBAL.as_bytes()).unwrap();
        let d = usb::plist::parse_any(DISK.as_bytes()).unwrap();
        let i = DeviceInfo::from_values(g.get("Value"), d.get("Value"));
        assert_eq!(i.name.as_deref(), Some("Sam's iPhone"));
        assert_eq!(i.product_type.as_deref(), Some("iPhone15,2"));
        assert_eq!(i.bluetooth_address.as_deref(), Some("a4:c3:f0:11:22:33"));
        assert_eq!(i.model_number.as_deref(), Some("MQ0T3LL/A"));
        assert_eq!((i.ios_version.as_deref(), i.build.as_deref()), (Some("26.1"), Some("23B85")));
        assert_eq!(i.time, Some(1_796_740_205.25));
        assert_eq!(i.tz_offset, Some(-18000));
        assert_eq!(i.time_pattern(), Some("h:mm"));
        assert_eq!((i.storage_total, i.storage_free), (Some(128_000_000_000), Some(51_234_567_890)));
        assert!(!i.is_empty());
        let t = i.received.unwrap() + Duration::from_secs(3);
        assert_eq!(i.time_at(t), Some(1_796_740_208.25));
        // a refused domain (no Value) leaves only its fields empty
        let i = DeviceInfo::from_values(None, d.get("Value"));
        assert!(i.name.is_none() && i.storage_total.is_some());
        assert!(DeviceInfo::from_values(None, None).is_empty());
    }

    #[test]
    fn info_request_bytes() {
        assert!(info_request(None).contains("<key>Request</key><string>GetValue</string></dict>"));
        assert!(info_request(Some(DISK_DOMAIN)).contains("<key>Domain</key><string>com.apple.disk_usage</string>"));
    }

    #[test]
    fn get_value_request_bytes() {
        let x = get_value_request();
        assert!(x.ends_with(
            "<plist version=\"1.0\"><dict><key>Label</key><string>statusmirror</string><key>Request</key><string>GetValue</string>\
<key>Domain</key><string>com.apple.mobile.battery</string></dict></plist>\n"
        ));
    }
}
