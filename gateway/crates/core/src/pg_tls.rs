//! TLS for the gateway's own connections to PostgreSQL: the proxy's state database and role
//! monitor, and the agent's monitor URL. The relay never uses it; a client's TLS to PostgreSQL is
//! the client's own.
//!
//! The URL's `sslmode` decides whether there is TLS at all, as in libpq: `disable` never,
//! `prefer` (the default) when the server offers it, `require` always. Unlike libpq, `require`
//! also checks the server's certificate and its name, against the system's certificates or a CA
//! file, which libpq does only for `verify-full`: tokio-postgres reads no other `sslmode`. Under
//! `prefer` the certificate is checked only when a CA file is given, so that a server with a
//! self-signed certificate, as Debian and Ubuntu install PostgreSQL, keeps working without one.
//! A server never offers TLS over a Unix socket, so there `prefer` goes without it and `require`
//! fails.

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::config::SslMode;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream as RustlsStream;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};

/// The certificates in the PEM file at `path`, to check a server's against.
///
/// # Errors
///
/// When the file cannot be read or holds no certificate.
pub fn ca_roots(path: &Path) -> Result<RootCertStore, String> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("cannot read certificates from {}: {e}", path.display()))?;
    let mut roots = RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(format!("{} holds no certificate", path.display()));
    }
    Ok(roots)
}

/// The TLS a connection made with a `tokio_postgres::Config` uses, as its `sslmode` and
/// `ca_file` decide. Pass it where tokio-postgres takes `NoTls`.
#[derive(Clone)]
pub struct PgTls {
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for PgTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgTls").finish_non_exhaustive()
    }
}

impl PgTls {
    /// The TLS for connections made with `config`: certificates checked against `ca_file`, or
    /// against the system's under `sslmode=require`, and not checked otherwise.
    ///
    /// # Errors
    ///
    /// When `ca_file` cannot be read, or `require` finds no certificates in the system to check
    /// against.
    pub fn new(config: &tokio_postgres::Config, ca_file: Option<&Path>) -> Result<Self, String> {
        let provider = Arc::new(ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?;
        let roots = match ca_file {
            Some(path) => Some(ca_roots(path)?),
            None if config.get_ssl_mode() == SslMode::Require => Some(system_roots()?),
            None => None,
        };
        let config = match roots {
            Some(roots) => builder.with_root_certificates(roots).with_no_client_auth(),
            None => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Unchecked(provider)))
                .with_no_client_auth(),
        };
        Ok(PgTls {
            config: Arc::new(config),
        })
    }
}

/// The operating system's certificates.
fn system_roots() -> Result<RootCertStore, String> {
    let found = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        return Err(format!(
            "sslmode=require checks the server's certificate, and the system offers none to check it \
             against ({} errors); give a CA file",
            found.errors.len()
        ));
    }
    Ok(roots)
}

/// Takes any certificate, for `prefer` without a CA file, as libpq does. The handshake's own
/// signatures are still checked, so the session is encrypted to whoever holds the certificate's
/// key; who that is goes unchecked.
#[derive(Debug)]
struct Unchecked(Arc<CryptoProvider>);

impl ServerCertVerifier for Unchecked {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl<S> MakeTlsConnect<S> for PgTls
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgTlsStream<S>;
    type TlsConnect = PgTlsConnect;
    type Error = io::Error;

    /* Over a Unix socket the domain is empty, and the server answers the SSLRequest with N, so
    the name is checked only when a handshake really starts. */
    fn make_tls_connect(&mut self, domain: &str) -> Result<PgTlsConnect, io::Error> {
        Ok(PgTlsConnect {
            config: self.config.clone(),
            domain: domain.to_string(),
        })
    }
}

/// One connection's TLS handshake, to the host it is for.
pub struct PgTlsConnect {
    config: Arc<ClientConfig>,
    domain: String,
}

impl<S> TlsConnect<S> for PgTlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgTlsStream<S>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<PgTlsStream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let name = ServerName::try_from(self.domain.clone())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{}: {e}", self.domain)))?;
            let stream = TlsConnector::from(self.config).connect(name, stream).await?;
            Ok(PgTlsStream(stream))
        })
    }
}

/// A connection to PostgreSQL inside TLS.
pub struct PgTlsStream<S>(RustlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for PgTlsStream<S> {
    /// `tls-server-end-point`, so that SCRAM proves the server holds the key of the certificate
    /// this connection saw, as PostgreSQL's `SCRAM-SHA-256-PLUS` checks. With
    /// `channel_binding=require` that stops a man in the middle even where the certificate goes
    /// unchecked, since his certificate hashes differently. Under the default, `prefer`, he can
    /// still refuse TLS, or present a certificate with nothing to bind to, and the login goes on
    /// unbound.
    fn channel_binding(&self) -> ChannelBinding {
        let (_, connection) = self.0.get_ref();
        connection
            .peer_certificates()
            .and_then(<[_]>::first)
            .and_then(|cert| end_point_hash(cert))
            .map_or_else(ChannelBinding::none, ChannelBinding::tls_server_end_point)
    }
}

/// The `tls-server-end-point` channel binding data of a server's certificate (RFC 5929): the
/// certificate hashed with its own signature's hash, SHA-256 in place of MD5 or SHA-1. `None`
/// for Ed25519, which names no hash and which PostgreSQL does not bind to either, for RSA-PSS,
/// whose hash sits in parameters this does not read, and for SHA-224, which ring lacks; SCRAM
/// then goes without channel binding, and `channel_binding=require` refuses the server.
pub fn end_point_hash(cert: &[u8]) -> Option<Vec<u8>> {
    use ::ring::digest::{SHA256, SHA384, SHA512, digest};

    let (body, _) = der(cert, 0x30)?;
    let (_, after_tbs) = der(body, 0x30)?;
    let (algorithm, _) = der(after_tbs, 0x30)?;
    let (oid, _) = der(algorithm, 0x06)?;
    // 1.2.840.113549.1.1.n, RSA with a hash; 1.2.840.10045.4.x, ECDSA with one.
    const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
    const ECDSA_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01];
    const ECDSA_SHA2: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03];
    let hash = match oid {
        [rsa @ .., n] if rsa == RSA => match n {
            // md5, sha1, sha256
            4 | 5 | 11 => &SHA256,
            12 => &SHA384,
            13 => &SHA512,
            _ => return None,
        },
        _ if oid == ECDSA_SHA1 => &SHA256,
        [ecdsa @ .., n] if ecdsa == ECDSA_SHA2 => match n {
            2 => &SHA256,
            3 => &SHA384,
            4 => &SHA512,
            _ => return None,
        },
        _ => return None,
    };
    Some(digest(hash, cert).as_ref().to_vec())
}

/// The contents of the DER element with `tag` at the start of `input`, and what follows it.
fn der(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&found, rest) = input.split_first()?;
    if found != tag {
        return None;
    }
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = match first {
        0..=0x7f => (usize::from(first), rest),
        0x81..=0x84 => {
            let n = usize::from(first & 0x7f);
            let bytes = rest.get(..n)?;
            let len = bytes.iter().fold(0usize, |len, b| (len << 8) | usize::from(*b));
            (len, &rest[n..])
        }
        _ => return None,
    };
    (rest.len() >= len).then(|| rest.split_at(len))
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PgTlsStream<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PgTlsStream<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::ring::digest::{SHA256, SHA384, digest};

    fn cert(algorithm: &'static rcgen::SignatureAlgorithm) -> Vec<u8> {
        let key = rcgen::KeyPair::generate_for(algorithm).unwrap();
        let params = rcgen::CertificateParams::new(vec!["db.example.com".to_string()]).unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    #[test]
    fn hashes_a_certificate_with_its_signatures_hash() {
        let p256 = cert(&rcgen::PKCS_ECDSA_P256_SHA256);
        assert_eq!(end_point_hash(&p256), Some(digest(&SHA256, &p256).as_ref().to_vec()));
        let p384 = cert(&rcgen::PKCS_ECDSA_P384_SHA384);
        assert_eq!(end_point_hash(&p384), Some(digest(&SHA384, &p384).as_ref().to_vec()));
        // PostgreSQL binds to no Ed25519 certificate, having no hash to take.
        assert_eq!(end_point_hash(&cert(&rcgen::PKCS_ED25519)), None);
    }

    #[test]
    fn reads_the_signature_algorithm_of_rsa_certificates() {
        // The DER of a certificate cut down to what is read: an empty tbsCertificate, then the
        // algorithm. sha1WithRSAEncryption binds with SHA-256, sha512WithRSAEncryption with SHA-512.
        let with = |last: u8| {
            let algorithm = [
                0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, last, 0x05, 0x00,
            ];
            let mut body = vec![0x30, 0x00];
            body.extend_from_slice(&algorithm);
            let mut cert = vec![0x30, body.len() as u8];
            cert.extend(body);
            cert
        };
        let sha1 = with(5);
        assert_eq!(end_point_hash(&sha1), Some(digest(&SHA256, &sha1).as_ref().to_vec()));
        let sha512 = with(13);
        assert_eq!(end_point_hash(&sha512).map(|h| h.len()), Some(64));
        // RSASSA-PSS names its hash in parameters PostgreSQL does not read.
        assert_eq!(end_point_hash(&with(10)), None);
        assert_eq!(end_point_hash(&sha1[..sha1.len() - 3]), None);
        assert_eq!(end_point_hash(b""), None);
    }

    #[test]
    fn reads_long_der_lengths() {
        let mut long = vec![0x04, 0x82, 0x01, 0x00];
        long.extend(std::iter::repeat_n(7u8, 256));
        long.push(0xff);
        let (content, rest) = der(&long, 0x04).unwrap();
        assert_eq!((content.len(), rest), (256, &[0xff][..]));
        assert_eq!(der(&long[..100], 0x04), None);
        assert_eq!(der(&[0x04, 0x85, 1, 1, 1, 1, 1], 0x04), None);
        assert_eq!(der(&long, 0x30), None);
    }
}
