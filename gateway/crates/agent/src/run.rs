//! The agent at work: it keeps a tunnel open to every proxy, opens a connection to the local
//! server for each stream a proxy sends, and dials again, with a growing wait, whenever a tunnel
//! ends. On each tunnel it reads the server's databases again every [`Options::recheck`] and sends
//! an `update` when they changed, which is how a failover reaches the proxies, and answers a
//! proxy's `check_roles` from `pg_roles`. With a route for token logins it also takes the ticket
//! out of each login that carries one, sends that login through the route, and answers the
//! validator module about the ticket.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use postgrejs_gateway_core::error_response;
use postgrejs_gateway_core::event;
use postgrejs_gateway_core::files::Watched;
use postgrejs_gateway_core::log::{self, Level};
use postgrejs_gateway_core::tunnel::send;
use postgrejs_gateway_core::wire::{first_message_len, take_ticket};
use postgrejs_gateway_protocol::control::{Database, Message, ServerRole};
use postgrejs_gateway_protocol::keys::Grant;
use postgrejs_gateway_protocol::version::{NEWEST, OLDEST};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OnceCell, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::rustls::ClientConfig;
use tokio_yamux::StreamHandle;

use crate::config::{Backend, Gateway, Settings};
use crate::dial::{DialError, Tunnel, client_config, dial};
use crate::discover::{Found, discover, forbidden_role, lets_in_without_a_password, locked_roles, offers_oauth};
use crate::metrics::{AgentStats, Dialling};
use crate::token::{TicketStore, Tickets};
use postgrejs_gateway_core::pg_tls::PgTls;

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
    /// How often the agent reads the server's databases again.
    pub recheck: Duration,
}

impl Default for Options {
    /// The design's: a ping every 15 seconds, 45 seconds of silence, waits from one second to
    /// one minute, and the databases read again every minute.
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(15),
            timeout: Duration::from_secs(45),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            recheck: Duration::from_secs(60),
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
    /// The TLS for the monitor URL's connections.
    pub monitor_tls: PgTls,
    pub options: Options,
    /// The route for token logins, when the agent takes them.
    pub token_backend: Option<Backend>,
    /// The tickets of token logins on their way to the server.
    pub tickets: Arc<dyn TicketStore>,
    /// What the agent counts, for its metrics.
    pub stats: Arc<AgentStats>,
    tunnel_tls: RwLock<TunnelTls>,
    key: RwLock<String>,
    /// Whether the token route asks for an `OAUTHBEARER` token, once a check could tell.
    token_route: OnceCell<bool>,
    /// The validator's socket, bound by [`Agent::new`] and served by [`run`].
    #[cfg(unix)]
    validator: std::sync::Mutex<Option<crate::token::ValidatorSocket>>,
}

impl Agent {
    /// An agent with `settings`, calling itself `name`.
    ///
    /// # Errors
    ///
    /// When `wss://` or the monitor URL needs certificates that cannot be read, or the
    /// validator's socket cannot be made.
    pub fn new(settings: &Settings, name: String, options: Options) -> Result<Arc<Self>, String> {
        Self::with_tickets(settings, name, options, Arc::new(Tickets::new()))
    }

    /// [`Agent::new`], keeping the tickets of token logins in `tickets`.
    ///
    /// # Errors
    ///
    /// As [`Agent::new`].
    pub fn with_tickets(
        settings: &Settings,
        name: String,
        options: Options,
        tickets: Arc<dyn TicketStore>,
    ) -> Result<Arc<Self>, String> {
        let tunnel_tls = TunnelTls {
            config: match settings.gateway.tls {
                true => Some(client_config(settings.ca_file.as_deref())?),
                false => None,
            },
            watched: watch(settings.ca_file.as_ref()),
            ca_file: settings.ca_file.clone(),
            check_every: settings.certificate_check_interval,
        };
        let monitor: tokio_postgres::Config = settings.monitor_url.parse().map_err(|e| format!("monitor URL: {e}"))?;
        let monitor_tls = PgTls::new(&monitor, settings.monitor_ca_file.as_deref())?;
        #[cfg(unix)]
        let validator = settings.validator.as_ref().map(crate::token::bind).transpose()?;
        Ok(Arc::new(Self {
            name,
            gateway: settings.gateway.clone(),
            backend: settings.backend.clone(),
            databases: settings.databases.clone(),
            monitor_url: settings.monitor_url.clone(),
            monitor_tls,
            options,
            token_backend: settings.token_backend.clone(),
            tickets,
            stats: Arc::default(),
            tunnel_tls: RwLock::new(tunnel_tls),
            key: RwLock::new(settings.key.0.clone()),
            token_route: OnceCell::new(),
            #[cfg(unix)]
            validator: std::sync::Mutex::new(validator),
        }))
    }

    /// Whether to offer the proxies token logins: there is a token route, and the server asks
    /// for an `OAUTHBEARER` token on it. The first check that gets an answer settles it for as
    /// long as the agent runs; one that cannot reach the server is tried again at the next dial.
    pub async fn token_logins(&self) -> bool {
        let Some(route) = &self.token_backend else {
            return false;
        };
        let checked = self
            .token_route
            .get_or_try_init(|| async {
                let offered = offers_oauth(route, &self.monitor_url).await?;
                if offered {
                    event!(Info, "token_logins", { backend: route.to_string() }, "token logins go through {route}");
                } else {
                    event!(
                        Warn, "token_route_without_oauth", { backend: route.to_string() },
                        "the server at {route} does not ask for an OAuth token, so this agent takes no \
                         token logins: give that route an oauth line in pg_hba.conf"
                    );
                }
                Ok::<_, String>(offered)
            })
            .await;
        match checked {
            Ok(offered) => *offered,
            Err(e) => {
                event!(
                    Warn, "token_route_check_failed", { backend: route.to_string(), error: e.clone() },
                    "cannot check the token route {route}; no token logins until it answers: {e}"
                );
                false
            }
        }
    }

    /// Dials with `key` from the next tunnel on. The open one keeps the key it was opened with.
    pub fn set_key(&self, key: String) {
        *self.key.write().expect("not poisoned") = key;
    }

    /// Reads the CA file again when it holds something else than when last read, so that the next
    /// tunnel checks the proxy's certificate against what it holds now. Returns whether it did.
    /// A file that no longer reads is reported, and the certificates read before stay.
    pub fn check_certificates(&self) -> bool {
        let mut tls = self.tunnel_tls.write().expect("not poisoned");
        tls.config.is_some() && tls.watched.changed() && tls.renew()
    }

    /// Applies `next`, the settings read again on a reload, to the running agent: the registration
    /// key and the CA file from the next tunnel on, and the log level and how often the CA file
    /// is checked at once. Every other change is logged as
    /// needing a restart and left out. `current` is what applies from now on. What triggers a
    /// reload is the caller's: `SIGHUP` for the binary, PostgreSQL's reload for the extension.
    pub fn reload(&self, current: &mut Settings, next: &Settings) {
        for name in next.needs_restart(current) {
            event!(
                Warn, "restart_needed", { setting: name },
                "reload: {name} changed; restart the agent to apply it"
            );
        }
        if next.key != current.key {
            self.set_key(next.key.0.clone());
            current.key = next.key.clone();
            event!(
                Info,
                "key_changed",
                {},
                "reload: the next tunnel uses the new registration key"
            );
        }
        {
            let mut tls = self.tunnel_tls.write().expect("not poisoned");
            tls.check_every = next.certificate_check_interval;
            current.certificate_check_interval = next.certificate_check_interval;
            if next.ca_file != current.ca_file && tls.config.is_some() {
                let before = std::mem::replace(&mut tls.ca_file, next.ca_file.clone());
                if tls.renew() {
                    tls.watched = watch(next.ca_file.as_ref());
                    current.ca_file = next.ca_file.clone();
                } else {
                    tls.ca_file = before;
                }
            }
        }
        if next.log_level != current.log_level {
            log::set_level(next.log_level);
            current.log_level = next.log_level;
        }
        let level: Level = current.log_level;
        event!(Info, "reloaded", { log_level: level.as_str() }, "reloaded the configuration");
    }

    fn key(&self) -> String {
        self.key.read().expect("not poisoned").clone()
    }

    /// The TLS the next tunnel dials with.
    fn tunnel_tls(&self) -> Option<Arc<ClientConfig>> {
        self.tunnel_tls.read().expect("not poisoned").config.clone()
    }
}

/// The TLS of the tunnels, and the CA file it checks the proxy's certificate against.
struct TunnelTls {
    /// `None` for `ws://`.
    config: Option<Arc<ClientConfig>>,
    ca_file: Option<PathBuf>,
    watched: Watched,
    check_every: Duration,
}

impl TunnelTls {
    /// Reads `ca_file` again, or the system's certificates without one.
    fn renew(&mut self) -> bool {
        let from = self
            .ca_file
            .as_ref()
            .map_or_else(|| "the system's certificates".to_string(), |p| p.display().to_string());
        match client_config(self.ca_file.as_deref()) {
            Ok(config) => {
                self.config = Some(config);
                event!(
                    Info, "ca_renewed", { ca_file: from.clone() },
                    "the next tunnel checks the proxy's certificate against {from}"
                );
                true
            }
            Err(e) => {
                event!(
                    Error, "ca_failed", { ca_file: from.clone(), error: e.clone() },
                    "{e}; the next tunnel checks the proxy's certificate against what was read before"
                );
                false
            }
        }
    }
}

/// Watches the CA file, when there is one.
fn watch(ca_file: Option<&PathBuf>) -> Watched {
    match ca_file {
        Some(path) => Watched::new(&[path]),
        None => Watched::default(),
    }
}

/// Reads the CA file every [`Settings::certificate_check_interval`] for as long as the agent runs.
async fn watch_certificates(agent: Arc<Agent>) {
    loop {
        let every = agent.tunnel_tls.read().expect("not poisoned").check_every;
        tokio::time::sleep(every).await;
        agent.check_certificates();
    }
}

/// Which tunnel a dialler keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Role {
    /// The one to the name in the settings, which may reach any of the proxies behind it.
    Seed,
    /// The one to the proxy that advertises this address, dialled directly.
    Direct(String),
}

/// What a task a tunnel started on the side has found.
enum Done {
    /// The server's databases, read again.
    Found(Result<Found, String>),
    /// The roles, among those a proxy asked about, that can no longer log in.
    Locked(Result<Vec<String>, String>),
}

/// What a dialler tells the agent about its tunnel.
#[derive(Debug)]
enum News {
    /// The tunnel was opened to the proxy at `address`, which listed `proxies`.
    Welcomed {
        role: Role,
        address: Option<String>,
        proxies: Vec<String>,
    },
    /// A proxy sent a new list.
    Proxies(Vec<String>),
    /// The seed tunnel ended.
    SeedLost,
}

/// Keeps a tunnel open to every proxy for as long as the agent runs. Never returns.
///
/// The first tunnel goes to the name in the settings. When the proxy there lists other proxies,
/// the agent dials each of those directly, all but the one the first tunnel already reached, and
/// stops dialling one once it is off the list.
pub async fn run(agent: Arc<Agent>) {
    tokio::spawn(warn_if_passwordless(agent.clone()));
    tokio::spawn(watch_certificates(agent.clone()));
    #[cfg(unix)]
    if let Some(socket) = agent.validator.lock().expect("not poisoned").take() {
        tokio::spawn(socket.serve(agent.tickets.clone()));
    }
    let (news, mut heard) = mpsc::unbounded_channel();
    let seed = tokio::spawn(keep_dialling(
        agent.clone(),
        agent.gateway.clone(),
        Role::Seed,
        news.clone(),
    ));
    let mut list: Vec<String> = Vec::new();
    let mut seed_address: Option<String> = None;
    let mut direct: HashMap<String, JoinHandle<()>> = HashMap::new();
    while let Some(item) = heard.recv().await {
        match item {
            News::Welcomed { role, address, proxies } => {
                list = proxies;
                if role == Role::Seed {
                    seed_address = address;
                }
            }
            News::Proxies(proxies) => list = proxies,
            News::SeedLost => seed_address = None,
        }
        direct.retain(|address, dialler| {
            let wanted = list.contains(address) && seed_address.as_ref() != Some(address);
            if !wanted {
                dialler.abort();
            }
            wanted
        });
        for address in &list {
            if seed_address.as_ref() == Some(address) || direct.contains_key(address) {
                continue;
            }
            match agent.gateway.direct(address) {
                Ok(gateway) => {
                    let dialler = keep_dialling(agent.clone(), gateway, Role::Direct(address.clone()), news.clone());
                    direct.insert(address.clone(), tokio::spawn(dialler));
                }
                Err(e) => event!(
                    Warn, "bad_proxy_address", { address: address.clone(), error: e.clone() },
                    "a proxy advertises {address}, which this agent cannot dial: {e}"
                ),
            }
        }
    }
    // The seed dialler holds a sender and never ends, so the loop does not either.
    let _ = seed.await;
}

/// Keeps one tunnel open to `gateway`, dialling again with a growing wait whenever it ends,
/// until the task is aborted.
async fn keep_dialling(agent: Arc<Agent>, gateway: Gateway, role: Role, news: mpsc::UnboundedSender<News>) {
    let options = agent.options;
    let mut wait = options.backoff_min;
    // Dropped when the task is aborted, as a proxy leaves the list: its series goes with it.
    let dialling = agent.stats.dialling(&gateway.url);
    loop {
        let ended = once(&agent, &gateway, &role, &news, &dialling).await;
        dialling.set_up(false);
        match ended {
            Ok(reason) => {
                event!(
                    Warn, "tunnel_ended", { gateway: gateway.url.clone(), reason: reason.clone() },
                    "the tunnel to {} ended: {reason}", gateway.url
                );
                // It was up, so the proxy was there: the next try is as soon as the first.
                wait = options.backoff_min;
            }
            Err(e) => event!(
                Error, "dial_failed", { gateway: gateway.url.clone(), error: e.clone() },
                "cannot open a tunnel to {}: {e}", gateway.url
            ),
        }
        if role == Role::Seed {
            let _ = news.send(News::SeedLost);
        }
        let pause = jitter(wait);
        event!(Debug, "dial_wait", { gateway: gateway.url.clone(), seconds: pause.as_secs_f64() }, "dialling {} again in {pause:?}", gateway.url);
        tokio::time::sleep(pause).await;
        wait = (wait * 2).min(options.backoff_max);
    }
}

/// Finds the databases, opens one tunnel, and keeps it until it ends. Returns why it ended, or
/// why it could not be opened as the error.
async fn once(
    agent: &Agent,
    gateway: &Gateway,
    role: &Role,
    news: &mpsc::UnboundedSender<News>,
    dialling: &Dialling,
) -> Result<String, String> {
    let found = discover(&agent.monitor_url, &agent.monitor_tls, &agent.databases).await?;
    if !found.missing.is_empty() {
        event!(
            Warn, "databases_missing", { databases: found.missing.clone() },
            "the server has no database {} that allows connections; it is not registered",
            found.missing.join(", ")
        );
    }
    let names: Vec<String> = found.databases.iter().map(|d| d.name.clone()).collect();
    let registered = found.databases.clone();
    let token_logins = agent.token_logins().await;
    let hello = Message::Hello {
        v: NEWEST,
        min_v: (OLDEST != NEWEST).then_some(OLDEST),
        agent: agent.name.clone(),
        databases: found.databases,
        token_logins,
        // This build checks every login a proxy marks as one with an access token.
        access_logins: token_logins,
    };
    let tunnel = dial(gateway, agent.tunnel_tls().as_ref(), &agent.key(), &hello)
        .await
        .map_err(|e| match e {
            DialError::Refused(why) => format!("the proxy refused this agent: {why}"),
            DialError::Failed(why) => why,
        })?;
    event!(
        Info, "registered", { gateway: gateway.url.clone(), databases: names.clone(), version: tunnel.version },
        "registered with {}: {}", gateway.url,
        if names.is_empty() { "no database".to_string() } else { names.join(", ") }
    );
    dialling.set_up(true);
    let _ = news.send(News::Welcomed {
        role: role.clone(),
        address: tunnel.address.clone(),
        proxies: tunnel.proxies.clone(),
    });
    Ok(keep(agent, gateway, tunnel, registered, news).await)
}

/// Answers the proxy's control messages, pings it, and relays every stream it opens, until the
/// tunnel ends. Returns why it ended.
async fn keep(
    agent: &Agent,
    gateway: &Gateway,
    mut tunnel: Tunnel,
    mut registered: Vec<Database>,
    news: &mpsc::UnboundedSender<News>,
) -> String {
    let options = agent.options;
    let mut heartbeat = tokio::time::interval(options.heartbeat);
    heartbeat.tick().await;
    let mut recheck = tokio::time::interval(options.recheck);
    recheck.tick().await;
    // One reading at a time: a server slow to answer does not pile them up.
    let mut rechecking = false;
    let (finished, mut done) = mpsc::unbounded_channel();
    let mut heard = Instant::now();
    let mut ping = 0u64;
    let mut leaving = false;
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
                Message::Proxies { proxies } => {
                    let _ = news.send(News::Proxies(proxies));
                }
                // The streams open now are left to finish; the proxy opens no more, and closes
                // the tunnel as it stops.
                Message::Goaway => {
                    leaving = true;
                    event!(
                        Info, "goaway", { gateway: gateway.url.clone() },
                        "the proxy at {} is shutting down", gateway.url
                    );
                }
                Message::CheckRoles { roles } => {
                    let (url, tls) = (agent.monitor_url.clone(), agent.monitor_tls.clone());
                    let finished = finished.clone();
                    tokio::spawn(async move {
                        let _ = finished.send(Done::Locked(locked_roles(&url, &tls, &roles).await));
                    });
                }
                _ => {}
            }
        }
        let ended = |why: &str| {
            if leaving {
                format!("the proxy shut down ({why})")
            } else {
                why.to_string()
            }
        };
        tokio::select! {
            read = tunnel.control.read(&mut buf) => match read {
                Ok(0) => return ended("the proxy closed the control stream"),
                Ok(n) => {
                    tunnel.decoder.extend(&buf[..n]);
                    heard = Instant::now();
                }
                Err(e) => return ended(&e.to_string()),
            },
            stream = tunnel.incoming.recv() => match stream {
                Some(stream) => {
                    let token = agent.token_backend.clone().map(|route| (route, agent.tickets.clone()));
                    let monitor = (agent.monitor_url.clone(), agent.monitor_tls.clone());
                    tokio::spawn(relay(stream, agent.backend.clone(), token, monitor, agent.stats.clone()));
                }
                None => return ended("the tunnel closed"),
            },
            _ = heartbeat.tick() => {
                if heard.elapsed() > options.timeout {
                    return ended(&format!("the proxy was silent for {:?}", options.timeout));
                }
                ping += 1;
                if let Err(e) = send(&mut tunnel.control, &Message::Ping { id: ping }).await {
                    return ended(&e.to_string());
                }
            }
            _ = recheck.tick(), if !rechecking => {
                rechecking = true;
                let (url, tls, wanted) = (agent.monitor_url.clone(), agent.monitor_tls.clone(), agent.databases.clone());
                let finished = finished.clone();
                tokio::spawn(async move {
                    let _ = finished.send(Done::Found(discover(&url, &tls, &wanted).await));
                });
            }
            Some(result) = done.recv() => {
                let answer = match result {
                    Done::Found(found) => {
                        rechecking = false;
                        changed(gateway, &mut registered, found).map(|databases| Message::Update { databases })
                    }
                    Done::Locked(Ok(roles)) if !roles.is_empty() => Some(Message::Locked { roles }),
                    Done::Locked(Ok(_)) => None,
                    Done::Locked(Err(e)) => {
                        event!(Error, "role_check_failed", { error: e.clone() }, "cannot check the roles a proxy asked about: {e}");
                        None
                    }
                };
                if let Some(answer) = answer
                    && let Err(e) = send(&mut tunnel.control, &answer).await
                {
                    return ended(&e.to_string());
                }
            }
        }
    }
}

/// The databases to send in an `update`, when `found` differs from what the agent `registered`
/// with the proxy at `gateway`. A reading that failed changes nothing.
fn changed(gateway: &Gateway, registered: &mut Vec<Database>, found: Result<Found, String>) -> Option<Vec<Database>> {
    let found = match found {
        Ok(found) => found,
        Err(e) => {
            event!(Warn, "discover_failed", { error: e.clone() }, "cannot read the server's databases again: {e}");
            return None;
        }
    };
    if found.databases == *registered {
        return None;
    }
    let list: Vec<String> = found
        .databases
        .iter()
        .map(|d| match d.role {
            ServerRole::Primary => d.name.clone(),
            ServerRole::Replica => format!("{} (replica)", d.name),
        })
        .collect();
    event!(
        Info, "databases_changed", { gateway: gateway.url.clone(), databases: list.clone() },
        "the server's databases changed; telling {}: {}", gateway.url,
        if list.is_empty() { "no database".to_string() } else { list.join(", ") }
    );
    registered.clone_from(&found.databases);
    Some(found.databases)
}

/// Warns when the server lets a login in without a password, which the proxies refuse unless they
/// allow it.
async fn warn_if_passwordless(agent: Arc<Agent>) {
    let backend = agent.backend.to_string();
    match lets_in_without_a_password(&agent.backend, &agent.monitor_url).await {
        Ok(true) => event!(
            Warn, "passwordless_server", { backend: backend },
            "the server at {backend} lets the monitor URL's role in without a password; the proxies \
             refuse logins it lets in so unless they set allow_passwordless = true"
        ),
        Ok(false) => {}
        Err(e) => event!(
            Warn, "passwordless_check_failed", { backend: backend, error: e.clone() },
            "cannot check whether the server at {backend} asks for a password: {e}"
        ),
    }
}

/// Connects one stream from the proxy to the local server and copies bytes both ways until
/// either side closes. When the server cannot be reached the client gets the `ErrorResponse`
/// PostgreSQL itself sends when it cannot accept a connection.
///
/// With a `token` route, the stream's first message is read whole first. One that carries a
/// ticket goes to the token route without it, and the ticket is kept for the validator; any other
/// goes to `backend` as it came. A ticket the proxy marks as a login with an access token is kept
/// only when [`forbidden_role`], asked through `monitor`, finds nothing against its role: otherwise
/// the stream gets `28000`.
async fn relay(
    mut stream: StreamHandle,
    backend: Backend,
    token: Option<(Backend, Arc<dyn TicketStore>)>,
    monitor: (String, PgTls),
    stats: Arc<AgentStats>,
) {
    let _open = stats.relaying();
    let (route, first) = match token {
        None => (backend, Vec::new()),
        Some((token_backend, tickets)) => match read_first_message(&mut stream).await {
            Ok(first) => match take_ticket(&first) {
                Ok(Some(ticketed)) => {
                    let startup = ticketed.startup;
                    if ticketed.access_login
                        && let Err(why) = check_access_login(&monitor.0, &monitor.1, &startup.user).await
                    {
                        let role = &startup.user;
                        event!(
                            Warn, "access_login_refused", { role: role, reason: why.clone() },
                            "refused a login with an access token as {role}: {why}"
                        );
                        let message = format!("role \"{role}\" may not log in with an access token: {why}");
                        let _ = stream.write_all(&error_response("28000", &message)).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    tickets.insert(ticketed.ticket, startup.user, startup.database, ticketed.session);
                    (token_backend, ticketed.message)
                }
                Ok(None) => (backend, first),
                Err(e) => {
                    event!(Warn, "bad_ticket", { error: e.to_string() }, "a proxy sent a login with a bad ticket: {e}");
                    let _ = stream.shutdown().await;
                    return;
                }
            },
            Err(e) => {
                event!(Debug, "no_first_message", { error: e.clone() }, "a stream ended before its first message: {e}");
                let _ = stream.shutdown().await;
                return;
            }
        },
    };
    let result = match route.connect().await {
        Ok(server) => {
            let mut server = stats.counting(server);
            match server.write_all(&first).await {
                Ok(()) => {
                    copy(&mut stream, server).await;
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        event!(
            Error, "backend_unreachable", { backend: route.to_string(), error: e.to_string() },
            "cannot connect to the server at {route}: {e}"
        );
        let message = format!("the agent cannot reach the server: {e}");
        let _ = stream.write_all(&error_response("08006", &message)).await;
        let _ = stream.shutdown().await;
    }
}

/// Whether `role` may log in with an access token: an error that says why not, also when the
/// server cannot tell.
async fn check_access_login(url: &str, tls: &PgTls, role: &str) -> Result<(), String> {
    match forbidden_role(url, tls, role).await {
        Ok(reasons) if reasons.is_empty() => Ok(()),
        Ok(reasons) => Err(reasons.join("; ")),
        Err(e) => Err(format!("cannot check the role: {e}")),
    }
}

/// Reads the client's first message off `stream`, whole, its length included.
async fn read_first_message(stream: &mut StreamHandle) -> Result<Vec<u8>, String> {
    let mut first = vec![0u8; 4];
    stream.read_exact(&mut first).await.map_err(|e| e.to_string())?;
    let len = first_message_len(&first)
        .map_err(|e| e.to_string())?
        .expect("four bytes are there");
    first.resize(len, 0);
    stream.read_exact(&mut first[4..]).await.map_err(|e| e.to_string())?;
    Ok(first)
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

    fn database(role: ServerRole) -> Database {
        Database {
            name: "shop".into(),
            server_version: "18.1".into(),
            role,
        }
    }

    /// A failover turns the primary into a replica: the proxies are told, and route no login to it.
    #[test]
    fn sends_a_failover_and_nothing_when_nothing_changed() {
        let gateway = Gateway {
            url: "ws://127.0.0.1:9443".into(),
            tls: false,
            host: "127.0.0.1".into(),
            port: 9443,
            name: "127.0.0.1".into(),
            path: "/".into(),
        };
        let mut registered = vec![database(ServerRole::Primary)];
        let found = |role| {
            Ok(Found {
                databases: vec![database(role)],
                missing: Vec::new(),
            })
        };
        assert_eq!(changed(&gateway, &mut registered, found(ServerRole::Primary)), None);
        let update = changed(&gateway, &mut registered, found(ServerRole::Replica));
        assert_eq!(update, Some(vec![database(ServerRole::Replica)]));
        assert_eq!(registered, [database(ServerRole::Replica)]);
        assert_eq!(changed(&gateway, &mut registered, Err("down".into())), None);
        assert_eq!(registered, [database(ServerRole::Replica)]);
        let gone = Ok(Found {
            databases: Vec::new(),
            missing: vec!["shop".into()],
        });
        assert_eq!(changed(&gateway, &mut registered, gone), Some(Vec::new()));
    }

    #[test]
    fn applies_the_key_and_the_log_level_on_a_reload() {
        let args = crate::config::Args {
            gateway: Some("ws://127.0.0.1:9443".into()),
            key: Some("pgak_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into()),
            backend_address: Some("127.0.0.1:5432".into()),
            databases: Some(vec!["shop".into()]),
            monitor_url: Some("postgres://monitor@127.0.0.1/shop".into()),
            ..Default::default()
        };
        let mut current = crate::config::load(&args).unwrap();
        let agent = Agent::new(&current, "test/1".into(), Options::default()).unwrap();
        let next = crate::config::load(&crate::config::Args {
            gateway: Some("ws://127.0.0.1:9444".into()),
            key: Some("pgak_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".into()),
            log_level: Some(Level::Debug),
            ..args
        })
        .unwrap();
        agent.reload(&mut current, &next);
        assert_eq!(agent.key(), next.key.0);
        assert_eq!((&current.key, current.log_level), (&next.key, Level::Debug));
        assert!(log::enabled(Level::Debug));
        // The gateway needs a restart, so it stays as it was.
        assert_eq!(current.gateway.port, 9443);
        assert_eq!(agent.gateway.port, 9443);
        log::set_level(Level::Info);
    }

    #[test]
    fn reads_the_ca_file_again_when_it_changes_or_a_reload_names_another() {
        let dir = std::env::temp_dir().join(format!("postgrejs-agent-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pem = || {
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])
                .unwrap()
                .cert
                .pem()
        };
        let (ca, other) = (dir.join("ca.pem"), dir.join("other.pem"));
        std::fs::write(&ca, pem()).unwrap();
        std::fs::write(&other, pem()).unwrap();
        let args = crate::config::Args {
            gateway: Some("wss://127.0.0.1:9443".into()),
            key: Some("pgak_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into()),
            ca_file: Some(ca.clone()),
            backend_address: Some("127.0.0.1:5432".into()),
            databases: Some(vec!["shop".into()]),
            monitor_url: Some("postgres://monitor@127.0.0.1/shop".into()),
            ..Default::default()
        };
        let mut current = crate::config::load(&args).unwrap();
        let agent = Agent::new(&current, "test/1".into(), Options::default()).unwrap();
        let config = || agent.tunnel_tls().unwrap();
        let first = config();
        assert!(!agent.check_certificates());

        std::fs::write(&ca, pem()).unwrap();
        assert!(agent.check_certificates());
        let renewed = config();
        assert!(!Arc::ptr_eq(&first, &renewed));
        assert!(!agent.check_certificates());

        // A file that no longer holds a certificate leaves the one read before.
        std::fs::write(&ca, "not a certificate").unwrap();
        assert!(!agent.check_certificates());
        assert!(Arc::ptr_eq(&renewed, &config()));

        let next = crate::config::load(&crate::config::Args {
            ca_file: Some(other.clone()),
            certificate_check_interval: Some(Duration::from_secs(5)),
            ..args
        })
        .unwrap();
        agent.reload(&mut current, &next);
        assert_eq!(current.ca_file.as_ref(), Some(&other));
        assert_eq!(current.certificate_check_interval, Duration::from_secs(5));
        assert_eq!(agent.tunnel_tls.read().unwrap().check_every, Duration::from_secs(5));
        assert!(!Arc::ptr_eq(&renewed, &config()));
        // The file watched now is the new one.
        std::fs::write(&ca, pem()).unwrap();
        assert!(!agent.check_certificates());
        std::fs::write(&other, pem()).unwrap();
        assert!(agent.check_certificates());
    }

    #[test]
    fn waits_between_half_and_all() {
        let wait = Duration::from_secs(8);
        for _ in 0..100 {
            let pause = jitter(wait);
            assert!(pause >= wait / 2 && pause <= wait, "{pause:?}");
        }
    }
}
