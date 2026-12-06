//! Opening a tunnel: TCP to the proxy's agents' listener, TLS for `wss://`, the WebSocket
//! handshake with the registration key, yamux inside it, and the `hello` on the control stream.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{WebSocket, WebSocketError, handshake};
use futures_util::StreamExt;
use http_body_util::Empty;
use hyper::Request;
use hyper::header::{AUTHORIZATION, CONNECTION, HOST, SEC_WEBSOCKET_PROTOCOL, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use postgrejs_gateway_core::tunnel::{byte_stream, receive, send, yamux_config};
use postgrejs_gateway_protocol::TUNNEL_SUBPROTOCOL;
use postgrejs_gateway_protocol::control::{Decoder, Message};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_yamux::{Session, StreamHandle};

use crate::config::Gateway;

/// How long the TCP connection, the TLS and WebSocket handshakes, and the proxy's answer to the
/// `hello` may each take.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a tunnel could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialError {
    /// The proxy could not be reached, or did not speak the tunnel protocol.
    Failed(String),
    /// The proxy answered and turned the agent away: its key, its databases or its version.
    Refused(String),
}

impl std::fmt::Display for DialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialError::Failed(why) => f.write_str(why),
            DialError::Refused(why) => write!(f, "refused: {why}"),
        }
    }
}

/// An open, registered tunnel.
pub struct Tunnel {
    /// The address the proxy advertises, from its `welcome`.
    pub address: Option<String>,
    /// Every proxy's address, from the `welcome`.
    pub proxies: Vec<String>,
    /// The control stream, after the `welcome`.
    pub control: StreamHandle,
    /// What is left of the control stream's bytes after the `welcome`.
    pub decoder: Decoder,
    /// The streams the proxy opens, one per login or cancel request. Closed when the tunnel ends.
    pub incoming: mpsc::UnboundedReceiver<StreamHandle>,
    /// The version the proxy chose.
    pub version: u16,
    /// Drives the yamux session; aborted when the tunnel is dropped.
    driver: tokio::task::JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// The certificates in the PEM file at `path`, to check the proxy's against.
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

/// The TLS client configuration for `wss://`: the certificates in `ca_file`, or the operating
/// system's when there is none.
///
/// # Errors
///
/// When `ca_file` cannot be read, or the system has no certificates to offer.
pub fn client_config(ca_file: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    let roots = match ca_file {
        Some(path) => ca_roots(path).map_err(|e| format!("ca_file: {e}"))?,
        None => {
            let found = rustls_native_certs::load_native_certs();
            let mut roots = RootCertStore::empty();
            roots.add_parsable_certificates(found.certs);
            if roots.is_empty() {
                return Err(format!(
                    "the system offers no certificates to check the proxy's against ({} errors); pass --ca-file",
                    found.errors.len()
                ));
            }
            roots
        }
    };
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Opens a tunnel to `gateway` with `key`, says `hello`, and returns it once the proxy has
/// answered with a `welcome`.
///
/// # Errors
///
/// [`DialError::Refused`] when the proxy turned the agent away, with its reason, and
/// [`DialError::Failed`] for everything else.
pub async fn dial(
    gateway: &Gateway,
    tls: Option<&Arc<ClientConfig>>,
    key: &str,
    hello: &Message,
) -> Result<Tunnel, DialError> {
    let failed = |e: String| DialError::Failed(format!("{}: {e}", gateway.url));
    let tcp = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect((gateway.host.as_str(), gateway.port)))
        .await
        .map_err(|_| failed("connecting timed out".to_string()))?
        .map_err(|e| failed(format!("cannot connect: {e}")))?;
    let _ = tcp.set_nodelay(true);
    let ws = match (gateway.tls, tls) {
        (true, Some(config)) => {
            let name = ServerName::try_from(gateway.name.clone())
                .map_err(|e| failed(format!("{} is not a name TLS can check: {e}", gateway.name)))?;
            let stream = tokio::time::timeout(DIAL_TIMEOUT, TlsConnector::from(config.clone()).connect(name, tcp))
                .await
                .map_err(|_| failed("the TLS handshake timed out".to_string()))?
                .map_err(|e| failed(format!("TLS: {e}")))?;
            upgrade(stream, gateway, key).await
        }
        (true, None) => return Err(failed("wss:// needs a TLS configuration".to_string())),
        (false, _) => upgrade(tcp, gateway, key).await,
    }?;

    let mut session = Session::new_client(byte_stream(ws), yamux_config());
    let mut opener = session.control();
    let (streams, incoming) = mpsc::unbounded_channel();
    let driver = tokio::spawn(async move {
        while let Some(Ok(stream)) = session.next().await {
            if streams.send(stream).is_err() {
                break;
            }
        }
    });
    let mut control = match opener.open_stream().await {
        Ok(stream) => stream,
        Err(e) => {
            driver.abort();
            return Err(failed(format!("cannot open the control stream: {e:?}")));
        }
    };
    let mut decoder = Decoder::new();
    let answer = async {
        send(&mut control, hello)
            .await
            .map_err(|e| failed(format!("cannot say hello: {e}")))?;
        receive(&mut control, &mut decoder)
            .await
            .map_err(|e| failed(format!("the proxy's answer: {e}")))
    };
    let answer = match tokio::time::timeout(DIAL_TIMEOUT, answer).await {
        Ok(answer) => answer,
        Err(_) => Err(failed("the proxy did not answer the hello".to_string())),
    };
    match answer {
        Ok(Some(Message::Welcome { v, proxies, address })) => Ok(Tunnel {
            address,
            proxies,
            control,
            decoder,
            incoming,
            version: v,
            driver,
        }),
        other => {
            driver.abort();
            Err(match other {
                Ok(Some(Message::Refused { reason })) => DialError::Refused(reason),
                Ok(Some(message)) => failed(format!("the proxy answered the hello with {message:?}")),
                Ok(None) => failed("the proxy closed the tunnel without answering".to_string()),
                Err(e) => e,
            })
        }
    }
}

struct SpawnExecutor;

impl<F> hyper::rt::Executor<F> for SpawnExecutor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, fut: F) {
        tokio::spawn(fut);
    }
}

/// The WebSocket handshake over `stream`, with the tunnel's subprotocol and the key.
async fn upgrade<S>(stream: S, gateway: &Gateway, key: &str) -> Result<WebSocket<TokioIo<Upgraded>>, DialError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let host = if gateway.name.contains(':') {
        format!("[{}]:{}", gateway.name, gateway.port)
    } else {
        format!("{}:{}", gateway.name, gateway.port)
    };
    let request = Request::builder()
        .method("GET")
        .uri(&gateway.path)
        .header(HOST, host)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "upgrade")
        .header("Sec-WebSocket-Key", handshake::generate_key())
        .header("Sec-WebSocket-Version", "13")
        .header(SEC_WEBSOCKET_PROTOCOL, TUNNEL_SUBPROTOCOL)
        .header(AUTHORIZATION, format!("Bearer {key}"))
        .body(Empty::<Bytes>::new())
        .map_err(|e| DialError::Failed(format!("{}: {e}", gateway.url)))?;
    let handshake: Pin<Box<dyn Future<Output = _> + Send>> =
        Box::pin(handshake::client(&SpawnExecutor, request, stream));
    match tokio::time::timeout(DIAL_TIMEOUT, handshake).await {
        Err(_) => Err(DialError::Failed(format!(
            "{}: the WebSocket handshake timed out",
            gateway.url
        ))),
        Ok(Ok((ws, response))) => {
            let protocol = response.headers().get(SEC_WEBSOCKET_PROTOCOL);
            if protocol.is_none_or(|p| p.as_bytes() != TUNNEL_SUBPROTOCOL.as_bytes()) {
                return Err(DialError::Failed(format!(
                    "{} is not a postgrejs-gateway agents' listener: it does not speak {TUNNEL_SUBPROTOCOL}",
                    gateway.url
                )));
            }
            Ok(ws)
        }
        Ok(Err(WebSocketError::InvalidStatusCode(401))) => Err(DialError::Refused(
            "the proxy does not know this registration key".to_string(),
        )),
        Ok(Err(WebSocketError::InvalidStatusCode(code))) => Err(DialError::Failed(format!(
            "{} answered the handshake with HTTP {code}: is it a postgrejs-gateway agents' listener?",
            gateway.url
        ))),
        Ok(Err(e)) => Err(DialError::Failed(format!(
            "{}: the WebSocket handshake: {e}",
            gateway.url
        ))),
    }
}
