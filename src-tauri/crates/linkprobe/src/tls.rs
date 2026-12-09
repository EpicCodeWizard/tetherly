//! The self-signed certificate behind tls, https, wss, quic and quicdg, and the SHA-256 pin
//! the phone checks (the `cert` field of the PC's blob).

use crate::methods::consts::{ALPN, SNI};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Clone)]
pub struct Cert {
    pub der: Vec<u8>,
    pub key_pkcs8: Vec<u8>,
    /// Lowercase hex SHA-256 of the DER certificate.
    pub pin: String,
}

impl Cert {
    /// ECDSA P-256, CN p2ptest-<who>, SAN p2ptest, valid 30 days from yesterday.
    pub fn generate(who: &str) -> Result<Cert, String> {
        let key = rcgen::KeyPair::generate().map_err(|e| e.to_string())?;
        let mut p = rcgen::CertificateParams::new(vec![SNI.to_string()]).map_err(|e| e.to_string())?;
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name.push(rcgen::DnType::CommonName, format!("p2ptest-{who}"));
        let now = std::time::SystemTime::now();
        p.not_before = (now - std::time::Duration::from_secs(86_400)).into();
        p.not_after = (now + std::time::Duration::from_secs(30 * 86_400)).into();
        let cert = p.self_signed(&key).map_err(|e| e.to_string())?;
        Ok(Cert::from_parts(cert.der().to_vec(), key.serialize_der()))
    }

    pub fn from_parts(der: Vec<u8>, key_pkcs8: Vec<u8>) -> Cert {
        let pin = crate::wire::hex(&Sha256::digest(&der));
        Cert { der, key_pkcs8, pin }
    }

    fn chain(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        (
            vec![CertificateDer::from(self.der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8.clone())),
        )
    }

    pub fn server_config(&self, alpn: Option<&[u8]>) -> Result<Arc<rustls::ServerConfig>, String> {
        let (chain, key) = self.chain();
        let mut c = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|e| e.to_string())?;
        if let Some(a) = alpn {
            c.alpn_protocols = vec![a.to_vec()];
        }
        Ok(Arc::new(c))
    }

    pub fn quic_server(&self) -> Result<quinn::ServerConfig, String> {
        let (chain, key) = self.chain();
        let mut c = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|e| e.to_string())?;
        c.alpn_protocols = vec![ALPN.to_vec()];
        let qc = quinn::crypto::rustls::QuicServerConfig::try_from(c).map_err(|e| e.to_string())?;
        let mut sc = quinn::ServerConfig::with_crypto(Arc::new(qc));
        sc.transport_config(Arc::new(transport()));
        Ok(sc)
    }
}

pub fn transport() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(std::time::Duration::from_secs(30).try_into().expect("30 s fits")));
    t.datagram_receive_buffer_size(Some(1 << 20));
    t.keep_alive_interval(Some(std::time::Duration::from_secs(5)));
    t
}

pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Accepts exactly the certificate whose SHA-256 is `pin` (what the phone app does).
#[derive(Debug)]
pub struct PinVerifier {
    pin: String,
    provider: Arc<CryptoProvider>,
}

impl PinVerifier {
    pub fn new(pin: &str) -> Arc<PinVerifier> {
        Arc::new(PinVerifier { pin: pin.to_ascii_lowercase(), provider: provider() })
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if crate::wire::hex(&Sha256::digest(end_entity.as_ref())) == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate pin mismatch".into()))
        }
    }

    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub fn client_config(pin: &str, alpn: Option<&[u8]>) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut c = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(PinVerifier::new(pin))
        .with_no_client_auth();
    if let Some(a) = alpn {
        c.alpn_protocols = vec![a.to_vec()];
    }
    Ok(Arc::new(c))
}

pub fn quic_client(pin: &str) -> Result<quinn::ClientConfig, String> {
    let mut c = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(PinVerifier::new(pin))
        .with_no_client_auth();
    c.alpn_protocols = vec![ALPN.to_vec()];
    let qc = quinn::crypto::rustls::QuicClientConfig::try_from(c).map_err(|e| e.to_string())?;
    let mut cc = quinn::ClientConfig::new(Arc::new(qc));
    cc.transport_config(Arc::new(transport()));
    Ok(cc)
}

pub fn server_name() -> ServerName<'static> {
    ServerName::try_from(SNI).expect("valid name")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pinned_tls_round_trip_and_mismatch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let cert = Cert::generate("win").unwrap();
        assert_eq!(cert.pin.len(), 64);
        let acc = tokio_rustls::TlsAcceptor::from(cert.server_config(None).unwrap());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (s, _) = l.accept().await.unwrap();
                if let Ok(mut t) = acc.accept(s).await {
                    let mut b = [0u8; 2];
                    t.read_exact(&mut b).await.unwrap();
                    t.write_all(&b).await.unwrap();
                }
            }
        });
        let conn = tokio_rustls::TlsConnector::from(client_config(&cert.pin, None).unwrap());
        let mut t = conn.connect(server_name(), tokio::net::TcpStream::connect(addr).await.unwrap()).await.unwrap();
        t.write_all(b"hi").await.unwrap();
        let mut b = [0u8; 2];
        t.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"hi");
        let bad = tokio_rustls::TlsConnector::from(client_config(&"0".repeat(64), None).unwrap());
        assert!(bad.connect(server_name(), tokio::net::TcpStream::connect(addr).await.unwrap()).await.is_err());
    }
}
