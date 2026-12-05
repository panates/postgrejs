//! The agent at work: it keeps a tunnel to the proxy open, opens a connection to the local server
//! for each stream the proxy sends, and dials again, with a growing wait, whenever the tunnel ends.

#[cfg(not(unix))]
use std::io;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use postgrejs_gateway_core::error_response;
use postgrejs_gateway_core::event;
use postgrejs_gateway_core::tunnel::send;
use postgrejs_gateway_protocol::control::Message;
use postgrejs_gateway_protocol::keys::Grant;
use postgrejs_gateway_protocol::version::{NEWEST, OLDEST};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;
use tokio_rustls::rustls::ClientConfig;
use tokio_yamux::StreamHandle;

use crate::config::{Backend, Gateway, Settings};
use crate::dial::{DialError, Tunnel, client_config, dial};
use crate::discover::discover;

/// The agent's timings.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// How often the agent pings the proxy.
    pub heartbeat: Duration,
    /// How long the proxy may stay silent before the agent gives the tunnel up.
    pub timeout: Duration,
    /// The first wait before dialling again.
    pub backoff_min: Duration,
    /// The longest wait before dialling again.
    pub backoff_max: Duration,
}

impl Default for Options {
    /// The design's: a ping every 15 seconds, 45 seconds of silence, and waits from one second
    /// to one minute.
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(15),
            timeout: Duration::from_secs(45),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
        }
    }
}

/// What the agent needs to keep a tunnel open.
pub struct Agent {
    /// The name the agent gives in its `hello`.
    pub name: String,
    pub gateway: Gateway,
    pub backend: Backend,
    pub databases: Grant,
    pub monitor_url: String,
    pub options: Options,
    tls: Option<Arc<ClientConfig>>,
    key: RwLock<String>,
}

impl Agent {
    /// An agent with `settings`, calling itself `name`.
    ///
    /// # Errors
    ///
    /// When `wss://` needs certificates that cannot be read.
    pub fn new(settings: &Settings, name: String, options: Options) -> Result<Arc<Self>, String> {
        let tls = match settings.gateway.tls {
            true => Some(client_config(settings.ca_file.as_deref())?),
            false => None,
        };
        Ok(Arc::new(Self {
            name,
            gateway: settings.gateway.clone(),
            backend: settings.backend.clone(),
            databases: settings.databases.clone(),
            monitor_url: settings.monitor_url.clone(),
            options,
            tls,
            key: RwLock::new(settings.key.0.clone()),
        }))
    }

    /// Dials with `key` from the next tunnel on. The open one keeps the key it was opened with.
    pub fn set_key(&self, key: String) {
        *self.key.write().expect("not poisoned") = key;
    }

    fn key(&self) -> String {
        self.key.read().expect("not poisoned").clone()
    }
}

/// Keeps a tunnel open for as long as the agent runs. Never returns.
pub async fn run(agent: Arc<Agent>) {
    let options = agent.options;
    let mut wait = options.backoff_min;
    loop {
        match once(&agent).await {
            Ok(reason) => {
                event!(
                    Warn, "tunnel_ended", { gateway: agent.gateway.url.clone(), reason: reason.clone() },
                    "the tunnel to {} ended: {reason}", agent.gateway.url
                );
                // It was up, so the proxy was there: the next try is as soon as the first.
                wait = options.backoff_min;
            }
            Err(e) => event!(
                Error, "dial_failed", { gateway: agent.gateway.url.clone(), error: e.clone() },
                "cannot open a tunnel to {}: {e}", agent.gateway.url
            ),
        }
        let pause = jitter(wait);
        event!(Debug, "dial_wait", { seconds: pause.as_secs_f64() }, "dialling again in {pause:?}");
        tokio::time::sleep(pause).await;
        wait = (wait * 2).min(options.backoff_max);
    }
}

/// Finds the databases, opens one tunnel, and keeps it until it ends. Returns why it ended, or
/// why it could not be opened as the error.
async fn once(agent: &Agent) -> Result<String, String> {
    let found = discover(&agent.monitor_url, &agent.databases).await?;
    if !found.missing.is_empty() {
        event!(
            Warn, "databases_missing", { databases: found.missing.clone() },
            "the server has no database {} that allows connections; it is not registered",
            found.missing.join(", ")
        );
    }
    let names: Vec<String> = found.databases.iter().map(|d| d.name.clone()).collect();
    let hello = Message::Hello {
        v: NEWEST,
        min_v: (OLDEST != NEWEST).then_some(OLDEST),
        agent: agent.name.clone(),
        databases: found.databases,
    };
    let tunnel = dial(&agent.gateway, agent.tls.as_ref(), &agent.key(), &hello)
        .await
        .map_err(|e| match e {
            DialError::Refused(why) => format!("the proxy refused this agent: {why}"),
            DialError::Failed(why) => why,
        })?;
    event!(
        Info, "registered", { gateway: agent.gateway.url.clone(), databases: names.clone(), version: tunnel.version },
        "registered with {}: {}", agent.gateway.url,
        if names.is_empty() { "no database".to_string() } else { names.join(", ") }
    );
    Ok(keep(agent, tunnel).await)
}

/// Answers the proxy's control messages, pings it, and relays every stream it opens, until the
/// tunnel ends. Returns why it ended.
async fn keep(agent: &Agent, mut tunnel: Tunnel) -> String {
    let options = agent.options;
    let mut heartbeat = tokio::time::interval(options.heartbeat);
    heartbeat.tick().await;
    let mut heard = Instant::now();
    let mut ping = 0u64;
    let mut buf = [0u8; 4096];
    loop {
        loop {
            let message = match tunnel.decoder.next_message() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(e) => return e.to_string(),
            };
            match message {
                Message::Ping { id } => {
                    if let Err(e) = send(&mut tunnel.control, &Message::Pong { id }).await {
                        return e.to_string();
                    }
                }
                Message::Refused { reason } => return format!("the proxy closed it: {reason}"),
                // The list of proxies and goaway come with several proxies (phase 4, step 4), and
                // the role checks with step 5.
                _ => {}
            }
        }
        tokio::select! {
            read = tunnel.control.read(&mut buf) => match read {
                Ok(0) => return "the proxy closed the control stream".to_string(),
                Ok(n) => {
                    tunnel.decoder.extend(&buf[..n]);
                    heard = Instant::now();
                }
                Err(e) => return e.to_string(),
            },
            stream = tunnel.incoming.recv() => match stream {
                Some(stream) => {
                    tokio::spawn(relay(stream, agent.backend.clone()));
                }
                None => return "the tunnel closed".to_string(),
            },
            _ = heartbeat.tick() => {
                if heard.elapsed() > options.timeout {
                    return format!("the proxy was silent for {:?}", options.timeout);
                }
                ping += 1;
                if let Err(e) = send(&mut tunnel.control, &Message::Ping { id: ping }).await {
                    return e.to_string();
                }
            }
        }
    }
}

/// Connects one stream from the proxy to the local server and copies bytes both ways until
/// either side closes. When the server cannot be reached the client gets the `ErrorResponse`
/// PostgreSQL itself sends when it cannot accept a connection.
async fn relay(mut stream: StreamHandle, backend: Backend) {
    let result = match &backend {
        Backend::Address(address) => match tokio::net::TcpStream::connect(address).await {
            Ok(server) => {
                let _ = server.set_nodelay(true);
                copy(&mut stream, server).await;
                Ok(())
            }
            Err(e) => Err(e),
        },
        #[cfg(unix)]
        Backend::Socket(path) => {
            let path = if path.is_dir() {
                path.join(".s.PGSQL.5432")
            } else {
                path.clone()
            };
            match tokio::net::UnixStream::connect(&path).await {
                Ok(server) => {
                    copy(&mut stream, server).await;
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        #[cfg(not(unix))]
        Backend::Socket(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Unix sockets need a Unix system",
        )),
    };
    if let Err(e) = result {
        event!(
            Error, "backend_unreachable", { backend: backend.to_string(), error: e.to_string() },
            "cannot connect to the server at {backend}: {e}"
        );
        let message = format!("the agent cannot reach the server: {e}");
        let _ = stream.write_all(&error_response("08006", &message)).await;
        let _ = stream.shutdown().await;
    }
}

async fn copy<S>(stream: &mut StreamHandle, mut server: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Either side closing ends the copy; the error only says which.
    let _ = tokio::io::copy_bidirectional(stream, &mut server).await;
}

/// A wait between half of `wait` and all of it, so that agents a restarted proxy dropped at the
/// same moment do not all dial again at the same moment.
fn jitter(wait: Duration) -> Duration {
    let mut bytes = [0u8; 4];
    let fraction = match SystemRandom::new().fill(&mut bytes) {
        Ok(()) => f64::from(u32::from_be_bytes(bytes)) / f64::from(u32::MAX),
        Err(_) => 1.0,
    };
    wait.mul_f64(0.5 + fraction / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_between_half_and_all() {
        let wait = Duration::from_secs(8);
        for _ in 0..100 {
            let pause = jitter(wait);
            assert!(pause >= wait / 2 && pause <= wait, "{pause:?}");
        }
    }
}
