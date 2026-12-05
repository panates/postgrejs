//! TLS for `wss://`: the proxy's certificate and key, read from PEM files.

use std::path::Path;
use std::sync::Arc;

use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::Error;

/// A TLS server configuration from a PEM certificate chain (the proxy's certificate first, then
/// any intermediates) and a PEM private key (PKCS#8, PKCS#1 or SEC1).
///
/// The files are read once, when this is called. A running relay takes a renewed certificate
/// through [`crate::Live::set_tls`].
///
/// # Errors
///
/// When a file cannot be read, holds no certificate or key, or the key does not match the
/// certificate.
// rustls on ring rather than its default aws-lc-rs: ring needs nothing but a C compiler, which
// keeps the musl and Windows release builds free of cmake and NASM.
pub fn server_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, Error> {
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("cannot read certificates from {}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!("{} holds no certificate", cert.display()).into());
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("cannot read a private key from {}: {e}", key.display()))?;
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("the certificate and key do not go together: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}
