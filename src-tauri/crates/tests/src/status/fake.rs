//! A loopback fake of the phone side: a usbmux server (the AMDS protocol) that hands out a fake
//! device, a fake pairing record generated for the test and lockdownd on 62078 (optionally with
//! TLS and a required client certificate), plus the app's "status" service on the data link's
//! fake phone (`datalink::testing`). Binds 127.0.0.1 only.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use plist::{Dictionary, Value};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OwnedMutexGuard;

use datalink::testing::FakePhone;
use tetherly_ios::status::SERVICE;

// Shaped like StatusModel.snapshot() output (sorted keys, "\/" escapes).
pub const APP_LINE_A: &str = r#"{"charging":true,"debug":[{"name":"batteryLevel (Swift description)","source":"UIDevice","value":"0.85"},{"name":"Current\/Max x 100","source":"IOPS[0]","value":"85"}],"exact":true,"full":false,"hour24":false,"lowPower":false,"note":"","percent":85,"pluggedIn":true,"time":1762790512.1234569,"timePattern":"h:mm","tzOffset":-18000,"v":2}"#;
pub const APP_LINE_B: &str = r#"{"charging":false,"debug":[],"exact":false,"full":false,"hour24":true,"lowPower":true,"note":"disabled after a crash","percent":80,"pluggedIn":true,"time":1762790513.5,"timePattern":"HH:mm","tzOffset":3600,"v":2}"#;

#[derive(Clone)]
pub struct Opts {
    /// The phone on the cable: usbmux lists it and lockdownd answers.
    pub device: bool,
    /// The fake phone's data link (transport `wifi:loopback`) is up.
    pub wifi: bool,
    /// The app serves "status" on the link.
    pub app: bool,
    pub tls: bool,
    pub battery: Vec<i64>,
    /// Alternate the two app lines every 500 ms (Low Power Mode flips each time).
    pub cycle: bool,
    /// After 1.5 s on the Nth status channel (1-based), take the link down for 2 s, as if the app
    /// was swiped away and opened again (the app is the phone end of the data link).
    pub drop_conn: Option<usize>,
}

impl Opts {
    /// No cable and no link.
    pub fn no_phone() -> Opts {
        Opts { device: false, wifi: false, ..Default::default() }
    }

    /// Wi-Fi only: the link and the app, no cable (so no lockdown).
    pub fn wifi_only() -> Opts {
        Opts { device: false, ..Default::default() }
    }

    /// Cable only: lockdown, no link.
    pub fn cable_only() -> Opts {
        Opts { wifi: false, ..Default::default() }
    }
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            device: true,
            wifi: true,
            app: true,
            tls: true,
            battery: vec![83],
            cycle: false,
            drop_conn: None,
        }
    }
}

#[derive(Default, Debug)]
pub struct Seen {
    pub mux: Vec<(u32, String)>,
    pub lockdown: Vec<String>,
    pub client_cert: bool,
    pub stop_session: bool,
}

pub struct Fake {
    pub addr: String,
    pub seen: Arc<Mutex<Seen>>,
    /// The fake phone and the link are process-wide: one fake at a time.
    _turn: OwnedMutexGuard<()>,
}

static TURN: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();

pub async fn start(opts: Opts) -> Fake {
    let turn = TURN.get_or_init(Arc::default).clone().lock_owned().await;
    let phone = FakePhone::global();
    if opts.wifi {
        phone.plug().expect("the fake phone's link");
    } else {
        phone.unplug();
    }
    if opts.wifi && opts.app {
        serve_app(phone, opts.clone());
    } else {
        phone.unserve(SERVICE);
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let host = rcgen::generate_simple_self_signed(vec!["host".into()]).unwrap();
    let pair = Arc::new((host.cert.pem(), host.key_pair.serialize_pem()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((c, _)) = l.accept().await else { return };
            tokio::spawn(serve(c, opts.clone(), s2.clone(), pair.clone()));
        }
    });
    Fake { addr, seen, _turn: turn }
}

fn serve_app(phone: &'static FakePhone, o: Opts) {
    let mut svc = phone.serve(SERVICE);
    tokio::spawn(async move {
        let mut n = 0;
        // ends when a later fake takes the service over
        while let Some(a) = svc.next().await {
            n += 1;
            let (cycle, drop) = (o.cycle, o.drop_conn == Some(n));
            tokio::spawn(async move {
                let mut io = a.io;
                if !drop {
                    return app(&mut io, cycle).await;
                }
                let _ = tokio::time::timeout(Duration::from_millis(1500), app(&mut io, cycle)).await;
                let _ = tokio::task::spawn_blocking(|| {
                    let p = FakePhone::global();
                    p.unplug();
                    std::thread::sleep(Duration::from_secs(2));
                    let _ = p.plug();
                })
                .await;
            });
        }
    });
}

async fn read_mux(c: &mut TcpStream) -> Option<(u32, Value)> {
    let mut h = [0u8; 16];
    c.read_exact(&mut h).await.ok()?;
    let len = u32::from_le_bytes(h[0..4].try_into().unwrap()) as usize - 16;
    let tag = u32::from_le_bytes(h[12..16].try_into().unwrap());
    let mut b = vec![0u8; len];
    c.read_exact(&mut b).await.ok()?;
    Some((tag, Value::from_reader(std::io::Cursor::new(b)).ok()?))
}

fn xml(v: Value) -> Vec<u8> {
    let mut b = Vec::new();
    v.to_writer_xml(&mut b).unwrap();
    b
}

async fn write_mux(c: &mut TcpStream, tag: u32, d: Dictionary) {
    let body = xml(Value::Dictionary(d));
    let mut h = Vec::with_capacity(16 + body.len());
    h.extend_from_slice(&((16 + body.len()) as u32).to_le_bytes());
    h.extend_from_slice(&1u32.to_le_bytes());
    h.extend_from_slice(&8u32.to_le_bytes());
    h.extend_from_slice(&tag.to_le_bytes());
    h.extend_from_slice(&body);
    let _ = c.write_all(&h).await;
}

fn dict(items: Vec<(&str, Value)>) -> Dictionary {
    let mut d = Dictionary::new();
    for (k, v) in items {
        d.insert(k.into(), v);
    }
    d
}

fn result(n: i64) -> Dictionary {
    dict(vec![
        ("MessageType", Value::String("Result".into())),
        ("Number", Value::Integer(n.into())),
    ])
}

async fn serve(mut c: TcpStream, o: Opts, seen: Arc<Mutex<Seen>>, pair: Arc<(String, String)>) {
    let Some((tag, msg)) = read_mux(&mut c).await else {
        return;
    };
    let d = msg.as_dictionary().unwrap();
    let kind = d.get("MessageType").and_then(Value::as_string).unwrap_or("").to_owned();
    seen.lock().unwrap().mux.push((tag, kind.clone()));
    match kind.as_str() {
        "ListDevices" => {
            let mut list = vec![];
            if o.device {
                let props = dict(vec![
                    ("ConnectionType", Value::String("USB".into())),
                    ("DeviceID", Value::Integer(4.into())),
                    ("SerialNumber", Value::String("00008110-FAKE".into())),
                ]);
                list.push(Value::Dictionary(dict(vec![
                    ("DeviceID", Value::Integer(4.into())),
                    ("MessageType", Value::String("Attached".into())),
                    ("Properties", Value::Dictionary(props)),
                ])));
            }
            write_mux(&mut c, tag, dict(vec![("DeviceList", Value::Array(list))])).await;
        }
        "ReadPairRecord" => {
            assert_eq!(d.get("PairRecordID").and_then(Value::as_string), Some("00008110-FAKE"));
            let rec = dict(vec![
                ("HostCertificate", Value::Data(pair.0.as_bytes().to_vec())),
                ("HostID", Value::String("FAKE-HOST-ID".into())),
                ("HostPrivateKey", Value::Data(pair.1.as_bytes().to_vec())),
                ("SystemBUID", Value::String("FAKE-BUID".into())),
            ]);
            write_mux(
                &mut c,
                tag,
                dict(vec![("PairRecordData", Value::Data(xml(Value::Dictionary(rec))))]),
            )
            .await;
        }
        "Connect" => {
            let port = (d.get("PortNumber").and_then(Value::as_signed_integer).unwrap() as u16).swap_bytes();
            assert_eq!(d.get("DeviceID").and_then(Value::as_signed_integer), Some(4));
            match port {
                62078 => {
                    write_mux(&mut c, tag, result(0)).await;
                    lockdownd(c, o, seen).await;
                }
                _ => write_mux(&mut c, tag, result(2)).await,
            }
        }
        _ => write_mux(&mut c, tag, result(1)).await,
    }
}

async fn app<S: AsyncWrite + Unpin>(c: &mut S, cycle: bool) {
    if cycle {
        for line in [APP_LINE_A, APP_LINE_B].iter().cycle() {
            if c.write_all(
                format!(
                    "{line}
"
                )
                .as_bytes(),
            )
            .await
            .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    for line in [APP_LINE_A, APP_LINE_B] {
        if c.write_all(format!("{line}\n").as_bytes()).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if c.write_all(format!("{APP_LINE_B}\n").as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn read_ld<S: AsyncRead + Unpin>(s: &mut S) -> Option<Dictionary> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await.ok()?;
    let mut b = vec![0u8; u32::from_be_bytes(len) as usize];
    s.read_exact(&mut b).await.ok()?;
    Value::from_reader(std::io::Cursor::new(b)).ok()?.into_dictionary()
}

async fn write_ld<S: AsyncWrite + Unpin>(s: &mut S, d: Dictionary) -> bool {
    let b = xml(Value::Dictionary(d));
    s.write_all(&(b.len() as u32).to_be_bytes()).await.is_ok()
        && s.write_all(&b).await.is_ok()
        && s.flush().await.is_ok()
}

async fn lockdownd(mut c: TcpStream, o: Opts, seen: Arc<Mutex<Seen>>) {
    let Some(start) = read_ld(&mut c).await else { return };
    assert_eq!(start.get("Request").and_then(Value::as_string), Some("StartSession"));
    assert_eq!(start.get("HostID").and_then(Value::as_string), Some("FAKE-HOST-ID"));
    assert_eq!(start.get("SystemBUID").and_then(Value::as_string), Some("FAKE-BUID"));
    assert_eq!(start.get("ProtocolVersion").and_then(Value::as_string), Some("2"));
    seen.lock().unwrap().lockdown.push("StartSession".into());
    let reply = dict(vec![
        ("EnableSessionSSL", Value::Boolean(o.tls)),
        ("Request", Value::String("StartSession".into())),
        ("SessionID", Value::String("FAKE-SESSION".into())),
    ]);
    if !write_ld(&mut c, reply).await {
        return;
    }
    if o.tls {
        let server = rcgen::generate_simple_self_signed(vec!["device".into()]).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(Arc::new(NeedClientCert(provider)))
            .with_single_cert(
                vec![CertificateDer::from(server.cert.der().to_vec())],
                PrivateKeyDer::from_pem_slice(server.key_pair.serialize_pem().as_bytes()).unwrap(),
            )
            .unwrap();
        let Ok(tls) = tokio_rustls::TlsAcceptor::from(Arc::new(cfg)).accept(c).await else {
            return;
        };
        seen.lock().unwrap().client_cert = tls.get_ref().1.peer_certificates().is_some_and(|c| !c.is_empty());
        session(tls, o, seen).await;
    } else {
        session(c, o, seen).await;
    }
}

async fn session<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, o: Opts, seen: Arc<Mutex<Seen>>) {
    let mut i = 0;
    while let Some(req) = read_ld(&mut s).await {
        let r = req.get("Request").and_then(Value::as_string).unwrap_or("").to_owned();
        seen.lock().unwrap().lockdown.push(r.clone());
        match r.as_str() {
            "GetValue" => {
                let domain = req.get("Domain").and_then(Value::as_string).map(str::to_owned);
                if domain.as_deref() != Some("com.apple.mobile.battery") {
                    // the general values, read once when the session opens
                    if !write_ld(&mut s, info_reply(domain.as_deref())).await {
                        return;
                    }
                    continue;
                }
                let pct = o.battery[i.min(o.battery.len() - 1)];
                i += 1;
                let v = dict(vec![
                    ("BatteryCurrentCapacity", Value::Integer(pct.into())),
                    ("BatteryIsCharging", Value::Boolean(true)),
                    ("ExternalConnected", Value::Boolean(true)),
                    ("FullyCharged", Value::Boolean(false)),
                ]);
                let reply = dict(vec![
                    ("Domain", Value::String("com.apple.mobile.battery".into())),
                    ("Request", Value::String("GetValue".into())),
                    ("Value", Value::Dictionary(v)),
                ]);
                if !write_ld(&mut s, reply).await {
                    return;
                }
            }
            "StopSession" => {
                assert_eq!(req.get("SessionID").and_then(Value::as_string), Some("FAKE-SESSION"));
                seen.lock().unwrap().stop_session = true;
                write_ld(&mut s, dict(vec![("Request", Value::String("StopSession".into()))])).await;
                return;
            }
            _ => return,
        }
    }
}

pub const DEVICE_NAME: &str = "Fake iPhone";
/// Seconds east of UTC the fake phone's clock runs at.
pub const TZ_OFFSET: i64 = 3600;

/// A global (no domain) or disk usage GetValue reply, shaped like iOS 26's.
fn info_reply(domain: Option<&str>) -> Dictionary {
    let v = match domain {
        None => dict(vec![
            ("BuildVersion", Value::String("23B85".into())),
            ("DeviceClass", Value::String("iPhone".into())),
            ("DeviceName", Value::String(DEVICE_NAME.into())),
            ("HardwareModel", Value::String("D73AP".into())),
            ("ModelNumber", Value::String("MQ0T3".into())),
            ("ProductType", Value::String("iPhone15,2".into())),
            ("ProductVersion", Value::String("26.1".into())),
            ("RegionInfo", Value::String("LL/A".into())),
            ("TimeIntervalSince1970", Value::Real(tetherly_ios::status::unix_now())),
            ("TimeZone", Value::String("Europe/Berlin".into())),
            ("TimeZoneOffsetFromUTC", Value::Real(TZ_OFFSET as f64)),
            ("Uses24HourClock", Value::Boolean(true)),
        ]),
        Some(_) => dict(vec![
            ("AmountDataAvailable", Value::Integer(50_000_000_000i64.into())),
            ("TotalDiskCapacity", Value::Integer(128_000_000_000i64.into())),
        ]),
    };
    let mut d = dict(vec![
        ("Request", Value::String("GetValue".into())),
        ("Value", Value::Dictionary(v)),
    ]);
    if let Some(x) = domain {
        d.insert("Domain".into(), Value::String(x.into()));
    }
    d
}

#[derive(Debug)]
struct NeedClientCert(Arc<CryptoProvider>);

impl ClientCertVerifier for NeedClientCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    // Checks that the client really signs with the pairing record's key.
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
