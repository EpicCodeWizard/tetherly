//! lockdownd on the mock phone: `QueryType`, `GetValue` (the general values, disk usage and the
//! battery domain), `StartSession` with TLS (the client certificate from the pairing record is
//! required) and `StopSession`. What device status reads on the cable.

use crate::usbmuxd::{dict, xml};
use crate::MockPhone;
use plist::{Dictionary, Value};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const HOST_ID: &str = "5E1F0C2A-MOCK-4C0A-9D11-HOSTPAIRING0";
pub const BUID: &str = "MOCK-SYSTEM-BUID-0001";
const SESSION: &str = "MOCK-LOCKDOWN-SESSION";

pub struct Pairing {
    pub host_cert_pem: String,
    pub host_key_pem: String,
    pub device_cert_pem: String,
    device_cert_der: Vec<u8>,
    device_key_pem: String,
}

/// The made-up pairing (host and device certificates), the same for the whole process.
pub fn pairing() -> &'static Pairing {
    static P: OnceLock<Pairing> = OnceLock::new();
    P.get_or_init(|| {
        let host = rcgen::generate_simple_self_signed(vec!["host".into()]).expect("host certificate");
        let dev = rcgen::generate_simple_self_signed(vec!["device".into()]).expect("device certificate");
        Pairing {
            host_cert_pem: host.cert.pem(),
            host_key_pem: host.key_pair.serialize_pem(),
            device_cert_pem: dev.cert.pem(),
            device_cert_der: dev.cert.der().to_vec(),
            device_key_pem: dev.key_pair.serialize_pem(),
        }
    })
}

async fn read_ld<S: AsyncRead + Unpin>(s: &mut S) -> Option<Dictionary> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await.ok()?;
    let n = u32::from_be_bytes(len) as usize;
    if n > 1 << 20 {
        return None;
    }
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).await.ok()?;
    Value::from_reader(std::io::Cursor::new(b)).ok()?.into_dictionary()
}

async fn write_ld<S: AsyncWrite + Unpin>(s: &mut S, d: Dictionary) -> bool {
    let b = xml(Value::Dictionary(d));
    let mut out = Vec::with_capacity(4 + b.len());
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(&b);
    s.write_all(&out).await.is_ok() && s.flush().await.is_ok()
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

/// A `GetValue` answer for `domain` (None: the general values).
fn get_value(m: &MockPhone, domain: Option<&str>, key: Option<&str>) -> Dictionary {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let c = &m.cfg;
    let v = match domain {
        None => dict(vec![
            ("BluetoothAddress", s("02:00:00:4d:4f:42")),
            ("BuildVersion", s(&c.build)),
            ("DeviceClass", s("iPhone")),
            ("DeviceColor", s("1")),
            ("DeviceName", s(&m.device_name())),
            ("HardwareModel", s(&c.hardware_model)),
            ("ModelNumber", s("MTUW3")),
            ("ProductName", s("iPhone OS")),
            ("ProductType", s(&c.product_type)),
            ("ProductVersion", s(&c.ios_version)),
            ("RegionInfo", s("LL/A")),
            ("SerialNumber", s("MOCKSERIAL01")),
            ("TimeIntervalSince1970", Value::Real(now)),
            ("TimeZone", s("America/New_York")),
            ("TimeZoneOffsetFromUTC", Value::Real(-18000.0)),
            ("UniqueDeviceID", s(&c.udid)),
            ("Uses24HourClock", Value::Boolean(false)),
        ]),
        Some("com.apple.mobile.battery") => {
            let pct = m.battery.load(Ordering::Relaxed) as i64;
            let charging = m.charging.load(Ordering::Relaxed);
            dict(vec![
                ("BatteryCurrentCapacity", Value::Integer(pct.into())),
                ("BatteryIsCharging", Value::Boolean(charging && pct < 100)),
                ("ExternalConnected", Value::Boolean(charging)),
                ("FullyCharged", Value::Boolean(pct >= 100)),
            ])
        }
        Some(_) => dict(vec![
            ("AmountDataAvailable", Value::Integer((c.storage_free as i64).into())),
            ("TotalDataAvailable", Value::Integer((c.storage_free as i64).into())),
            ("TotalDataCapacity", Value::Integer(((c.storage_total - 12_000_000_000) as i64).into())),
            ("TotalDiskCapacity", Value::Integer((c.storage_total as i64).into())),
        ]),
    };
    // one key asked for: its value alone, as lockdownd answers
    let value = match key.and_then(|k| v.get(k).cloned()) {
        Some(x) => x,
        None => Value::Dictionary(v),
    };
    let mut d = dict(vec![("Request", s("GetValue")), ("Value", value)]);
    if let Some(x) = domain {
        d.insert("Domain".into(), s(x));
    }
    if let Some(k) = key {
        d.insert("Key".into(), s(k));
    }
    d
}

pub async fn serve<S>(m: Arc<MockPhone>, mut c: S)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    loop {
        let Some(req) = read_ld(&mut c).await else { return };
        let r = req.get("Request").and_then(Value::as_string).unwrap_or("").to_owned();
        match r.as_str() {
            "QueryType" => {
                if !write_ld(&mut c, dict(vec![("Request", s("QueryType")), ("Type", s("com.apple.mobile.lockdown"))])).await {
                    return;
                }
            }
            "GetValue" => {
                let domain = req.get("Domain").and_then(Value::as_string).map(str::to_owned);
                let key = req.get("Key").and_then(Value::as_string).map(str::to_owned);
                if !write_ld(&mut c, get_value(&m, domain.as_deref(), key.as_deref())).await {
                    return;
                }
            }
            "StartSession" => {
                if req.get("HostID").and_then(Value::as_string) != Some(HOST_ID) {
                    let _ = write_ld(&mut c, dict(vec![("Request", s("StartSession")), ("Error", s("InvalidHostID"))])).await;
                    return;
                }
                m.stats.add(&m.stats.lockdown_sessions, 1);
                let reply = dict(vec![("EnableSessionSSL", Value::Boolean(true)), ("Request", s("StartSession")), ("SessionID", s(SESSION))]);
                if !write_ld(&mut c, reply).await {
                    return;
                }
                let Some(cfg) = tls_config() else { return };
                let Ok(tls) = tokio_rustls::TlsAcceptor::from(cfg).accept(c).await else { return };
                session(m, tls).await;
                return;
            }
            _ => {
                let _ = write_ld(&mut c, dict(vec![("Request", s(&r)), ("Error", s("UnknownRequest"))])).await;
                return;
            }
        }
    }
}

async fn session<S: AsyncRead + AsyncWrite + Unpin>(m: Arc<MockPhone>, mut s_: S) {
    while let Some(req) = read_ld(&mut s_).await {
        let r = req.get("Request").and_then(Value::as_string).unwrap_or("").to_owned();
        match r.as_str() {
            "GetValue" => {
                let domain = req.get("Domain").and_then(Value::as_string).map(str::to_owned);
                let key = req.get("Key").and_then(Value::as_string).map(str::to_owned);
                if !write_ld(&mut s_, get_value(&m, domain.as_deref(), key.as_deref())).await {
                    return;
                }
            }
            "StopSession" => {
                let _ = write_ld(&mut s_, dict(vec![("Request", s("StopSession"))])).await;
                return;
            }
            _ => {
                let _ = write_ld(&mut s_, dict(vec![("Request", s(&r)), ("Error", s("UnknownRequest"))])).await;
            }
        }
    }
}

fn tls_config() -> Option<Arc<rustls::ServerConfig>> {
    static CFG: OnceLock<Option<Arc<rustls::ServerConfig>>> = OnceLock::new();
    CFG.get_or_init(|| {
        let p = pairing();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .ok()?
            .with_client_cert_verifier(Arc::new(NeedClientCert(provider)))
            .with_single_cert(vec![CertificateDer::from(p.device_cert_der.clone())], PrivateKeyDer::from_pem_slice(p.device_key_pem.as_bytes()).ok()?)
            .ok()?;
        Some(Arc::new(cfg))
    })
    .clone()
}

/// Any client certificate, as long as the client signs with its key.
#[derive(Debug)]
struct NeedClientCert(Arc<CryptoProvider>);

impl ClientCertVerifier for NeedClientCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: UnixTime) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
