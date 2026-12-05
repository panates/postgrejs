//! The relay at the heart of the gateway: it accepts WebSocket connections and carries the
//! PostgreSQL wire protocol between each one and a TCP connection to PostgreSQL, unchanged.
//!
//! One WebSocket is one PostgreSQL session. Bytes from the client arrive as binary frames and are
//! written to PostgreSQL as they are; bytes from PostgreSQL go back as binary frames. The relay
//! reads only the client's first message, to learn the role and database of a login, and the
//! headers of the server's messages, to learn how the login ended (see [`wire`]). Everything else
//! passes through unread, so authentication, transactions, `COPY` and `LISTEN/NOTIFY` work as they
//! do over TCP. A cancel request is a session of its own, as it is over TCP.
//!
//! Before a session starts, the handshake's `Origin` is checked against [`Origins`]. With a TLS
//! configuration the relay serves `wss://` (see [`tls`]).

mod origin;
pub mod tls;
pub mod wire;

pub use origin::Origins;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{Frame, OpCode, Payload, WebSocket, WebSocketError, WebSocketRead, WebSocketWrite, upgrade};
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use wire::{FirstMessage, Login, Splitter, Startup, first_message_len, login_outcome, parse_first_message};

/// Any error a session ends with. Sessions log it; nothing above them handles it.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// What the relay needs to know. The client never chooses where a session goes.
#[derive(Debug, Clone)]
pub struct Config {
    /// The PostgreSQL server every session is relayed to, as `host:port`.
    pub upstream: String,
    /// The browser origins that may open a session.
    pub origins: Origins,
    /// Serves `wss://` with this configuration when set, plain `ws://` when not.
    pub tls: Option<Arc<ServerConfig>>,
}

/// Close code sent when the client's first message is not one PostgreSQL would accept.
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;
/// Close code sent when the client sends a text frame: the protocol is binary.
pub const CLOSE_UNSUPPORTED_DATA: u16 = 1003;
/// Close code sent when PostgreSQL cannot be reached, or the connection to it fails.
pub const CLOSE_INTERNAL_ERROR: u16 = 1011;

/// How long a session waits for the client to answer a close frame after PostgreSQL has hung up,
/// before it drops the WebSocket.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// How long a client has to finish the TLS handshake.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The size of the buffer each session reads PostgreSQL's bytes into. A read sends one frame of
/// at most this many bytes.
const READ_BUFFER: usize = 64 * 1024;

/// Accepts connections on `listener` until it fails, and relays every WebSocket among them to
/// `config.upstream`. Each session runs on its own task.
///
/// A request that is not a WebSocket upgrade gets `426 Upgrade Required`, and a handshake from an
/// origin `config.origins` does not allow gets `403 Forbidden`. Every session writes
/// `session <n> opened from <address>` to standard error before the handshake completes, and
/// `session <n> closed` when it ends.
pub async fn serve(listener: TcpListener, config: Config) -> std::io::Result<()> {
    let acceptor = config.tls.clone().map(TlsAcceptor::from);
    let config = Arc::new(config);
    let sessions = Arc::new(AtomicU64::new(0));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Out of file descriptors, a connection reset before it was accepted: neither
            // is a reason to stop serving everyone else.
            Err(e) => {
                eprintln!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let config = config.clone();
        let sessions = sessions.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let Some(acceptor) = acceptor else {
                return serve_http(stream, peer, config, sessions).await;
            };
            match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => serve_http(tls, peer, config, sessions).await,
                Ok(Err(e)) => eprintln!("TLS handshake with {peer} failed: {e}"),
                Err(_) => eprintln!("TLS handshake with {peer} timed out"),
            }
        });
    }
}

/// Serves HTTP on one connection, plain or TLS, until the client closes it or upgrades it.
async fn serve_http<I>(io: I, peer: SocketAddr, config: Arc<Config>, sessions: Arc<AtomicU64>)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req| handle(req, peer, config.clone(), sessions.clone()));
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades()
        .await;
}

/// Answers one HTTP request: a WebSocket upgrade starts a session, anything else is refused.
async fn handle(
    mut req: Request<Incoming>,
    peer: SocketAddr,
    config: Arc<Config>,
    sessions: Arc<AtomicU64>,
) -> Result<Response<Empty<Bytes>>, std::convert::Infallible> {
    if !upgrade::is_upgrade_request(&req) {
        return Ok(Response::builder()
            .status(StatusCode::UPGRADE_REQUIRED)
            .header(header::UPGRADE, "websocket")
            .body(Empty::new())
            .expect("a fixed response is valid"));
    }
    let origin = req.headers().get(header::ORIGIN).map(|v| v.to_str().unwrap_or("?"));
    if !config.origins.allows(origin) {
        eprintln!("refused {peer}: origin {} is not allowed", origin.unwrap_or_default());
        return Ok(Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Empty::new())
            .expect("a fixed response is valid"));
    }
    let (response, upgraded) = match upgrade::upgrade(&mut req) {
        Ok(pair) => pair,
        Err(_) => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Empty::new())
                .expect("a fixed response is valid"));
        }
    };
    let id = sessions.fetch_add(1, Ordering::Relaxed) + 1;
    // Written before the 101 goes out, so a client that has its handshake answered can count on
    // the line being there already. The tests count sessions this way.
    eprintln!("session {id} opened from {peer}");
    tokio::spawn(async move {
        let result = match upgraded.await {
            Ok(ws) => relay(ws, &config.upstream, id).await,
            Err(e) => Err(e.into()),
        };
        match result {
            Ok(()) => eprintln!("session {id} closed"),
            Err(e) => eprintln!("session {id} closed: {e}"),
        }
    });
    Ok(response)
}

/// Relays one WebSocket, session number `id`, to a new TCP connection to `upstream` until either
/// side ends.
///
/// The connection to PostgreSQL opens only once the client's first message has arrived, so a
/// client that sends nothing, or something PostgreSQL would refuse, never reaches it. An
/// `SSLRequest` or `GSSENCRequest` is declined with `N`, as a server without encryption does: the
/// WebSocket's own TLS is what protects the client's side. A malformed first message closes the
/// session with code 1002. A login is logged as `session <id> logged in as <role> to <database>`
/// or `session <id> login as <role> to <database> failed` when the server settles it.
///
/// When the client closes the WebSocket, everything it sent before is written to PostgreSQL
/// first, and only then is the TCP connection shut down. When PostgreSQL hangs up, the client
/// gets a close frame. A text frame from the client closes the session with code 1003.
///
/// # Errors
///
/// When PostgreSQL cannot be reached (the client gets close code 1011 first), when the first
/// message is malformed, or when either connection fails.
pub async fn relay<S>(mut ws: WebSocket<S>, upstream: &str, id: u64) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    ws.set_auto_close(true);
    ws.set_auto_pong(true);
    let Some((first, received)) = read_first_message(&mut ws).await? else {
        return Ok(());
    };
    // Frames the client sends while this connects wait in the WebSocket's socket and are read
    // afterwards, so a cancel request - one frame followed at once by a close - still reaches
    // PostgreSQL. The Node test relay lost it in three runs of five by dropping queued bytes.
    let tcp = match TcpStream::connect(upstream).await {
        Ok(tcp) => tcp,
        Err(e) => {
            let _ = ws
                .write_frame(Frame::close(CLOSE_INTERNAL_ERROR, b"upstream unreachable"))
                .await;
            return Err(format!("cannot connect to {upstream}: {e}").into());
        }
    };
    tcp.set_nodelay(true)?;
    let (tcp_read, mut tcp_write) = tcp.into_split();
    tcp_write.write_all(&received).await?;
    let login = match first {
        FirstMessage::Startup(startup) => Some(startup),
        _ => {
            eprintln!("session {id} is a cancel request");
            None
        }
    };
    let (ws_read, ws_write) = ws.split(tokio::io::split);
    let writer = Arc::new(Mutex::new(Writer {
        ws: ws_write,
        closed: false,
    }));

    let mut inbound = tokio::spawn(client_to_upstream(ws_read, writer.clone(), tcp_write));
    let outbound = upstream_to_client(tcp_read, writer.clone(), id, login).await;
    if outbound.is_err() {
        let _ = writer.lock().await.send(Frame::close(CLOSE_INTERNAL_ERROR, b"")).await;
    }
    // PostgreSQL has hung up and the client was sent a close frame. A client that answers it
    // ends the inbound side; one that never does would hold the task forever.
    let inbound = match tokio::time::timeout(CLOSE_GRACE, &mut inbound).await {
        Ok(joined) => joined.unwrap_or_else(|e| Err(e.into())),
        Err(_) => {
            inbound.abort();
            Ok(())
        }
    };
    outbound.and(inbound)
}

/// Reads the client's binary frames until its first message is complete, and returns that
/// message with every byte received so far, the message first. Declines encryption requests on
/// the way. `None` when the client closes the WebSocket first, or sends a text frame (the client
/// is then sent close code 1003).
async fn read_first_message<S>(ws: &mut WebSocket<S>) -> Result<Option<(FirstMessage, Vec<u8>)>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::new();
    loop {
        let parsed = first_message_len(&buf).and_then(|len| match len {
            Some(len) if buf.len() >= len => parse_first_message(&buf[..len]).map(|m| Some((m, len))),
            _ => Ok(None),
        });
        match parsed {
            Ok(Some((FirstMessage::EncryptionRequest, len))) => {
                buf.drain(..len);
                ws.write_frame(Frame::binary(Payload::Borrowed(b"N"))).await?;
                continue;
            }
            Ok(Some((first, _))) => return Ok(Some((first, buf))),
            Ok(None) => {}
            Err(e) => {
                let _ = ws.write_frame(Frame::close(CLOSE_PROTOCOL_ERROR, e.0.as_bytes())).await;
                return Err(e.into());
            }
        }
        let frame = ws.read_frame().await?;
        match frame.opcode {
            OpCode::Binary | OpCode::Continuation => buf.extend_from_slice(&frame.payload),
            OpCode::Text => {
                let close = Frame::close(CLOSE_UNSUPPORTED_DATA, b"binary frames only");
                let _ = ws.write_frame(close).await;
                return Ok(None);
            }
            OpCode::Close => return Ok(None),
            OpCode::Ping | OpCode::Pong => {}
        }
    }
}

/// The writing half of a session's WebSocket, shared by both directions: PostgreSQL's bytes go
/// out through it, and so do the pongs and the close reply the reading side owes the client.
struct Writer<W> {
    ws: WebSocketWrite<W>,
    /// Set once a close frame has gone out; nothing is sent after it.
    closed: bool,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    async fn send(&mut self, frame: Frame<'_>) -> Result<(), WebSocketError> {
        if self.closed {
            return Ok(());
        }
        if matches!(frame.opcode, OpCode::Close) {
            self.closed = true;
        }
        self.ws.write_frame(frame).await
    }
}

/// Copies the client's binary frames to PostgreSQL until the client closes the WebSocket, then
/// shuts the TCP connection down for writing - after the bytes already written, which is what a
/// cancel request needs.
async fn client_to_upstream<R, W>(
    mut ws: WebSocketRead<R>,
    writer: Arc<Mutex<Writer<W>>>,
    mut tcp: OwnedWriteHalf,
) -> Result<(), Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let result = loop {
        let frame = match ws
            .read_frame(&mut |obligated| {
                let writer = writer.clone();
                async move { writer.lock().await.send(obligated).await }
            })
            .await
        {
            Ok(frame) => frame,
            Err(e) => break Err(e.into()),
        };
        match frame.opcode {
            // A continuation frame can only follow a binary one here: a text frame ends the
            // session before its continuations are read.
            OpCode::Binary | OpCode::Continuation => {
                if let Err(e) = tcp.write_all(&frame.payload).await {
                    break Err(e.into());
                }
            }
            OpCode::Text => {
                let close = Frame::close(CLOSE_UNSUPPORTED_DATA, b"binary frames only");
                let _ = writer.lock().await.send(close).await;
                break Ok(());
            }
            OpCode::Close => break Ok(()),
            OpCode::Ping | OpCode::Pong => {}
        }
    };
    let _ = tcp.shutdown().await;
    result
}

/// Copies PostgreSQL's bytes to the client as binary frames until PostgreSQL hangs up, then sends
/// the client a close frame.
///
/// After a `StartupMessage`, given as `login`, it also finds where each of the server's messages
/// ends, and logs the login once the server has settled it.
async fn upstream_to_client<W>(
    mut tcp: OwnedReadHalf,
    writer: Arc<Mutex<Writer<W>>>,
    id: u64,
    mut login: Option<Startup>,
) -> Result<(), Error>
where
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; READ_BUFFER];
    // A cancel request gets no answer, so there is nothing to split.
    let mut splitter = login.is_some().then(Splitter::new);
    loop {
        let n = tcp.read(&mut buf).await?;
        if let Some(splitter) = splitter.as_mut() {
            let mut pos = 0;
            while let Some(header) = splitter.next(&buf[..n], &mut pos)? {
                if let Some(outcome) = login.as_ref().and_then(|_| login_outcome(&header)) {
                    let Startup { user, database } = login.take().expect("checked above");
                    match outcome {
                        Login::Succeeded => eprintln!("session {id} logged in as {user} to {database}"),
                        Login::Failed => eprintln!("session {id} login as {user} to {database} failed"),
                    }
                }
            }
        }
        let mut writer = writer.lock().await;
        if n == 0 {
            writer.send(Frame::close(1000, b"")).await?;
            return Ok(());
        }
        if writer.closed {
            // The client is gone; PostgreSQL is only finishing what it was sent.
            continue;
        }
        writer.send(Frame::binary(Payload::Borrowed(&buf[..n]))).await?;
    }
}
