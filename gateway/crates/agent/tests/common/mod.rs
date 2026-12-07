//! What the agent's tests share: a proxy started in the test's own process, a WebSocket client of
//! its relay, the settings of an agent pointed at it, and the PostgreSQL that `PGGATEWAY_TEST_PG`
//! names as `host:port` (the `postgres` role must get in without a password). The tests that need
//! the server pass without doing anything when the variable is not set, and say so.
//! `PGGATEWAY_TEST_SOCKET`, the server's socket directory, is where a test that logs in as a role
//! of its own connects, when `pg_hba.conf` lets such a role in over the socket only.

// Each test file uses its own part of this module.
#![allow(dead_code)]

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{Frame, OpCode, Payload, WebSocket, handshake};
use http_body_util::Empty;
use hyper::Request;
use hyper::header::{CONNECTION, HOST, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use postgrejs_agent::config::{Backend, Gateway, Key, Settings};
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::log::{Format, Level};
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::tunnel::{TunnelSettings, serve_agents};
use postgrejs_gateway_core::{Config, Live, Origins, Upstreams, serve_with};
use postgrejs_gateway_protocol::keys::{Grant, Keys, file_line, generate};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::rustls::ServerConfig;

pub const WAIT: Duration = Duration::from_secs(10);

pub type Client = WebSocket<TokioIo<Upgraded>>;

/// `host:port` of the test server, or `None` after saying the test is skipped.
pub fn test_pg() -> Option<String> {
    match std::env::var("PGGATEWAY_TEST_PG") {
        Ok(server) => Some(server),
        Err(_) => {
            eprintln!("skipped: PGGATEWAY_TEST_PG is not set");
            None
        }
    }
}

/// The monitor URL for the test server.
pub fn monitor_url(server: &str) -> String {
    format!("postgres://postgres@{server}/postgres")
}

/// A proxy in this process: its relay, its agents' listener, its agents, and a key that admits
/// every database.
pub struct Proxy {
    pub relay: SocketAddr,
    pub tunnel: SocketAddr,
    pub agents: Arc<Agents>,
    pub key: String,
    /// How often the agents are asked which roles can no longer log in.
    pub role_checks: watch::Sender<Duration>,
}

impl Proxy {
    /// A proxy with no upstream, pinging its agents every `heartbeat`. It lets in a login the
    /// server does not ask a password of, as the test server does not.
    pub async fn start(heartbeat: Duration, tls: Option<Arc<ServerConfig>>) -> Self {
        Self::start_with(heartbeat, tls, true).await
    }

    /// [`Self::start`], refusing a login the server lets in without a password unless
    /// `allow_passwordless`.
    pub async fn start_with(heartbeat: Duration, tls: Option<Arc<ServerConfig>>, allow_passwordless: bool) -> Self {
        let key = generate();
        let sessions = Sessions::new(Default::default());
        let (role_checks, watched) = watch::channel(Duration::from_secs(60));
        let agents = Agents::new(Keys::parse(&file_line(&key, &["*"])).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tunnel = listener.local_addr().unwrap();
        tokio::spawn(serve_agents(
            listener,
            Live::with(Origins::any(), tls),
            agents.clone(),
            sessions.clone(),
            watched,
            TunnelSettings {
                heartbeat,
                timeout: heartbeat * 3,
                ..TunnelSettings::default()
            },
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = listener.local_addr().unwrap();
        tokio::spawn(serve_with(
            listener,
            Config {
                upstreams: Upstreams::new(),
                agents: agents.clone(),
                origins: Origins::any(),
                tls: None,
                sessions: Default::default(),
                allow_passwordless,
                access_tokens: None,
                oidc: None,
                handshake_timeout: postgrejs_gateway_core::HANDSHAKE_TIMEOUT,
            },
            sessions,
        ));
        Proxy {
            relay,
            tunnel,
            agents,
            key,
            role_checks,
        }
    }

    /// The agents' listener as a gateway URL.
    pub fn gateway(&self, tls: bool) -> Gateway {
        Gateway {
            url: format!("{}://{}", if tls { "wss" } else { "ws" }, self.tunnel),
            tls,
            host: self.tunnel.ip().to_string(),
            port: self.tunnel.port(),
            name: self.tunnel.ip().to_string(),
            path: "/".to_string(),
        }
    }

    /// Settings for an agent of this proxy.
    pub fn settings(&self, backend: Backend, databases: Grant, monitor_url: String) -> Settings {
        Settings {
            gateway: self.gateway(false),
            key: Key(self.key.clone()),
            key_file: None,
            ca_file: None,
            certificate_check_interval: postgrejs_agent::config::DEFAULT_CERTIFICATE_CHECK,
            backend,
            token_backend: None,
            validator: None,
            databases,
            monitor_url,
            monitor_ca_file: None,
            log_format: Format::Text,
            log_level: Level::Info,
            metrics_listen: None,
        }
    }

    /// Waits until the agents registered here are `n` and returns their ids.
    pub async fn wait_for_agents(&self, n: usize) -> Vec<u64> {
        timeout(WAIT, async {
            loop {
                let links = self.agents.links();
                if links.len() == n {
                    return links.iter().map(|l| l.id).collect();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the agents did not reach the number expected")
    }

    /// A WebSocket client of the relay.
    pub async fn connect(&self) -> Client {
        self.connect_with(None).await
    }

    /// A WebSocket client of the relay that presents `token`, when there is one.
    pub async fn connect_with(&self, token: Option<&str>) -> Client {
        let mut protocols = postgrejs_gateway_core::SUBPROTOCOL.to_string();
        if let Some(token) = token {
            protocols.push_str(&format!(
                ", {}{token}",
                postgrejs_gateway_core::TOKEN_SUBPROTOCOL_PREFIX
            ));
        }
        let stream = TcpStream::connect(self.relay).await.unwrap();
        let req = Request::builder()
            .method("GET")
            .uri(format!("http://{}/", self.relay))
            .header(HOST, self.relay.to_string())
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "upgrade")
            .header("Sec-WebSocket-Key", handshake::generate_key())
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Protocol", protocols)
            .body(Empty::<Bytes>::new())
            .unwrap();
        handshake::client(&SpawnExecutor, req, stream).await.unwrap().0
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

/// Sends `bytes` as one binary frame.
pub async fn send(client: &mut Client, bytes: &[u8]) {
    client
        .write_frame(Frame::binary(Payload::Borrowed(bytes)))
        .await
        .unwrap();
}

/// The payload of the next binary frame.
pub async fn receive(client: &mut Client) -> Vec<u8> {
    loop {
        let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
        match frame.opcode {
            OpCode::Binary => return frame.payload.to_vec(),
            OpCode::Close => panic!("closed: {:?}", String::from_utf8_lossy(&frame.payload)),
            _ => {}
        }
    }
}

/// A `StartupMessage` for protocol 3.0.
pub fn startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    for (name, value) in [("user", user), ("database", database)] {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    msg.extend(body);
    msg
}

/// A message of `kind` with `body`, as PostgreSQL sends it.
pub fn server_message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = vec![kind];
    msg.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    msg.extend_from_slice(body);
    msg
}
