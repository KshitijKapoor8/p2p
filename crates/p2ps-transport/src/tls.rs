//! Shared TLS 1.3 configuration (DESIGN §5): identical provider (ring), single cipher suite
//! TLS13_AES_128_GCM_SHA256, ECDSA P-256 self-signed cert, no resumption / 0-RTT, for both
//! QUIC and TCP arms.

use crate::TlsMaterial;
use std::io;

pub const SERVER_NAME: &str = "p2ps";

pub(crate) fn generate() -> io::Result<TlsMaterial> {
    let ck = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
        .map_err(io::Error::other)?;
    Ok(TlsMaterial {
        cert_der: ck.cert.der().to_vec(),
        key_der: ck.key_pair.serialize_der(),
    })
}

/// rustls server config (ALPN set by caller).
pub fn server_config(_m: &TlsMaterial, _alpn: &[u8]) -> io::Result<rustls::ServerConfig> {
    todo!("rust-implementer: transport")
}

/// rustls client config trusting exactly the run's cert.
pub fn client_config(_m: &TlsMaterial, _alpn: &[u8]) -> io::Result<rustls::ClientConfig> {
    todo!("rust-implementer: transport")
}
