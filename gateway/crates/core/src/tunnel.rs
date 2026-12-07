//! The agents' side of the proxy: the listener agents open their tunnels to.
//!
//! An agent connects with a WebSocket that asks for the [`TUNNEL_SUBPROTOCOL`] and carries its
//! registration key as `Authorization: Bearer <key>`. A handshake without the subprotocol gets
//! `400`, one with a key the registration key file does not hold `401`. Inside the WebSocket,
//! yamux carries the streams. The first stream the agent opens is the control stream; on it the
//! agent says `hello`, and the proxy answers `welcome` or `refused` (see
//! [`postgrejs_gateway_protocol::control`]). Every other stream is opened by the proxy, one per
//! browser connection relayed through the agent.
//!
//! The proxy sends a `ping` every [`TunnelSettings::heartbeat`] and ends a tunnel it has heard
//! nothing on for [`TunnelSettings::timeout`]. A tunnel that ends closes every connection through
//! it.
//!
//! In place of the monitor an `[[upstream]]` has, the proxy asks each agent, every monitor
//! interval, which roles of its sessions on the agent's databases can no longer log in
//! (`check_roles`). The agent reads `pg_roles` through its own connection to the server and
//! answers `locked`, and the proxy ends those roles' sessions on those databases.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{Frame, OpCode, Payload, WebSocket, upgrade};
use futures_util::StreamExt;
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, HeaderValue, SEC_WEBSOCKET_PROTOCOL};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use postgrejs_gateway_protocol::TUNNEL_SUBPROTOCOL;
use postgrejs_gateway_protocol::control::{Decoder, Message};
use postgrejs_gateway_protocol::keys::{Grant, hash};
use postgrejs_gateway_protocol::version;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot, watch};
use tokio::time::Instant;
use tokio_yamux::{Session, StreamHandle};

use crate::agents::{AgentLink, Agents, refused};
use crate::session::Sessions;
use crate::{CLOSE_UNSUPPORTED_DATA, Error, Live, Writer, event};

/// How a proxy keeps its tunnels alive.
#[derive(Debug, Clone, Copy)]
pub struct TunnelSettings {
    /// How often the proxy pings each agent.
    pub heartbeat: Duration,
    /// How long a tunnel may stay silent before the proxy ends it.
    pub timeout: Duration,
    /// How long an agent has to say `hello` after its handshake.
    pub hello_timeout: Duration,
}

impl Default for TunnelSettings {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(15),
            timeout: Duration::from_secs(45),
            hello_timeout: Duration::from_secs(10),
        }
    }
}

/// How much of a tunnel's bytes may wait between the WebSocket and yamux.
const TUNNEL_BUFFER: usize = 256 * 1024;

/// How long a refused agent has to read why before its tunnel is dropped.
const REFUSAL_GRACE: Duration = Duration::from_secs(1);

/// What every tunnel of one [`serve_agents`] shares.
struct Shared {
    live: Live,
    agents: Arc<Agents>,
    sessions: Arc<Sessions>,
    role_checks: watch::Receiver<Duration>,
    settings: TunnelSettings,
}

/// Accepts agents' tunnels on `listener` until it fails, serving `wss://` when `live` holds a
/// certificate. Each registered agent joins `agents`, where the relay finds it. Every
/// `role_checks`, each agent is asked which roles of the `sessions` on its databases can no longer
/// log in, and their sessions are ended; a new value starts the wait over.
pub async fn serve_agents(
    listener: TcpListener,
    live: Live,
    agents: Arc<Agents>,
    sessions: Arc<Sessions>,
    role_checks: watch::Receiver<Duration>,
    settings: TunnelSettings,
) -> std::io::Result<()> {
    let shared = Arc::new(Shared {
        live,
        agents,
        sessions,
        role_checks,
        settings,
    });
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                event!(Error, "accept_failed", { error: e.to_string() }, "agent listener: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        crate::keep_alive(&stream);
        let shared = shared.clone();
        tokio::spawn(async move {
            let Some(acceptor) = shared.live.acceptor() else {
                return serve_http(stream, peer, shared).await;
            };
            match tokio::time::timeout(crate::TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => serve_http(tls, peer, shared).await,
                Ok(Err(e)) => event!(
                    Warn, "tls_failed", { peer: peer.to_string(), error: e.to_string() },
                    "agent listener: TLS handshake with {peer} failed: {e}"
                ),
                Err(_) => event!(
                    Warn, "tls_timeout", { peer: peer.to_string() },
                    "agent listener: TLS handshake with {peer} timed out"
                ),
            }
        });
    }
}

async fn serve_http<I>(io: I, peer: SocketAddr, shared: Arc<Shared>)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req| handle(req, peer, shared.clone()));
    // An agent that connects and sends no request is not held: hyper's header timeout needs a
    // timer to run at all.
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(crate::HANDSHAKE_TIMEOUT)
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades()
        .await;
}

fn status(code: StatusCode) -> Response<Empty<Bytes>> {
    Response::builder()
        .status(code)
        .body(Empty::new())
        .expect("a fixed response is valid")
}

/// Answers an agent's handshake: checks the subprotocol and the key, then runs the tunnel.
async fn handle(
    mut req: Request<Incoming>,
    peer: SocketAddr,
    shared: Arc<Shared>,
) -> Result<Response<Empty<Bytes>>, std::convert::Infallible> {
    if !upgrade::is_upgrade_request(&req) {
        let mut response = status(StatusCode::UPGRADE_REQUIRED);
        response
            .headers_mut()
            .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        return Ok(response);
    }
    let asks_for_tunnel = req.headers().get_all(SEC_WEBSOCKET_PROTOCOL).iter().any(|v| {
        v.to_str()
            .unwrap_or_default()
            .split(',')
            .any(|p| p.trim() == TUNNEL_SUBPROTOCOL)
    });
    if !asks_for_tunnel {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let key = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let Some(grant) = shared.agents.grant(&key) else {
        event!(
            Warn, "agent_refused", { peer: peer.to_string(), reason: "unknown registration key" },
            "agent from {peer} refused: its registration key is not in the registration key file"
        );
        return Ok(status(StatusCode::UNAUTHORIZED));
    };
    let (mut response, upgraded) = match upgrade::upgrade(&mut req) {
        Ok(pair) => pair,
        Err(_) => return Ok(status(StatusCode::BAD_REQUEST)),
    };
    response
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(TUNNEL_SUBPROTOCOL));
    let key_hash = hash(&key);
    tokio::spawn(async move {
        match upgraded.await {
            Ok(ws) => run_tunnel(ws, key_hash, grant, peer, shared).await,
            Err(e) => event!(
                Warn, "agent_failed", { peer: peer.to_string(), error: e.to_string() },
                "agent from {peer}: handshake failed: {e}"
            ),
        }
    });
    Ok(response)
}

/// Carries a WebSocket's binary frames as a byte stream, which is what yamux runs over. Bytes
/// written to the returned stream go out as binary frames; the frames that arrive are read from
/// it. When the WebSocket closes, reading the stream ends; when the stream is dropped, the
/// WebSocket is closed. Both the proxy and the agent run their tunnels over this.
pub fn byte_stream<S>(mut ws: WebSocket<S>) -> DuplexStream
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    ws.set_auto_close(true);
    ws.set_auto_pong(true);
    let (ours, theirs) = tokio::io::duplex(TUNNEL_BUFFER);
    let (mut from_yamux, mut to_yamux) = tokio::io::split(theirs);
    let (mut ws_read, ws_write) = ws.split(tokio::io::split);
    let writer = Arc::new(Mutex::new(Writer {
        ws: ws_write,
        closed: false,
        stats: None,
    }));
    let replies = writer.clone();
    tokio::spawn(async move {
        loop {
            let frame = ws_read
                .read_frame(&mut |obligated| {
                    let replies = replies.clone();
                    async move { replies.lock().await.send(obligated).await }
                })
                .await;
            match frame {
                Ok(frame) => match frame.opcode {
                    OpCode::Binary | OpCode::Continuation => {
                        if to_yamux.write_all(&frame.payload).await.is_err() {
                            break;
                        }
                    }
                    OpCode::Text => {
                        let close = Frame::close(CLOSE_UNSUPPORTED_DATA, b"binary frames only");
                        let _ = replies.lock().await.send(close).await;
                        break;
                    }
                    OpCode::Close => break,
                    OpCode::Ping | OpCode::Pong => {}
                },
                Err(_) => break,
            }
        }
        let _ = to_yamux.shutdown().await;
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match from_yamux.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let sent = writer
                        .lock()
                        .await
                        .send(Frame::binary(Payload::Borrowed(&buf[..n])))
                        .await;
                    if sent.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = writer.lock().await.send(Frame::close(1000, b"")).await;
    });
    ours
}

/// The yamux settings of a tunnel, on both sides. yamux's own keepalive is off: the control
/// stream's pings do that, and also tell whether the agent is still answering.
pub fn yamux_config() -> tokio_yamux::Config {
    tokio_yamux::Config {
        enable_keepalive: false,
        ..tokio_yamux::Config::default()
    }
}

/// Writes one control message.
///
/// # Errors
///
/// When the stream fails.
pub async fn send(stream: &mut StreamHandle, message: &Message) -> std::io::Result<()> {
    stream.write_all(&message.encode()).await?;
    stream.flush().await
}

/// Reads the next control message, or `None` when the stream has ended.
///
/// # Errors
///
/// When the stream fails or a message cannot be read.
pub async fn receive(stream: &mut StreamHandle, decoder: &mut Decoder) -> Result<Option<Message>, Error> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(message) = decoder.next_message()? {
            return Ok(Some(message));
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        decoder.extend(&buf[..n]);
    }
}

/// Runs one agent's tunnel until it ends: takes its `hello`, registers it, and keeps its control
/// stream.
async fn run_tunnel<S>(ws: WebSocket<S>, key_hash: [u8; 32], grant: Grant, peer: SocketAddr, shared: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut session = Session::new_server(byte_stream(ws), yamux_config());
    let control = session.control();
    let (first_tx, first_rx) = oneshot::channel();
    let mut driver = tokio::spawn(async move {
        let mut first = Some(first_tx);
        while let Some(next) = session.next().await {
            match next {
                // The agent opens one stream, the control stream; any other is dropped.
                Ok(stream) => {
                    if let Some(tx) = first.take() {
                        let _ = tx.send(stream);
                    }
                }
                Err(_) => break,
            }
        }
    });
    let settings = shared.settings;
    let hello = tokio::time::timeout(settings.hello_timeout, async {
        let mut stream = first_rx.await.ok()?;
        let mut decoder = Decoder::new();
        let hello = receive(&mut stream, &mut decoder).await.ok()??;
        Some((stream, decoder, hello))
    })
    .await;
    let Ok(Some((mut stream, decoder, hello))) = hello else {
        event!(
            Warn, "agent_refused", { peer: peer.to_string(), reason: "no hello" },
            "agent from {peer} refused: it said no hello"
        );
        driver.abort();
        return;
    };
    let refusal = match hello {
        Message::Hello {
            v,
            min_v,
            agent,
            databases,
            token_logins,
            access_logins,
        } => match version::negotiate(min_v.unwrap_or(v), v) {
            None => Err(version::mismatch(min_v.unwrap_or(v), v)),
            Some(v) => {
                let denied = refused(&grant, &databases);
                if denied.is_empty() {
                    Ok((v, agent, databases, token_logins, access_logins))
                } else {
                    Err(format!(
                        "the registration key does not admit database {}",
                        denied.join(", ")
                    ))
                }
            }
        },
        _ => Err("the first message was not a hello".to_string()),
    };
    let (v, name, databases, token_logins, access_logins) = match refusal {
        Ok(accepted) => accepted,
        Err(reason) => {
            event!(
                Warn, "agent_refused", { peer: peer.to_string(), reason: reason },
                "agent from {peer} refused: {reason}"
            );
            let _ = send(&mut stream, &Message::Refused { reason }).await;
            let _ = stream.shutdown().await;
            if tokio::time::timeout(REFUSAL_GRACE, &mut driver).await.is_err() {
                driver.abort();
            }
            return;
        }
    };
    let names: Vec<&str> = databases.iter().map(|d| d.name.as_str()).collect();
    let list = names.join(", ");
    let tokens = match (token_logins, access_logins) {
        (true, true) => ", and takes token logins and access token logins",
        (true, false) => ", and takes token logins",
        _ => "",
    };
    event!(
        Info, "agent_registered",
        { agent: name, peer: peer.to_string(), databases: names, token_logins: token_logins, access_logins: access_logins },
        "agent {name} from {peer} registered {list}{tokens}"
    );
    let link = shared
        .agents
        .add(name.clone(), key_hash, control, databases, token_logins, access_logins);
    let welcome = Message::Welcome {
        v,
        proxies: shared.agents.proxies(),
        address: shared.agents.address(),
    };
    let reason = match send(&mut stream, &welcome).await {
        Ok(()) => keep(&link, &mut stream, decoder, &shared, &mut driver).await,
        Err(e) => e.to_string(),
    };
    shared.agents.remove(link.id);
    // yamux writes only while its session is driven: a `refused` just sent goes out only if the
    // driver keeps running until the agent hangs up, or for a moment at most.
    let _ = stream.shutdown().await;
    if !driver.is_finished() && tokio::time::timeout(REFUSAL_GRACE, &mut driver).await.is_err() {
        driver.abort();
    }
    event!(
        Info, "agent_gone", { agent: name, reason: reason },
        "agent {name} gone: {reason}"
    );
}

/// Keeps a registered agent's control stream until the tunnel ends, and says why it ended.
async fn keep(
    link: &Arc<AgentLink>,
    stream: &mut StreamHandle,
    mut decoder: Decoder,
    shared: &Shared,
    driver: &mut tokio::task::JoinHandle<()>,
) -> String {
    let settings = shared.settings;
    let mut closed = link.closed();
    // The welcome carried the list as it was; only later changes are sent.
    let mut proxies = shared.agents.watch_proxies();
    proxies.borrow_and_update();
    let mut leaving = shared.agents.watch_leaving();
    // A tunnel registered while the proxy is already stopping hears so at once.
    if *leaving.borrow_and_update()
        && let Err(e) = send(stream, &Message::Goaway).await
    {
        return e.to_string();
    }
    let mut role_checks = shared.role_checks.clone();
    let mut check_at = Instant::now() + *role_checks.borrow_and_update();
    let mut heartbeat = tokio::time::interval(settings.heartbeat);
    heartbeat.tick().await;
    let mut heard = Instant::now();
    let mut ping = 0u64;
    let mut buf = [0u8; 4096];
    loop {
        loop {
            let message = match decoder.next_message() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(e) => return e.to_string(),
            };
            let answer = match message {
                Message::Ping { id } => Some(Message::Pong { id }),
                Message::Update { databases } => {
                    let denied = shared.agents.refused_now(&link.key_hash(), &databases);
                    if !denied.is_empty() {
                        let reason = format!("the registration key does not admit database {}", denied.join(", "));
                        let _ = send(stream, &Message::Refused { reason: reason.clone() }).await;
                        return reason;
                    }
                    link.set_databases(databases);
                    None
                }
                Message::Locked { roles } => {
                    let scope = link.scope();
                    for role in roles {
                        let n = shared.sessions.end_role(&role, &scope).await;
                        let agent = &link.name;
                        event!(
                            Info, "role_locked_out", { role: role, sessions: n, agent: agent },
                            "agent {agent}: role {role} can no longer log in; ended {n} session(s)"
                        );
                    }
                    None
                }
                Message::Hello { .. } => return "a second hello".to_string(),
                // Anything else is for a later version.
                _ => None,
            };
            if let Some(answer) = answer
                && let Err(e) = send(stream, &answer).await
            {
                return e.to_string();
            }
        }
        tokio::select! {
            read = stream.read(&mut buf) => match read {
                Ok(0) => return "the control stream ended".to_string(),
                Ok(n) => {
                    decoder.extend(&buf[..n]);
                    heard = Instant::now();
                }
                Err(e) => return e.to_string(),
            },
            _ = heartbeat.tick() => {
                if heard.elapsed() > settings.timeout {
                    return format!("silent for {:?}", settings.timeout);
                }
                ping += 1;
                if let Err(e) = send(stream, &Message::Ping { id: ping }).await {
                    return e.to_string();
                }
            }
            _ = closed.changed() => {
                let reason = "its registration key no longer admits its databases".to_string();
                let _ = send(stream, &Message::Refused { reason: reason.clone() }).await;
                return reason;
            }
            Ok(()) = proxies.changed() => {
                let list = proxies.borrow_and_update().clone();
                if let Err(e) = send(stream, &Message::Proxies { proxies: list }).await {
                    return e.to_string();
                }
            }
            Ok(()) = leaving.changed() => {
                if *leaving.borrow_and_update()
                    && let Err(e) = send(stream, &Message::Goaway).await
                {
                    return e.to_string();
                }
            }
            () = tokio::time::sleep_until(check_at) => {
                check_at = Instant::now() + *role_checks.borrow();
                let roles = shared.sessions.roles(&link.scope());
                if !roles.is_empty()
                    && let Err(e) = send(stream, &Message::CheckRoles { roles }).await
                {
                    return e.to_string();
                }
            }
            Ok(()) = role_checks.changed() => {
                check_at = Instant::now() + *role_checks.borrow_and_update();
            }
            _ = &mut *driver => return "the tunnel ended".to_string(),
        }
    }
}
