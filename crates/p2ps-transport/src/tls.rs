//! Shared TLS 1.3 configuration (DESIGN §5): identical provider (ring), single cipher suite
//! TLS13_AES_128_GCM_SHA256, ECDSA P-256 self-signed cert, no resumption / 0-RTT, for both
//! QUIC and TCP arms.

use crate::TlsMaterial;
use rustls::client::Resumption;
use rustls::crypto::{ring, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io;
use std::sync::Arc;

pub const SERVER_NAME: &str = "p2ps";

pub(crate) fn generate() -> io::Result<TlsMaterial> {
    let ck = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
        .map_err(io::Error::other)?;
    Ok(TlsMaterial {
        cert_der: ck.cert.der().to_vec(),
        key_der: ck.key_pair.serialize_der(),
    })
}

/// ring provider restricted to exactly one cipher suite, TLS13_AES_128_GCM_SHA256.
fn provider() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        cipher_suites: vec![ring::cipher_suite::TLS13_AES_128_GCM_SHA256],
        ..ring::default_provider()
    })
}

fn cert(m: &TlsMaterial) -> CertificateDer<'static> {
    CertificateDer::from(m.cert_der.clone())
}

/// rustls server config (ALPN set by caller).
pub fn server_config(m: &TlsMaterial, alpn: &[u8]) -> io::Result<rustls::ServerConfig> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(m.key_der.clone()));
    let mut c = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![cert(m)], key)
        .map_err(io::Error::other)?;
    c.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    c.send_tls13_tickets = 0;
    c.max_early_data_size = 0;
    c.alpn_protocols = vec![alpn.to_vec()];
    Ok(c)
}

/// rustls client config trusting exactly the run's cert.
pub fn client_config(m: &TlsMaterial, alpn: &[u8]) -> io::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert(m)).map_err(io::Error::other)?;
    let mut c = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    c.resumption = Resumption::disabled();
    c.enable_early_data = false;
    c.alpn_protocols = vec![alpn.to_vec()];
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_pin_single_suite_and_no_resumption() {
        let m = generate().unwrap();
        let s = server_config(&m, b"x").unwrap();
        let c = client_config(&m, b"x").unwrap();
        for p in [s.crypto_provider(), c.crypto_provider()] {
            assert_eq!(p.cipher_suites.len(), 1);
            assert_eq!(
                p.cipher_suites[0].suite(),
                rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
            );
        }
        assert_eq!(s.send_tls13_tickets, 0);
        assert_eq!(s.alpn_protocols, vec![b"x".to_vec()]);
        assert!(!c.enable_early_data);
    }

    #[test]
    fn rejects_garbage_key() {
        let mut m = generate().unwrap();
        m.key_der = vec![1, 2, 3];
        assert!(server_config(&m, b"x").is_err());
    }
}
