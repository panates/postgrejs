//! What the relay's tests share: a relay on a free port, a fake PostgreSQL the test drives by
//! hand, and WebSocket clients over plain TCP and over TLS.

// Each test file uses its own part of this module.
#![allow(dead_code)]

pub mod idp;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{Frame, OpCode, Payload, WebSocket, handshake};
use http_body_util::Empty;
use hyper::Request;
use hyper::header::{CONNECTION, HOST, ORIGIN, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::{Config, Origins, TOKEN_PARAMETER, Upstreams, serve};
use postgrejs_gateway_protocol::keys::Keys;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};

pub type Client = WebSocket<TokioIo<Upgraded>>;

pub const WAIT: Duration = Duration::from_secs(5);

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

/// A plain `ws://` configuration relaying to `upstream`, allowing any origin.
pub fn config(upstream: String) -> Config {
    Config {
        upstreams: Upstreams::single(upstream),
        agents: Agents::new(Keys::default()),
        origins: Origins::any(),
        tls: None,
        sessions: Default::default(),
        // The fake servers here let every login in, as a trusting PostgreSQL would.
        allow_passwordless: true,
        access_tokens: None,
        oidc: None,
        handshake_timeout: postgrejs_gateway_core::HANDSHAKE_TIMEOUT,
    }
}

/// Starts the relay on a free port.
pub async fn start_relay(config: Config) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, config));
    addr
}

/// A listener standing in for PostgreSQL, and its address.
pub async fn fake_upstream() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

/// A WebSocket client of the relay at `relay`, over plain TCP and with no `Origin` header.
pub async fn connect(relay: SocketAddr) -> Client {
    let stream = TcpStream::connect(relay).await.unwrap();
    handshake_over(stream, relay, None).await.unwrap()
}

/// A WebSocket client of the relay at `relay`, over TLS trusting `client`'s roots.
pub async fn connect_tls(relay: SocketAddr, client: Arc<ClientConfig>) -> Client {
    let stream = TcpStream::connect(relay).await.unwrap();
    let name = ServerName::try_from("127.0.0.1").unwrap();
    let tls = TlsConnector::from(client).connect(name, stream).await.unwrap();
    handshake_over(tls, relay, None).await.unwrap()
}

/// A WebSocket client of the relay at `relay` asking for the subprotocols `protocols`, and the one
/// the relay chose.
pub async fn connect_with_protocols(relay: SocketAddr, protocols: &[&str]) -> (Client, Option<String>) {
    let stream = TcpStream::connect(relay).await.unwrap();
    let req = Request::builder()
        .method("GET")
        .uri(format!("http://{relay}/"))
        .header(HOST, relay.to_string())
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "upgrade")
        .header("Sec-WebSocket-Key", handshake::generate_key())
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Protocol", protocols.join(", "))
        .body(Empty::<Bytes>::new())
        .unwrap();
    let (ws, response) = handshake::client(&SpawnExecutor, req, stream).await.unwrap();
    let chosen = response
        .headers()
        .get("Sec-WebSocket-Protocol")
        .map(|v| v.to_str().unwrap().to_string());
    (ws, chosen)
}

/// Reads frames from the relay until `count` whole server messages have arrived, and returns
/// each one's type and body. Panics on a close frame.
pub async fn read_messages(client: &mut Client, count: usize) -> Vec<(u8, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut messages = Vec::new();
    while messages.len() < count {
        let frame = tokio::time::timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
        assert!(
            matches!(frame.opcode, OpCode::Binary),
            "expected a binary frame, got {:?}",
            frame.opcode
        );
        buf.extend_from_slice(&frame.payload);
        while buf.len() >= 5 {
            let len = u32::from_be_bytes(buf[1..5].try_into().unwrap()) as usize;
            if buf.len() < 1 + len {
                break;
            }
            let msg: Vec<u8> = buf.drain(..1 + len).collect();
            messages.push((msg[0], msg[5..].to_vec()));
        }
    }
    assert!(buf.is_empty(), "a message was cut short");
    messages
}

/// The WebSocket handshake on a stream that is already connected, sending `origin` if given.
pub async fn handshake_over<S>(
    stream: S,
    relay: SocketAddr,
    origin: Option<&str>,
) -> Result<Client, fastwebsockets::WebSocketError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut req = Request::builder()
        .method("GET")
        .uri(format!("http://{relay}/"))
        .header(HOST, relay.to_string())
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "upgrade")
        .header("Sec-WebSocket-Key", handshake::generate_key())
        .header("Sec-WebSocket-Version", "13");
    if let Some(origin) = origin {
        req = req.header(ORIGIN, origin);
    }
    let (ws, _) = handshake::client(&SpawnExecutor, req.body(Empty::<Bytes>::new()).unwrap(), stream).await?;
    Ok(ws)
}

/// The WebSocket handshake to `addr` with these extra headers.
pub async fn handshake_with(
    addr: SocketAddr,
    headers: &[(&str, &str)],
) -> Result<Client, fastwebsockets::WebSocketError> {
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut req = Request::builder()
        .method("GET")
        .uri(format!("http://{addr}/"))
        .header(HOST, addr.to_string())
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "upgrade")
        .header("Sec-WebSocket-Key", handshake::generate_key())
        .header("Sec-WebSocket-Version", "13");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let (ws, _) = handshake::client(&SpawnExecutor, req.body(Empty::<Bytes>::new()).unwrap(), stream).await?;
    Ok(ws)
}

/// The status line the relay answers a raw HTTP/1.1 request with: `head` holds the request line
/// and headers, without the blank line that ends them.
pub async fn status_line(relay: SocketAddr, head: &str) -> String {
    let mut stream = TcpStream::connect(relay).await.unwrap();
    stream
        .write_all(format!("{head}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(WAIT, stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response.lines().next().unwrap_or_default().to_string()
}

/// The subprotocol a client of the relay asks for.
pub const SUBPROTOCOL_V1: &str = postgrejs_gateway_core::SUBPROTOCOL;

/// A `StartupMessage` for protocol 3.0 naming `user` and, when given, `database`.
pub fn startup_message(user: &str, database: Option<&str>) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    let mut params = vec![("user", user)];
    params.extend(database.map(|d| ("database", d)));
    for (k, v) in params {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    msg.extend(body);
    msg
}

/// A `CancelRequest` for backend `pid` with secret `key`.
pub fn cancel_request(pid: u32, key: u32) -> Vec<u8> {
    let mut msg = 16u32.to_be_bytes().to_vec();
    msg.extend_from_slice(&80_877_102u32.to_be_bytes());
    msg.extend_from_slice(&pid.to_be_bytes());
    msg.extend_from_slice(&key.to_be_bytes());
    msg
}

/// A message from the server: its type, its length and `body`.
pub fn server_message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = vec![kind];
    msg.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    msg.extend_from_slice(body);
    msg
}

/// Sends `bytes` to the relay as one binary frame.
pub async fn send(client: &mut Client, bytes: &[u8]) {
    client
        .write_frame(Frame::binary(Payload::Borrowed(bytes)))
        .await
        .unwrap();
}

/// Reads exactly `n` bytes from the fake PostgreSQL's side of a session.
pub async fn read_n(pg: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut got = vec![0u8; n];
    tokio::time::timeout(WAIT, pg.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    got
}

/// Whether `upstream` stays without a connection for a moment: the relay did not reach it.
pub async fn stays_unconnected(upstream: &TcpListener) -> bool {
    tokio::time::timeout(Duration::from_millis(300), upstream.accept())
        .await
        .is_err()
}

/// The close code of a close frame.
pub fn close_code(frame: &Frame<'_>) -> u16 {
    assert!(
        matches!(frame.opcode, OpCode::Close),
        "expected a close frame, got {:?}",
        frame.opcode
    );
    u16::from_be_bytes([frame.payload[0], frame.payload[1]])
}

/// A self-signed certificate for 127.0.0.1: the server's configuration, a client configuration
/// that trusts it, and the certificate and key as PEM.
pub struct SelfSigned {
    pub server: Arc<ServerConfig>,
    pub client: Arc<ClientConfig>,
    pub cert_pem: String,
    pub key_pem: String,
}

pub fn self_signed() -> SelfSigned {
    self_signed_for("127.0.0.1")
}

/// A self-signed certificate for `name`, as [`self_signed`].
pub fn self_signed_for(name: &str) -> SelfSigned {
    let certified = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
    let cert = CertificateDer::from(certified.cert.der().to_vec());
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));
    let provider = Arc::new(ring::default_provider());
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert).unwrap();
    let client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    SelfSigned {
        server: Arc::new(server),
        client: Arc::new(client),
        cert_pem: certified.cert.pem(),
        key_pem: certified.signing_key.serialize_pem(),
    }
}

/// What PostgreSQL sends for a successful login, up to and including `ReadyForQuery`.
pub fn login_ok() -> Vec<u8> {
    let mut reply = server_message(b'R', &0u32.to_be_bytes());
    reply.extend(server_message(b'S', b"server_version\x0018\x00"));
    reply.extend(server_message(b'K', &[0; 8]));
    reply.extend(server_message(b'Z', b"I"));
    reply
}

/// Accepts the relay's connection and reads the startup message it passes on.
pub async fn accept(upstream: &TcpListener, startup: &[u8]) -> TcpStream {
    let (mut pg, _) = tokio::time::timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, startup.len()).await, startup);
    pg
}

/// The token in a `ParameterStatus` body, if it is the relay's.
pub fn token_of(body: &[u8]) -> Option<String> {
    let name = format!("{TOKEN_PARAMETER}\0");
    let rest = body.strip_prefix(name.as_bytes())?;
    Some(String::from_utf8(rest.strip_suffix(b"\0")?.to_vec()).unwrap())
}

/// Logs in as alice to shop over a new connection and returns it, its backend and its token.
pub async fn log_in(relay: SocketAddr, upstream: &TcpListener, protocols: &[&str]) -> (Client, TcpStream, String) {
    log_in_as(relay, upstream, protocols, "alice").await
}

/// Logs in as `role` to shop over a new connection and returns it, its backend and its token.
pub async fn log_in_as(
    relay: SocketAddr,
    upstream: &TcpListener,
    protocols: &[&str],
    role: &str,
) -> (Client, TcpStream, String) {
    let (mut client, _) = connect_with_protocols(relay, protocols).await;
    let startup = startup_message(role, Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(upstream, &startup).await;
    pg.write_all(&login_ok()).await.unwrap();
    let messages = read_messages(&mut client, 5).await;
    let token = token_of(&messages[3].1).expect("the token comes fourth");
    (client, pg, token)
}
