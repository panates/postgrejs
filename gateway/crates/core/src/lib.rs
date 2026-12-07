//! The relay at the heart of the gateway: it accepts WebSocket connections and carries the
//! PostgreSQL wire protocol between each one and a TCP connection to PostgreSQL.
//!
//! One WebSocket is one PostgreSQL connection. Bytes from the client arrive as binary frames and
//! are written to PostgreSQL as they are; bytes from PostgreSQL go back as binary frames. The relay
//! reads only the client's first message, to learn the role and database of a login, and the
//! headers of the server's messages, to learn how the login ended and where it may put messages
//! of its own (see [`wire`]). Everything else passes through unread, so authentication,
//! transactions, `COPY` and `LISTEN/NOTIFY` work as they do over TCP. A cancel request is a
//! connection of its own, as it is over TCP.
//!
//! Every login opens a session (see [`session`]). The relay hands the client the session's token
//! as a `ParameterStatus` named `postgrejs.gateway_token`, just before the first `ReadyForQuery`,
//! and a fresh one every [`session::Settings::token_renewal`]. A later connection that presents
//! the token in its subprotocol list joins the session instead of opening another, and ending the
//! session closes all of them.
//!
//! Before a connection starts, the handshake's `Origin` is checked against [`Origins`]. With a TLS
//! configuration the relay serves `wss://` (see [`tls`]). Both can change while the relay runs,
//! through [`Live`].
//!
//! A login goes to the server [`Upstreams`] names for its database. A cancel request goes to the
//! server whose backend it names, or to every server when the relay does not know the backend.

pub mod access;
pub mod agents;
pub mod client;
mod der;
pub mod duration;
pub mod files;
pub mod limits;
pub mod log;
pub mod log_file;
pub mod metrics;
pub mod monitor;
mod oauth;
pub mod oidc;
mod origin;
pub mod peers;
pub mod pg_tls;
pub mod secret;
pub mod service;
pub mod session;
pub mod state;
pub mod tls;
pub mod token;
pub mod tunnel;
pub mod upstream;
pub mod wire;

pub use origin::Origins;
pub use upstream::Upstreams;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use agents::{Agents, ConnRead, ConnWrite, Target};
use bytes::Bytes;
use client::ClientAddresses;
use fastwebsockets::{Frame, OpCode, Payload, WebSocket, WebSocketError, WebSocketRead, WebSocketWrite, upgrade};
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper::header::{HeaderValue, SEC_WEBSOCKET_PROTOCOL};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use limits::{Admission, Limiter, Limits, Refusal};
use metrics::RelayStats;
use session::{Membership, Sessions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use upstream::{BackendKeys, Registered};
use wire::{
    BackendKey, FirstAuthentication, FirstMessage, Login, Splitter, Startup, first_authentication, first_message_len,
    login_outcome, names_a_ticket, parse_first_message,
};

/// Any error a connection ends with. Connections log it; nothing above them handles it.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// What the relay needs to know. The client never chooses where a connection goes.
#[derive(Debug, Clone)]
pub struct Config {
    /// The PostgreSQL servers connections are relayed to, by database.
    pub upstreams: Upstreams,
    /// The agents with a tunnel to this proxy (see [`tunnel`]). A login for a database an agent
    /// serves goes through it before any of `upstreams`.
    pub agents: Arc<Agents>,
    /// The browser origins that may connect.
    pub origins: Origins,
    /// Serves `wss://` with this configuration when set, plain `ws://` when not.
    pub tls: Option<Arc<ServerConfig>>,
    /// How long tokens and sessions live.
    pub sessions: session::Settings,
    /// Lets a login go on when the server lets it in without asking for a password. Off, such a
    /// login gets `28000`: through an agent on the database host, or to a server that trusts the
    /// proxy's address, it would admit anyone from the internet as any role.
    pub allow_passwordless: bool,
    /// The access tokens the proxy made, read from `[access] tokens_file`: a login that presents one
    /// gets in as its role without a password, through an agent that takes token logins. `None`
    /// when no file is set, and every access token is then refused.
    pub access_tokens: Option<Arc<access::AccessTokens>>,
    /// The identity providers whose tokens log in as the role a claim names, through an agent that
    /// takes token logins. `None` refuses every such token.
    pub oidc: Option<Arc<oidc::Oidc>>,
    /// How long a client has to send its HTTP request, and then, after the WebSocket upgrade, its
    /// first message, before the relay drops it. [`HANDSHAKE_TIMEOUT`] in the proxy.
    pub handshake_timeout: Duration,
}

/// How long a client has to send its HTTP request, and then its first message: a connection that
/// sends nothing is not held. PostgreSQL's own `authentication_timeout` cannot cover this, since no
/// server connection exists yet.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The subprotocol a client asks for to speak to this relay, and the one the relay chooses.
pub const SUBPROTOCOL: &str = "postgrejs.v1";
/// The prefix of the subprotocol entry that carries a token: `postgrejs.token.<jwt>`.
pub const TOKEN_SUBPROTOCOL_PREFIX: &str = "postgrejs.token.";
/// The `ParameterStatus` name the token is delivered under.
pub const TOKEN_PARAMETER: &str = "postgrejs.gateway_token";

/// Close code sent when the client's first message is not one PostgreSQL would accept.
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;
/// Close code sent when the client sends a text frame: the protocol is binary.
pub const CLOSE_UNSUPPORTED_DATA: u16 = 1003;
/// Close code sent when a token names another role or database than the login.
pub const CLOSE_POLICY_VIOLATION: u16 = 1008;
/// Close code sent when PostgreSQL cannot be reached, or the connection to it fails.
pub const CLOSE_INTERNAL_ERROR: u16 = 1011;
/// Close code a client sends to log out: it ends the whole session, not only its own connection.
pub const CLOSE_LOGOUT: u16 = 4001;
/// Close code sent when the session has ended, or the token presented does not admit to one. The
/// client should report the end of its session rather than reconnect.
pub const CLOSE_SESSION_ENDED: u16 = 4003;

/// How long a connection waits for the client to answer a close frame after PostgreSQL has hung
/// up, before it drops the WebSocket.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// How long a client has to finish the TLS handshake.
pub(crate) const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The size of the buffer each connection reads PostgreSQL's bytes into. A read sends at most
/// this many bytes of PostgreSQL's in one frame.
const READ_BUFFER: usize = 64 * 1024;

/// Accepts connections on `listener` until it fails, and relays every WebSocket among them to
/// one of `config.upstreams`. Each connection runs on its own task.
///
/// A request that is not a WebSocket upgrade gets `426 Upgrade Required`, and a handshake from an
/// origin `config.origins` does not allow gets `403 Forbidden`. Every connection writes
/// `connection <n> opened from <address>` to standard error before the handshake completes, and
/// `connection <n> closed` when it ends.
pub async fn serve(listener: TcpListener, config: Config) -> std::io::Result<()> {
    serve_with(listener, config.clone(), Sessions::new(config.sessions)).await
}

/// [`serve`] with sessions made by the caller, which can then watch or end them.
pub async fn serve_with(listener: TcpListener, config: Config, sessions: Arc<Sessions>) -> std::io::Result<()> {
    let live = Live::new(&config);
    serve_live(listener, config, sessions, live).await
}

/// [`serve_with`] with origins, a certificate and access tokens the caller can change while it
/// runs, through `live`. `config.origins`, `config.tls` and `config.access_tokens` are not read:
/// `live` holds them.
pub async fn serve_live(
    listener: TcpListener,
    config: Config,
    sessions: Arc<Sessions>,
    live: Live,
) -> std::io::Result<()> {
    let shared = Arc::new(Shared {
        config,
        live,
        sessions,
        keys: BackendKeys::new(),
        connections: AtomicU64::new(0),
    });
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Out of file descriptors, a connection reset before it was accepted: neither
            // is a reason to stop serving everyone else.
            Err(e) => {
                event!(Error, "accept_failed", { error: e.to_string() }, "accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // A trusted balancer's word on the client comes before TLS with the PROXY protocol, and
        // with the HTTP request otherwise; until then only the rate in all can be checked.
        let addresses = shared.live.client_addresses();
        let trusted = addresses.trusts(peer.ip());
        let reads_header = trusted && addresses.proxy_protocol;
        let forwarded = trusted && !addresses.proxy_protocol;
        if !reads_header {
            let admission = match forwarded {
                true => shared.live.limiter.admit_all(),
                false => shared.live.limiter.admit(peer.ip()),
            };
            if let Admission::Refused { why, first } = admission {
                log_refused(&shared.live.stats, why, first, peer.ip());
                continue;
            }
        }
        // Counted among the open connections from here until it closes: against its address too
        // when that is known, and behind a balancer once the balancer names the client.
        let known = (!reads_header && !forwarded).then(|| peer.ip());
        let slot = match shared.live.limiter.enter(known) {
            Ok(slot) => slot,
            Err((why, first)) => {
                log_refused(&shared.live.stats, why, first, peer.ip());
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        keep_alive(&stream);
        let shared = shared.clone();
        let acceptor = shared.live.acceptor();
        tokio::spawn(async move {
            let mut stream = stream;
            let mut peer = Peer {
                addr: peer,
                forwarded,
                slot,
            };
            if reads_header {
                let via = peer.addr;
                match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, client::read_proxy_header(&mut stream)).await {
                    Ok(Ok(source)) => peer.addr = source.unwrap_or(via),
                    Ok(Err(e)) => {
                        return event!(
                            Warn, "proxy_header_failed", { peer: via.to_string(), error: e.clone() },
                            "dropped a connection from {via}: {e}"
                        );
                    }
                    Err(_) => {
                        return event!(
                            Warn, "proxy_header_timeout", { peer: via.to_string() },
                            "dropped a connection from {via}: no PROXY protocol header in time"
                        );
                    }
                }
                if let Admission::Refused { why, first } = shared.live.limiter.admit(peer.addr.ip()) {
                    return log_refused(&shared.live.stats, why, first, peer.addr.ip());
                }
                if let Err((why, first)) = peer.slot.place(peer.addr.ip()) {
                    return log_refused(&shared.live.stats, why, first, peer.addr.ip());
                }
            }
            let Some(acceptor) = acceptor else {
                return serve_http(stream, peer, shared).await;
            };
            let peer_text = peer.addr.to_string();
            let addr = peer.addr;
            match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => serve_http(tls, peer, shared).await,
                Ok(Err(e)) => event!(
                    Warn, "tls_failed", { peer: peer_text, error: e.to_string() },
                    "TLS handshake with {addr} failed: {e}"
                ),
                Err(_) => event!(
                    Warn, "tls_timeout", { peer: peer_text },
                    "TLS handshake with {addr} timed out"
                ),
            }
        });
    }
}

/// Has the system probe an accepted socket once it has been idle for a minute, so that a client
/// gone without closing its connection, such as a laptop put to sleep, is noticed within about a
/// minute and a half and gives its place among the open connections back.
pub(crate) fn keep_alive(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
        .with_retries(3);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

/// Counts a connection over a rate or a cap, and logs it once for each run of them.
fn log_refused(stats: &RelayStats, why: Refusal, first: bool, address: std::net::IpAddr) {
    stats.refuse(why);
    if !first {
        return;
    }
    let ip = address.to_string();
    match why {
        Refusal::Address(n) => event!(
            Warn, "handshakes_limited", { peer: ip, limit: n },
            "dropping connections from {ip}: more than {n} a second from one address"
        ),
        Refusal::All(n) => event!(
            Warn, "handshakes_limited", { limit: n },
            "dropping connections: more than {n} a second in all"
        ),
        Refusal::OpenAddress(n) => event!(
            Warn, "connections_limited", { peer: ip, limit: n },
            "dropping connections from {ip}: {n} open from that address already"
        ),
        Refusal::OpenAll(n) => event!(
            Warn, "connections_limited", { limit: n },
            "dropping connections: {n} open already"
        ),
    }
}

/// Where a connection comes from: its client, or a trusted balancer whose handshake's
/// `X-Forwarded-For` names the client (`forwarded`).
#[derive(Debug, Clone)]
struct Peer {
    addr: SocketAddr,
    forwarded: bool,
    /// Its place among the open connections, which the relay keeps until the connection closes.
    slot: Arc<limits::ConnectionSlot>,
}

/// The settings a running relay can change without dropping a connection: which origins may
/// connect, and the TLS certificate. A clone is a handle to the same settings.
#[derive(Clone)]
pub struct Live {
    inner: Arc<RwLock<LiveSettings>>,
    limiter: Arc<Limiter>,
    stats: Arc<RelayStats>,
}

struct LiveSettings {
    origins: Origins,
    tls: Option<TlsAcceptor>,
    /// When the certificate served expires, in Unix seconds, as its owner last said.
    expiry: Option<u64>,
    client_addresses: ClientAddresses,
    access_tokens: Option<Arc<access::AccessTokens>>,
}

impl Live {
    /// The origins, certificate and access tokens of `config`, as the relay starts with them.
    pub fn new(config: &Config) -> Self {
        let live = Self::with(config.origins.clone(), config.tls.clone());
        live.set_access_tokens(config.access_tokens.clone());
        live
    }

    /// These origins and this certificate. The agents' listener, which no browser reaches, uses
    /// only the certificate.
    pub fn with(origins: Origins, tls: Option<Arc<ServerConfig>>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(LiveSettings {
                origins,
                tls: tls.map(TlsAcceptor::from),
                expiry: None,
                client_addresses: ClientAddresses::default(),
                access_tokens: None,
            })),
            limiter: Limiter::new(),
            stats: Arc::default(),
        }
    }

    /// Takes the client's address from these balancers from the next connection on (see
    /// [`client`]).
    pub fn set_client_addresses(&self, addresses: ClientAddresses) {
        self.inner.write().expect("not poisoned").client_addresses = addresses;
    }

    fn client_addresses(&self) -> ClientAddresses {
        self.inner.read().expect("not poisoned").client_addresses.clone()
    }

    /// Checks access tokens against these from the next login on; `None` refuses every one.
    /// Sessions already opened with a token that is gone are not ended here: see
    /// [`Sessions::end_opened_by`].
    pub fn set_access_tokens(&self, tokens: Option<Arc<access::AccessTokens>>) {
        self.inner.write().expect("not poisoned").access_tokens = tokens;
    }

    /// The access tokens logins are checked against.
    pub fn access_tokens(&self) -> Option<Arc<access::AccessTokens>> {
        self.inner.read().expect("not poisoned").access_tokens.clone()
    }

    /// Applies these limits from the next connection on (see [`limits`]).
    pub fn set_limits(&self, limits: Limits) {
        self.limiter.set_limits(limits);
    }

    /// What counts connections against the limits.
    pub fn limiter(&self) -> &Arc<Limiter> {
        &self.limiter
    }

    /// What the relay has counted, for the metrics.
    pub fn stats(&self) -> &Arc<RelayStats> {
        &self.stats
    }

    /// Records when the certificate served expires, in Unix seconds, for the metrics. The relay
    /// does not read it: whoever calls [`Live::set_tls`] knows it (see [`tls::certificate`]).
    pub fn set_expiry(&self, not_after: Option<u64>) {
        self.inner.write().expect("not poisoned").expiry = not_after;
    }

    /// When the certificate served expires, as last recorded.
    pub fn expiry(&self) -> Option<u64> {
        self.inner.read().expect("not poisoned").expiry
    }

    /// Admits these origins from the next handshake on.
    pub fn set_origins(&self, origins: Origins) {
        self.inner.write().expect("not poisoned").origins = origins;
    }

    /// Serves this certificate from the next connection on. Connections already open keep the
    /// one they were made with.
    ///
    /// # Errors
    ///
    /// When the relay serves plain `ws://`: turning TLS on takes a restart, because clients would
    /// have to change the address they connect to.
    pub fn set_tls(&self, tls: Arc<ServerConfig>) -> Result<(), Error> {
        let mut live = self.inner.write().expect("not poisoned");
        if live.tls.is_none() {
            return Err("the relay serves plain ws://; TLS takes a restart".into());
        }
        live.tls = Some(TlsAcceptor::from(tls));
        Ok(())
    }

    fn acceptor(&self) -> Option<TlsAcceptor> {
        self.inner.read().expect("not poisoned").tls.clone()
    }

    fn allows(&self, origin: Option<&str>) -> bool {
        self.inner.read().expect("not poisoned").origins.allows(origin)
    }
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let live = self.inner.read().expect("not poisoned");
        f.debug_struct("Live")
            .field("origins", &live.origins)
            .field("tls", &live.tls.is_some())
            .field("limits", &self.limiter.limits())
            .finish()
    }
}

/// What every connection of one [`serve_live`] shares.
struct Shared {
    config: Config,
    live: Live,
    sessions: Arc<Sessions>,
    keys: Arc<BackendKeys>,
    connections: AtomicU64,
}

/// Serves HTTP on one connection, plain or TLS, until the client closes it or upgrades it.
async fn serve_http<I>(io: I, peer: Peer, shared: Arc<Shared>)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let timeout = shared.config.handshake_timeout;
    let service = service_fn(move |req| handle(req, peer.clone(), shared.clone()));
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(timeout)
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades()
        .await;
}

/// Answers one HTTP request: a WebSocket upgrade starts a connection, anything else is refused.
async fn handle(
    mut req: Request<Incoming>,
    peer: Peer,
    shared: Arc<Shared>,
) -> Result<Response<Empty<Bytes>>, std::convert::Infallible> {
    if !upgrade::is_upgrade_request(&req) {
        return Ok(Response::builder()
            .status(StatusCode::UPGRADE_REQUIRED)
            .header(header::UPGRADE, "websocket")
            .body(Empty::new())
            .expect("a fixed response is valid"));
    }
    // The client's address, for the log and the rate per address. Behind a balancer that sends
    // no X-Forwarded-For, the balancer's own: it was counted in all at accept.
    let forwarded = peer.forwarded.then(|| {
        let values = req.headers().get_all("x-forwarded-for");
        shared
            .live
            .client_addresses()
            .forwarded_for(values.iter().filter_map(|v| v.to_str().ok()))
    });
    let slot = peer.slot.clone();
    let peer = match forwarded.flatten() {
        Some(client) => {
            let refused = match shared.live.limiter.admit_address(client) {
                Admission::Refused { why, first } => Some((why, first)),
                Admission::Admitted => slot.place(client).err(),
            };
            if let Some((why, first)) = refused {
                log_refused(&shared.live.stats, why, first, client);
                return Ok(Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .body(Empty::new())
                    .expect("a fixed response is valid"));
            }
            client.to_string()
        }
        None => peer.addr.to_string(),
    };
    let origin = req.headers().get(header::ORIGIN).map(|v| v.to_str().unwrap_or("?"));
    if !shared.live.allows(origin) {
        let origin = origin.unwrap_or_default();
        event!(
            Warn, "origin_refused", { peer: peer.clone(), origin: origin },
            "refused {peer}: origin {origin} is not allowed"
        );
        return Ok(Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Empty::new())
            .expect("a fixed response is valid"));
    }
    let (speaks_v1, token) = subprotocols(&req);
    let (mut response, upgraded) = match upgrade::upgrade(&mut req) {
        Ok(pair) => pair,
        Err(_) => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Empty::new())
                .expect("a fixed response is valid"));
        }
    };
    if speaks_v1 {
        response
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(SUBPROTOCOL));
    }
    let id = shared.connections.fetch_add(1, Ordering::Relaxed) + 1;
    let open = shared.live.stats.opened();
    // Written before the 101 goes out, so a client that has its handshake answered can count on
    // the line being there already. The tests count connections this way.
    event!(
        Info, "connection_opened", { connection: id, peer: peer.to_string() },
        "connection {id} opened from {peer}"
    );
    tokio::spawn(async move {
        let result = match upgraded.await {
            Ok(ws) => {
                let access_tokens = shared.live.access_tokens();
                let route = Route {
                    upstreams: &shared.config.upstreams,
                    agents: &shared.config.agents,
                    keys: &shared.keys,
                    allow_passwordless: shared.config.allow_passwordless,
                    access_tokens: access_tokens.as_deref(),
                    oidc: shared.config.oidc.as_deref(),
                    limiter: &shared.live.limiter,
                    stats: &shared.live.stats,
                    handshake_timeout: shared.config.handshake_timeout,
                };
                relay(ws, route, id, shared.sessions.clone(), token).await
            }
            Err(e) => Err(e.into()),
        };
        match result {
            Ok(()) => event!(Info, "connection_closed", { connection: id }, "connection {id} closed"),
            Err(e) => event!(
                Info, "connection_closed", { connection: id, error: e.to_string() },
                "connection {id} closed: {e}"
            ),
        }
        drop((open, slot));
    });
    Ok(response)
}

/// Reads the handshake's subprotocol list: whether it asks for [`SUBPROTOCOL`], and the token it
/// carries, if it carries one. A token without [`SUBPROTOCOL`] is ignored.
fn subprotocols<B>(req: &Request<B>) -> (bool, Option<String>) {
    let mut speaks_v1 = false;
    let mut token = None;
    for value in req.headers().get_all(SEC_WEBSOCKET_PROTOCOL) {
        for entry in value.to_str().unwrap_or_default().split(',').map(str::trim) {
            if entry == SUBPROTOCOL {
                speaks_v1 = true;
            } else if let Some(t) = entry.strip_prefix(TOKEN_SUBPROTOCOL_PREFIX) {
                token = Some(t.to_string());
            }
        }
    }
    (speaks_v1, token.filter(|_| speaks_v1))
}

/// A login on its way: the role and database it names, and the session its token named, if it
/// presented one.
struct Pending {
    startup: Startup,
    joining: Option<String>,
    /// For a login with an access token, the sid its ticket named and, for a token of the
    /// proxy's own, its SHA-256: the session it opens once it is in. An identity provider's token
    /// is not recorded: it is not in the file, so a reload would take it for one removed.
    opening: Option<(String, Option<[u8; 32]>)>,
}

/// Where a connection may go: the servers by database, and the backends with a connection on this
/// relay, by key.
#[derive(Debug, Clone, Copy)]
pub struct Route<'a> {
    pub upstreams: &'a Upstreams,
    pub agents: &'a Arc<Agents>,
    pub keys: &'a Arc<BackendKeys>,
    /// Whether a login the server lets in without a password may go on (see
    /// [`Config::allow_passwordless`]).
    pub allow_passwordless: bool,
    /// The access tokens a login may present (see [`Config::access_tokens`]).
    pub access_tokens: Option<&'a access::AccessTokens>,
    /// The identity providers a login's token may come from (see [`Config::oidc`]).
    pub oidc: Option<&'a oidc::Oidc>,
    /// What counts each role's connections against its limit.
    pub limiter: &'a Arc<Limiter>,
    /// What counts the bytes relayed.
    pub stats: &'a Arc<RelayStats>,
    /// How long the client has to send its first message (see [`Config::handshake_timeout`]).
    pub handshake_timeout: Duration,
}

impl Route<'_> {
    /// Where a login for `database` goes: an agent that serves it, else the upstream that takes it.
    fn target(&self, database: &str) -> Option<Target> {
        if let Some(link) = self.agents.pick(database) {
            return Some(Target::Agent(link));
        }
        self.upstreams.route(database).map(|a| Target::Address(a.to_string()))
    }
}

/// Relays one WebSocket, connection number `id`, to a new TCP connection to the server `route`
/// names until either side ends, putting it in a session of `sessions` once it logs in.
///
/// The connection to PostgreSQL opens only once the client's first message has arrived, so a
/// client that sends nothing, or something PostgreSQL would refuse, never reaches it. An
/// `SSLRequest` or `GSSENCRequest` is declined with `N`, as a server without encryption does: the
/// WebSocket's own TLS is what protects the client's side. A malformed first message closes the
/// connection with code 1002, and so does a `StartupMessage` that names a parameter the proxy
/// keeps for the tickets of token logins. A login for a database no server takes gets the `ErrorResponse`
/// PostgreSQL sends for one that does not exist, `3D000`, and connects nowhere, and one for a role
/// that holds as many connections as `route.limiter` allows gets the `53300` of a role with too
/// many connections.
///
/// A cancel request goes to the server holding the backend it names, or, when no connection on
/// this relay has that backend, to every server: one that does not know the key ignores it.
///
/// A `token` from the subprotocol list is checked before PostgreSQL sees anything: a token that
/// fails, or names a session that has ended, closes the connection with code 4003, and one that
/// names another role or database than the `StartupMessage` with code 1008. A `StartupMessage`
/// that names no role takes the session's. A login is logged as
/// `connection <id> logged in as <role> to <database>, session <sid>` or
/// `connection <id> login as <role> to <database> failed` when the server settles it.
///
/// When the client closes the WebSocket, everything it sent before is written to PostgreSQL
/// first, and only then is the TCP connection shut down; with close code 4001 it ends its session
/// as well. When PostgreSQL hangs up, the client gets a close frame. A text frame from the client
/// closes the connection with code 1003.
///
/// # Errors
///
/// When PostgreSQL cannot be reached (the client gets close code 1011 first), when the first
/// message is malformed, or when either connection fails.
pub async fn relay<S>(
    mut ws: WebSocket<S>,
    route: Route<'_>,
    id: u64,
    sessions: Arc<Sessions>,
    token: Option<String>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    ws.set_auto_close(true);
    ws.set_auto_pong(true);
    let Ok(read) = tokio::time::timeout(route.handshake_timeout, read_first_message(&mut ws)).await else {
        event!(
            Warn, "first_message_timeout", { connection: id },
            "connection {id} closed: no startup message in time"
        );
        let _ = ws
            .write_frame(Frame::close(CLOSE_POLICY_VIOLATION, b"no startup message in time"))
            .await;
        return Ok(());
    };
    let Some((first, mut received)) = read? else {
        return Ok(());
    };
    route.stats.add_to_server(received.len());
    let (pending, upstream, _slot) = match first {
        FirstMessage::Startup(mut startup) => {
            // An access token comes out of the message whatever becomes of the login: no server
            // ever sees it. Beside a gateway token it is not needed, and is ignored.
            let presented = take_access_token(&mut received)?;
            let checked = match &token {
                Some(t) => Some(sessions.check(t).await),
                None => None,
            };
            // A login that joins a session may leave the role out, as one with an access token
            // may: it is the session's role.
            if startup.user.is_empty()
                && let Some(Ok(claims)) = &checked
            {
                set_user(&mut received, &mut startup, &claims.sub)?;
            }
            let opening = match presented {
                Some(access) if token.is_none() => {
                    match admit_access(&route, &access, &mut startup, &mut received).await {
                        Ok(hash) => Some(hash),
                        Err(why) => return refuse_access(&mut ws, id, &startup, &why).await,
                    }
                }
                _ => None,
            };
            let target = match (opening, &token) {
                // Only a token login gets a role in without its password, and only an agent that
                // checks the role may take one with an access token.
                (Some(_), _) => route.agents.pick_access_login(&startup.database).map(Target::Agent),
                // A session opened with an access token has no password to fall back to, so a
                // gateway token prefers an agent that takes token logins too.
                (None, Some(_)) => route
                    .agents
                    .pick_token_login(&startup.database)
                    .map(Target::Agent)
                    .or_else(|| route.target(&startup.database)),
                (None, None) => route.target(&startup.database),
            };
            if opening.is_some() && target.is_none() {
                let why = format!(
                    "no agent that takes access token logins serves database {}",
                    startup.database
                );
                return refuse_access(&mut ws, id, &startup, &why).await;
            }
            let Some(upstream) = target else {
                let database = &startup.database;
                event!(
                    Warn, "unknown_database", { connection: id, role: startup.user, database: database },
                    "connection {id} refused: no upstream takes database {database}"
                );
                let message = format!("database \"{database}\" does not exist");
                let _ = ws
                    .write_frame(Frame::binary(Payload::Owned(error_response("3D000", &message))))
                    .await;
                let _ = ws.write_frame(Frame::close(1000, b"")).await;
                return Ok(());
            };
            // Held until the connection ends: a role's login in progress takes a place as well.
            let slot = match route.limiter.enter_role(&upstream.to_string(), &startup.user) {
                Ok(slot) => slot,
                Err(limit) => {
                    let user = &startup.user;
                    event!(
                        Warn, "role_limited", { connection: id, role: user, limit: limit, upstream: upstream.to_string() },
                        "connection {id} refused: role {user} has reached its connection limit of {limit} on {upstream}"
                    );
                    let message = format!("too many connections for role \"{user}\"");
                    let _ = ws
                        .write_frame(Frame::binary(Payload::Owned(error_response("53300", &message))))
                        .await;
                    let _ = ws.write_frame(Frame::close(1000, b"")).await;
                    return Ok(());
                }
            };
            let joining = match checked {
                None => None,
                Some(Err(session::Refusal::Unavailable)) => {
                    event!(
                        Error, "state_unavailable", { connection: id },
                        "connection {id} refused: the state database is unavailable"
                    );
                    let _ = ws
                        .write_frame(Frame::close(CLOSE_INTERNAL_ERROR, b"state database unavailable"))
                        .await;
                    return Ok(());
                }
                Some(Err(refusal)) => {
                    let reason = refusal.to_string();
                    event!(
                        Info, "token_refused", { connection: id, reason: reason },
                        "connection {id} refused: {refusal}"
                    );
                    let _ = ws
                        .write_frame(Frame::close(CLOSE_SESSION_ENDED, reason.as_bytes()))
                        .await;
                    return Ok(());
                }
                Some(Ok(claims)) if claims.sub != startup.user || claims.aud != startup.database => {
                    event!(
                        Warn, "token_mismatch", { connection: id, role: startup.user, database: startup.database },
                        "connection {id} refused: its token is for another role or database"
                    );
                    let _ = ws
                        .write_frame(Frame::close(CLOSE_POLICY_VIOLATION, b"token does not match the login"))
                        .await;
                    return Ok(());
                }
                Some(Ok(claims)) => Some(claims.sid),
            };
            let opening = opening.map(|hash| (session::new_sid(), hash));
            (
                Some(Pending {
                    startup,
                    joining,
                    opening,
                }),
                upstream,
                Some(slot),
            )
        }
        FirstMessage::Cancel(key) => {
            event!(Info, "cancel_request", { connection: id }, "connection {id} is a cancel request");
            match route.keys.find(&key) {
                Some(upstream) => (None, upstream, None),
                None => return broadcast_cancel(ws, route, &received).await,
            }
        }
        FirstMessage::EncryptionRequest => unreachable!("read_first_message declines these"),
    };
    // A login with a live token, to an agent that takes token logins, first tries to reach the
    // server without the password. Whatever goes wrong, the client has seen nothing of it yet,
    // and logs in through the agent's usual route instead.
    let mut preread = None;
    let connected = match (&pending, &upstream) {
        // An access token's login has no password to fall back to.
        (
            Some(Pending {
                opening: Some((sid, _)),
                startup,
                ..
            }),
            Target::Agent(link),
        ) => match oauth::token_login(link, &received, sid, true).await {
            Ok(login) => {
                preread = Some(login.preread);
                Ok((login.read, login.write))
            }
            Err(why) => {
                let why = format!("the token login through agent {} failed: {why}", link.name);
                return refuse_access(&mut ws, id, startup, &why).await;
            }
        },
        (Some(Pending { joining: Some(sid), .. }), Target::Agent(link)) if link.token_logins => {
            match oauth::token_login(link, &received, sid, false).await {
                Ok(login) => {
                    event!(
                        Debug, "token_login", { connection: id, agent: link.name.clone() },
                        "connection {id} logged in to agent {} with its token", link.name
                    );
                    preread = Some(login.preread);
                    Ok((login.read, login.write))
                }
                Err(why) => {
                    event!(
                        Warn, "token_login_failed", { connection: id, agent: link.name.clone(), reason: why.clone() },
                        "connection {id} logs in with its password: the token login through agent {} failed: {why}",
                        link.name
                    );
                    upstream.connect().await
                }
            }
        }
        _ => upstream.connect().await,
    };
    // Frames the client sends while this connects wait in the WebSocket's socket and are read
    // afterwards, so a cancel request - one frame followed at once by a close - still reaches
    // PostgreSQL. The Node test relay lost it in three runs of five by dropping queued bytes.
    let (tcp_read, mut tcp_write) = match connected {
        Ok(halves) => halves,
        Err(e) => {
            let _ = ws
                .write_frame(Frame::close(CLOSE_INTERNAL_ERROR, b"upstream unreachable"))
                .await;
            return Err(format!("cannot connect to {upstream}: {e}").into());
        }
    };
    if preread.is_none() {
        tcp_write.write_all(&received).await?;
    }
    let (ws_read, ws_write) = ws.split(tokio::io::split);
    let writer = Arc::new(Mutex::new(Writer {
        ws: ws_write,
        closed: false,
        stats: Some(route.stats.clone()),
    }));
    // The session this connection joins, once it has logged in: the reading side needs it for a
    // logout.
    let joined = Arc::new(OnceLock::new());

    let mut inbound = tokio::spawn(client_to_upstream(
        ws_read,
        writer.clone(),
        tcp_write,
        sessions.clone(),
        joined.clone(),
        route.stats.clone(),
    ));
    let outbound = Outbound {
        id,
        writer: writer.clone(),
        sessions,
        joined,
        pending,
        membership: None,
        renew_at: None,
        renew_due: false,
        keys: route.keys.clone(),
        upstream,
        registered: None,
        allow_passwordless: route.allow_passwordless,
        preread,
    }
    .run(tcp_read)
    .await;
    if outbound.is_err() {
        let _ = writer.lock().await.send(Frame::close(CLOSE_INTERNAL_ERROR, b"")).await;
    }
    // PostgreSQL has hung up, or the session ended, and the client was sent a close frame. A
    // client that answers it ends the inbound side; one that never does would hold the task
    // forever.
    let inbound = match tokio::time::timeout(CLOSE_GRACE, &mut inbound).await {
        Ok(joined) => joined.unwrap_or_else(|e| Err(e.into())),
        Err(_) => {
            inbound.abort();
            Ok(())
        }
    };
    outbound.and(inbound)
}

/// Takes the access token out of the first message at the start of `received`, if it has one.
fn take_access_token(received: &mut Vec<u8>) -> Result<Option<String>, Error> {
    let len = first_message_len(received)?.expect("a whole first message was read");
    let Some((token, message)) = wire::take_access_token(&received[..len])? else {
        return Ok(None);
    };
    received.splice(..len, message);
    Ok(Some(token))
}

/// Checks an access token, and makes the login the role it names: `startup` and the first
/// message in `received` name that role from here on, and the database the login names, or the
/// role's own when it names none. A token of the proxy's own (`pgat_`) is looked up in
/// `route.access_tokens` and nowhere else; a JWT goes to `route.oidc`. Returns the SHA-256 of a
/// token of the proxy's own.
///
/// # Errors
///
/// Why the token gets no login, for the log.
async fn admit_access(
    route: &Route<'_>,
    token: &str,
    startup: &mut Startup,
    received: &mut Vec<u8>,
) -> Result<Option<[u8; 32]>, String> {
    let (role, database, hash) = if token.starts_with(access::TOKEN_PREFIX) {
        let Some(tokens) = route.access_tokens else {
            return Err("an access token, and no access token file is set ([access] tokens_file)".into());
        };
        let role = tokens
            .find(token)
            .map(|g| g.role.clone())
            .ok_or(access::Refusal::Unknown.to_string())?;
        let database = match startup.database.as_str() {
            "" => role.clone(),
            named => named.to_string(),
        };
        tokens
            .check(token, &database, access::today())
            .map_err(|refusal| match refusal {
                access::Refusal::Database => format!("the access token does not admit database {database}"),
                other => other.to_string(),
            })?;
        (role, database, Some(access::hash(token)))
    } else if token.split('.').count() == 3 {
        let Some(oidc) = route.oidc else {
            return Err("an identity provider's token, and no [[access.oidc]] is configured".into());
        };
        let admitted = oidc.check(token, &startup.database).await?;
        (admitted.role, admitted.database, None)
    } else {
        return Err("the access token is neither the proxy's own nor a JWT".into());
    };
    if !startup.user.is_empty() && startup.user != role {
        return Err(format!(
            "the access token is for role {role}, and the login names {}",
            startup.user
        ));
    }
    startup.database = database;
    set_user(received, startup, &role).map_err(|e| e.to_string())?;
    Ok(hash)
}

/// Names `role` in the `StartupMessage` at the start of `received`, and in `startup`.
///
/// # Errors
///
/// When the message cannot be read.
fn set_user(received: &mut Vec<u8>, startup: &mut Startup, role: &str) -> Result<(), wire::ProtocolError> {
    let len = first_message_len(received)?.expect("a whole first message was read");
    let message = wire::with_user(&received[..len], role)?;
    received.splice(..len, message);
    startup.user = role.to_string();
    Ok(())
}

/// Ends a login whose access token gets it nowhere: the client gets `28000`, and the log says
/// why, never the token itself.
async fn refuse_access<S>(ws: &mut WebSocket<S>, id: u64, startup: &Startup, why: &str) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Startup { user, database } = startup;
    event!(
        Warn, "access_token_refused", { connection: id, role: user, database: database, reason: why },
        "connection {id} refused: {why}"
    );
    let _ = ws
        .write_frame(Frame::binary(Payload::Owned(error_response(
            "28000",
            "access token refused",
        ))))
        .await;
    let _ = ws.write_frame(Frame::close(1000, b"")).await;
    Ok(())
}

/// Sends a cancel request this relay has no record of to every server, and closes the WebSocket
/// once each has hung up. A server ignores a key that is not its own, so only the one holding the
/// backend acts on it. This happens when the connection being cancelled runs on another proxy
/// behind the same address.
async fn broadcast_cancel<S>(mut ws: WebSocket<S>, route: Route<'_>, request: &[u8]) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let targets = route
        .upstreams
        .addresses()
        .into_iter()
        .map(|a| Target::Address(a.to_string()))
        .chain(route.agents.links().into_iter().map(Target::Agent));
    let mut sends = tokio::task::JoinSet::new();
    for target in targets {
        let request = request.to_vec();
        sends.spawn(async move {
            let (mut read, mut write) = target.connect().await?;
            write.write_all(&request).await?;
            write.shutdown().await?;
            // The server answers a cancel request by closing the connection.
            let mut rest = Vec::new();
            let _ = tokio::time::timeout(CLOSE_GRACE, read.read_to_end(&mut rest)).await;
            Ok::<(), std::io::Error>(())
        });
    }
    let total = sends.len();
    let mut failed = Vec::new();
    while let Some(sent) = sends.join_next().await {
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failed.push(e.to_string()),
            Err(e) => failed.push(e.to_string()),
        }
    }
    let _ = ws.write_frame(Frame::close(1000, b"")).await;
    if total > 0 && failed.len() == total {
        return Err(format!("cannot send the cancel request anywhere: {}", failed.join("; ")).into());
    }
    Ok(())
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
            Ok(Some((_, len))) if names_a_ticket(&buf[..len]) => {
                let why = "a startup parameter the gateway keeps for itself";
                let _ = ws.write_frame(Frame::close(CLOSE_PROTOCOL_ERROR, why.as_bytes())).await;
                return Err(wire::ProtocolError(why).into());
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

/// The writing half of a connection's WebSocket, shared by both directions: PostgreSQL's bytes go
/// out through it, and so do the pongs and the close reply the reading side owes the client.
pub(crate) struct Writer<W> {
    ws: WebSocketWrite<W>,
    /// Set once a close frame has gone out; nothing is sent after it.
    closed: bool,
    /// Where the binary frames sent are counted, when they are.
    stats: Option<Arc<RelayStats>>,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    pub(crate) async fn send(&mut self, frame: Frame<'_>) -> Result<(), WebSocketError> {
        if self.closed {
            return Ok(());
        }
        match frame.opcode {
            OpCode::Close => self.closed = true,
            OpCode::Binary => {
                if let Some(stats) = &self.stats {
                    stats.add_to_client(frame.payload.len());
                }
            }
            _ => {}
        }
        self.ws.write_frame(frame).await
    }
}

/// Copies the client's binary frames to PostgreSQL until the client closes the WebSocket, then
/// shuts the TCP connection down for writing - after the bytes already written, which is what a
/// cancel request needs. A close with code 4001 also ends the session in `joined`.
async fn client_to_upstream<R, W>(
    mut ws: WebSocketRead<R>,
    writer: Arc<Mutex<Writer<W>>>,
    mut tcp: ConnWrite,
    sessions: Arc<Sessions>,
    joined: Arc<OnceLock<String>>,
    stats: Arc<RelayStats>,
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
            // connection before its continuations are read.
            OpCode::Binary | OpCode::Continuation => {
                if let Err(e) = tcp.write_all(&frame.payload).await {
                    break Err(e.into());
                }
                stats.add_to_server(frame.payload.len());
            }
            OpCode::Text => {
                let close = Frame::close(CLOSE_UNSUPPORTED_DATA, b"binary frames only");
                let _ = writer.lock().await.send(close).await;
                break Ok(());
            }
            OpCode::Close => {
                let code = frame.payload.get(..2).map(|c| u16::from_be_bytes([c[0], c[1]]));
                if code == Some(CLOSE_LOGOUT)
                    && let Some(sid) = joined.get()
                {
                    sessions.end(sid).await;
                }
                break Ok(());
            }
            OpCode::Ping | OpCode::Pong => {}
        }
    };
    let _ = tcp.shutdown().await;
    result
}

/// The side that copies PostgreSQL's bytes to the client, and puts the relay's own messages
/// between them.
struct Outbound<W> {
    id: u64,
    writer: Arc<Mutex<Writer<W>>>,
    sessions: Arc<Sessions>,
    joined: Arc<OnceLock<String>>,
    /// The login, until the server settles it. `None` for a cancel request from the start.
    pending: Option<Pending>,
    /// The session, once the login succeeded.
    membership: Option<Membership>,
    /// When the client is next due a fresh token.
    renew_at: Option<Instant>,
    /// Set when the token is due but the server is in the middle of a message.
    renew_due: bool,
    /// Where cancel requests learn which server holds this connection's backend.
    keys: Arc<BackendKeys>,
    /// The server this connection is relayed to.
    upstream: Target,
    /// This connection's backend in `keys`, once the server has sent `BackendKeyData`.
    registered: Option<Registered>,
    /// Whether a login the server lets in without a password may go on.
    allow_passwordless: bool,
    /// The server's bytes from its `AuthenticationOk` on, after a token login the relay answered
    /// itself. The server did ask for a credential then, so they are not checked again.
    preread: Option<Vec<u8>>,
}

/// How a chunk of PostgreSQL's bytes left the connection.
enum Next {
    Continue,
    SessionEnded,
}

impl<W: AsyncWrite + Unpin> Outbound<W> {
    /// Copies PostgreSQL's bytes to the client as binary frames until PostgreSQL hangs up, then
    /// sends the client a close frame; or until the session ends, then sends close code 4003.
    ///
    /// After a `StartupMessage` it also finds where each of the server's messages ends, logs the
    /// login once the server has settled it, and puts the session's token before the first
    /// `ReadyForQuery` and again whenever it is due.
    async fn run(mut self, mut tcp: ConnRead) -> Result<(), Error> {
        let mut buf = vec![0u8; READ_BUFFER];
        // A cancel request gets no answer, so there is nothing to split.
        let mut splitter = self.pending.is_some().then(|| Splitter::capturing(b'K'));
        // The server's first answer is held back until it says whether it wants a password.
        let mut held = None;
        if let Some(bytes) = self.preread.take() {
            held = Some(bytes).filter(|b| !b.is_empty());
        } else if self.pending.is_some() && (!self.allow_passwordless || self.through_agent()) {
            let (bytes, first) = read_first_authentication(&mut tcp).await?;
            match first {
                Some(FirstAuthentication::Passwordless) if !self.allow_passwordless => {
                    return self.refuse_passwordless().await;
                }
                Some(FirstAuthentication::Other(code)) if self.through_agent() => {
                    return self.refuse_method(code).await;
                }
                _ => {}
            }
            held = Some(bytes).filter(|b| !b.is_empty());
        }
        let mut ended = None;
        loop {
            let n = if let Some(bytes) = held.take() {
                buf[..bytes.len()].copy_from_slice(&bytes);
                bytes.len()
            } else {
                let session_ended = async {
                    match ended.as_mut() {
                        Some(rx) => {
                            let _ = tokio::sync::watch::Receiver::changed(rx).await;
                        }
                        None => std::future::pending().await,
                    }
                };
                let renew = async {
                    match self.renew_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    read = tcp.read(&mut buf) => read?,
                    () = session_ended => return self.end_of_session().await,
                    () = renew => {
                        self.renew_at = None;
                        self.renew_due = true;
                        // Between two of the server's messages already: no need to wait for the next.
                        if splitter.as_ref().is_some_and(Splitter::at_boundary) {
                            let shared = self.writer.clone();
                            let mut writer = shared.lock().await;
                            if let Next::SessionEnded = self.at_boundary(&mut writer, None).await? {
                                drop(writer);
                                return self.end_of_session().await;
                            }
                        }
                        continue;
                    }
                }
            };
            let shared = self.writer.clone();
            let mut writer = shared.lock().await;
            if n == 0 {
                writer.send(Frame::close(1000, b"")).await?;
                return Ok(());
            }
            if writer.closed {
                // The client is gone; PostgreSQL is only finishing what it was sent.
                continue;
            }
            let chunk = &buf[..n];
            let Some(splitter) = splitter.as_mut() else {
                writer.send(Frame::binary(Payload::Borrowed(chunk))).await?;
                continue;
            };
            // Each message start in the chunk is a place for one of the relay's own messages:
            // the bytes before it go out first.
            let mut sent = 0;
            let mut pos = 0;
            let mut start = splitter.at_boundary().then_some(0);
            loop {
                if let Some(p) = start.filter(|&p| p < n) {
                    if p > sent && self.wants_to_insert(chunk[p]) {
                        writer.send(Frame::binary(Payload::Borrowed(&chunk[sent..p]))).await?;
                        sent = p;
                    }
                    if let Next::SessionEnded = self.at_boundary(&mut writer, Some(chunk[p])).await? {
                        drop(writer);
                        return self.end_of_session().await;
                    }
                }
                match splitter.next(chunk, &mut pos)? {
                    Some(header) => {
                        if header.kind == b'K'
                            && self.registered.is_none()
                            && let Some(key) = BackendKey::parse(splitter.body())
                        {
                            self.registered = Some(self.keys.register(key, &self.upstream));
                        }
                        start = Some(pos);
                    }
                    None => break,
                }
            }
            if sent < n {
                writer.send(Frame::binary(Payload::Borrowed(&chunk[sent..]))).await?;
            }
            // A renewal that fell due in the middle of the message this chunk finished.
            if self.renew_due
                && splitter.at_boundary()
                && let Next::SessionEnded = self.at_boundary(&mut writer, None).await?
            {
                drop(writer);
                return self.end_of_session().await;
            }
            ended = ended.or_else(|| self.membership.as_ref().map(|m| m.ended.clone()));
        }
    }

    /// Whether the relay has a message to put before a server message of type `kind`.
    fn wants_to_insert(&self, kind: u8) -> bool {
        (self.pending.is_some() && login_outcome(kind) == Some(Login::Succeeded))
            || (self.renew_due && self.membership.is_some())
    }

    /// Does what is due where a server message of type `kind` is about to start, or where the
    /// server is idle (`None`): settles the login, and sends the client a token.
    async fn at_boundary(&mut self, writer: &mut Writer<W>, kind: Option<u8>) -> Result<Next, Error> {
        let id = self.id;
        if let Some(outcome) = kind.and_then(login_outcome)
            && let Some(Pending {
                startup,
                joining,
                opening,
            }) = self.pending.take()
        {
            let Startup { user, database } = startup;
            if outcome == Login::Failed {
                event!(
                    Info, "login_failed", { connection: id, role: user, database: database },
                    "connection {id} login as {user} to {database} failed"
                );
                return Ok(Next::Continue);
            }
            let with_access_token = opening.is_some();
            let joined = match opening {
                Some((sid, hash)) => self.sessions.open(&sid, &user, &database, hash).await,
                None => self.sessions.join(joining.as_deref(), &user, &database).await,
            };
            let (membership, token) = match joined {
                Ok(joined) => joined,
                Err(refusal) => {
                    event!(
                        Warn, "no_session",
                        { connection: id, role: user, database: database, reason: refusal.to_string() },
                        "connection {id} logged in as {user} to {database}, but has no session: {refusal}"
                    );
                    return Ok(Next::SessionEnded);
                }
            };
            let sid = membership.sid();
            if with_access_token {
                event!(
                    Info, "login", { connection: id, role: user, database: database, session: sid, access_token: true },
                    "connection {id} logged in as {user} to {database} with an access token, session {sid}"
                );
            } else {
                event!(
                    Info, "login", { connection: id, role: user, database: database, session: sid },
                    "connection {id} logged in as {user} to {database}, session {sid}"
                );
            }
            let _ = self.joined.set(membership.sid().to_string());
            self.membership = Some(membership);
            self.send_token(writer, &token).await?;
            return Ok(Next::Continue);
        }
        if self.renew_due
            && let Some(membership) = &self.membership
        {
            let Some(token) = membership.renew() else {
                return Ok(Next::SessionEnded);
            };
            self.send_token(writer, &token).await?;
        }
        Ok(Next::Continue)
    }

    async fn send_token(&mut self, writer: &mut Writer<W>, token: &str) -> Result<(), Error> {
        writer
            .send(Frame::binary(Payload::Owned(parameter_status(TOKEN_PARAMETER, token))))
            .await?;
        self.renew_due = false;
        self.renew_at = Some(Instant::now() + self.sessions.settings().token_renewal);
        Ok(())
    }

    /// Ends a login the server let in without asking for a password, as a failed one: the client
    /// gets `28000`, and the log says why.
    async fn refuse_passwordless(self) -> Result<(), Error> {
        let id = self.id;
        let (user, database) = match &self.pending {
            Some(Pending { startup, .. }) => (startup.user.clone(), startup.database.clone()),
            None => unreachable!("only a login is checked"),
        };
        let upstream = self.upstream.to_string();
        event!(
            Warn, "passwordless_refused", { connection: id, role: user, database: database, upstream: upstream },
            "connection {id} refused: {upstream} let {user} log in to {database} without a password \
             (allow_passwordless is off)"
        );
        let message = format!("login refused for role \"{user}\"");
        let mut writer = self.writer.lock().await;
        writer
            .send(Frame::binary(Payload::Owned(error_response("28000", &message))))
            .await?;
        writer.send(Frame::close(1000, b"")).await?;
        Ok(())
    }

    /// Whether this connection reaches its server through an agent's tunnel.
    fn through_agent(&self) -> bool {
        matches!(self.upstream, Target::Agent(_))
    }

    /// Refuses a login whose server, reached through an agent, asked for a credential other than
    /// SASL: a cleartext or MD5 password would show the password, or a hash that logs in as well
    /// as the password does, to the agent, and the agent is not trusted with either. The browser
    /// never sees the request.
    async fn refuse_method(self, code: u32) -> Result<(), Error> {
        let id = self.id;
        let (user, database) = match &self.pending {
            Some(Pending { startup, .. }) => (startup.user.clone(), startup.database.clone()),
            None => unreachable!("only a login is checked"),
        };
        let upstream = self.upstream.to_string();
        let method = match code {
            3 => "a cleartext password".to_string(),
            5 => "an MD5 password".to_string(),
            7 => "GSSAPI".to_string(),
            9 => "SSPI".to_string(),
            other => format!("authentication method {other}"),
        };
        event!(
            Warn, "method_refused", { connection: id, role: user, database: database, upstream: upstream, code: code },
            "connection {id} refused: {upstream} asked {user}'s login to {database} for {method}, and through an \
             agent only SCRAM or a token login is relayed"
        );
        let message = format!("login refused for role \"{user}\"");
        let mut writer = self.writer.lock().await;
        writer
            .send(Frame::binary(Payload::Owned(error_response("28000", &message))))
            .await?;
        writer.send(Frame::close(1000, b"")).await?;
        Ok(())
    }

    async fn end_of_session(self) -> Result<(), Error> {
        let id = self.id;
        event!(
            Info, "session_ended", { connection: id },
            "connection {id} closed by the end of its session"
        );
        let close = Frame::close(CLOSE_SESSION_ENDED, b"session ended");
        self.writer.lock().await.send(close).await?;
        Ok(())
    }
}

/// Reads the server's bytes until its first authentication message, or its first error, has
/// arrived far enough to tell whether it wants a password. Returns the bytes, to be relayed as if
/// just read, and what they say: `None` when the server hung up first.
async fn read_first_authentication(tcp: &mut ConnRead) -> Result<(Vec<u8>, Option<FirstAuthentication>), Error> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        if let Some(first) = first_authentication(&bytes)? {
            return Ok((bytes, Some(first)));
        }
        if bytes.len() + buf.len() > READ_BUFFER {
            return Err("the server's answer to the login is too long to be its first messages".into());
        }
        let n = tcp.read(&mut buf).await?;
        if n == 0 {
            return Ok((bytes, None));
        }
        bytes.extend_from_slice(&buf[..n]);
    }
}

/// A fatal `ErrorResponse` with SQLSTATE `code`, as PostgreSQL sends when it refuses a login.
pub fn error_response(code: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', message)] {
        body.push(field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = Vec::with_capacity(5 + body.len());
    msg.push(b'E');
    msg.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
    msg.extend(body);
    msg
}

/// A `ParameterStatus` message.
fn parameter_status(name: &str, value: &str) -> Vec<u8> {
    let len = 4 + name.len() + 1 + value.len() + 1;
    let mut msg = Vec::with_capacity(1 + len);
    msg.push(b'S');
    msg.extend_from_slice(&(len as u32).to_be_bytes());
    msg.extend_from_slice(name.as_bytes());
    msg.push(0);
    msg.extend_from_slice(value.as_bytes());
    msg.push(0);
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn probes_an_accepted_socket_after_a_minute_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        keep_alive(&stream);
        let socket = socket2::SockRef::from(&stream);
        assert!(socket.keepalive().unwrap());
        // socket2 has no getter for the idle time or the interval on Windows, which can set
        // them but not read them back.
        #[cfg(not(windows))]
        {
            assert_eq!(socket.tcp_keepalive_time().unwrap(), Duration::from_secs(60));
            assert_eq!(socket.tcp_keepalive_interval().unwrap(), Duration::from_secs(10));
        }
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), 3);
    }
}
