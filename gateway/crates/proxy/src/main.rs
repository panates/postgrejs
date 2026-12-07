//! `postgrejs-gateway`: accepts WebSocket connections from postgrejs in a browser and relays each
//! one to PostgreSQL, picking the server by the database each login names. A database is reached
//! through an agent that registered it over its tunnel when there is one, and otherwise directly,
//! through its `[[upstream]]` (docs/decisions/gateway-phase4.md). Each login opens a session, kept
//! in this proxy's memory or in the state database every proxy shares. The settings are read by
//! [`config`].

mod config;
mod metrics;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use clap::Parser;
use config::{Args, Command, Settings, TlsFiles};
use metrics::ProxyMetrics;
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::files::Watched;
use postgrejs_gateway_core::log::{self, Level};
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::state::StateDb;
use postgrejs_gateway_core::tunnel::{TunnelSettings, serve_agents};
use postgrejs_gateway_core::{
    Config, HANDSHAKE_TIMEOUT, Live, Origins, access, event, monitor, oidc, peers, serve_live, session, tls,
};
use postgrejs_gateway_protocol::keys::{self, Keys};
use tokio::net::TcpListener;
use tokio::sync::watch;

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match &args.command {
        Some(Command::AgentKey { databases }) => return agent_key(databases),
        Some(Command::AccessToken {
            role,
            databases,
            expires,
        }) => return access_token(role, databases, expires.as_deref()),
        None => {}
    }
    let settings = match config::load(&args) {
        Ok(settings) => settings,
        Err(errors) => {
            for e in errors {
                eprintln!("{e}");
            }
            return ExitCode::FAILURE;
        }
    };
    if args.check {
        println!("the configuration is valid");
        return ExitCode::SUCCESS;
    }
    if args.print_config {
        print!("{}", settings.to_toml());
        return ExitCode::SUCCESS;
    }
    log::set_format(settings.log_format);
    log::set_level(settings.log_level);
    match run(&args, settings).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            event!(Error, "fatal", { error: e.to_string() }, "{e}");
            ExitCode::FAILURE
        }
    }
}

/// Listens, starts the monitors, and relays until the proxy is told to stop.
async fn run(args: &Args, settings: Settings) -> Result<(), postgrejs_gateway_core::Error> {
    let origins = Origins::new(&settings.allow_origins)?;
    let certificate = match &settings.tls {
        Some(files) => Some(tls::certificate(&files.cert, &files.key)?),
        None => None,
    };
    let tls = certificate.as_ref().map(|c| c.config.clone());
    let upstreams = settings.routes()?;
    let listener = TcpListener::bind(&settings.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", settings.listen))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("cannot read the listening address: {e}"))?;
    if tls.is_none() && !addr.ip().is_loopback() {
        event!(
            Warn, "no_tls", { address: addr.to_string() },
            "warning: listening on {addr} without TLS; credentials and data cross the network in clear text. Pass --tls-cert and --tls-key, or put the proxy behind a TLS terminator."
        );
    }
    let scheme = if tls.is_some() { "wss" } else { "ws" };
    println!("listening on {scheme}://{addr}");
    let metrics_listener = match &settings.metrics_listen {
        Some(address) => {
            let listener = TcpListener::bind(address)
                .await
                .map_err(|e| format!("cannot serve the metrics on {address}: {e}"))?;
            let addr = listener
                .local_addr()
                .map_err(|e| format!("cannot read the metrics' address: {e}"))?;
            println!("metrics on http://{addr}");
            Some(listener)
        }
        None => None,
    };

    let agents = Agents::new(match &settings.agents {
        Some(a) => config::read_keys(&a.registration_keys_file).map_err(|errors| errors.join("; "))?,
        None => Keys::default(),
    });
    let config = Config {
        agents: agents.clone(),
        upstreams: upstreams.clone(),
        origins,
        tls,
        sessions: session::Settings {
            token_lifetime: settings.token_lifetime,
            token_renewal: settings.token_renewal,
            idle_timeout: settings.session_idle,
            max_lifetime: settings.session_lifetime,
        },
        allow_passwordless: settings.allow_passwordless,
        access_tokens: match &settings.access_tokens_file {
            Some(path) => Some(Arc::new(
                config::read_access_tokens(path).map_err(|errors| errors.join("; "))?,
            )),
            None => None,
        },
        oidc: match settings.oidc.as_slice() {
            [] => None,
            issuers => Some(oidc::Oidc::start(issuers.to_vec(), oidc::Timing::default())?),
        },
        handshake_timeout: HANDSHAKE_TIMEOUT,
    };
    if settings.allow_passwordless {
        event!(
            Warn,
            "passwordless_allowed",
            {},
            "logins a server lets in without a password are allowed (allow_passwordless): anyone who \
             reaches this proxy can log in as any role such a server trusts"
        );
    }
    let (sessions, state) = match &settings.state_url {
        None => {
            event!(
                Warn,
                "memory_sessions",
                {},
                "sessions are kept in this proxy's memory: run one instance only, or pass --state-url"
            );
            (Sessions::new(config.sessions), None)
        }
        Some(url) => {
            let db = StateDb::connect(url, settings.state_ca_file.as_deref())
                .await
                .map_err(|e| format!("state database: {e}"))?;
            let sessions = Sessions::with_store(config.sessions, db.clone(), &proxy_name())
                .await
                .map_err(|e| format!("state database: {e}"))?;
            (sessions, Some(db))
        }
    };
    let advertise = settings.agents.as_ref().and_then(|a| a.advertise.clone());
    let peers = match (&settings.agents, &state) {
        (Some(_), Some(db)) => {
            if advertise.is_none() {
                event!(
                    Warn,
                    "not_advertised",
                    {},
                    "agents reach this proxy only through the name they dial: pass --agents-advertise for every agent to keep a tunnel to every proxy"
                );
            }
            Some(peers::spawn(
                db.clone(),
                agents.clone(),
                advertise.clone(),
                proxy_name(),
                peers::ROUND,
            ))
        }
        _ => None,
    };
    let (interval, watched) = watch::channel(settings.monitor_interval);
    // The agents answer for the roles of their databases what the monitors read for an upstream's.
    let agents_live = match &settings.agents {
        Some(a) => Some(listen_for_agents(a, &agents, &sessions, watched.clone()).await?),
        None => None,
    };
    for u in &settings.upstreams {
        if let Some(url) = &u.monitor_url {
            let scope = upstreams.scope(u.database.as_deref());
            monitor::spawn(
                url.clone(),
                settings.monitor_ca_file.as_deref(),
                &sessions,
                watched.clone(),
                scope,
            )
            .map_err(|e| format!("monitor URL {}: {e}", postgrejs_gateway_core::secret::mask(url)))?;
        }
    }
    let live = Live::new(&config);
    live.set_expiry(certificate.and_then(|c| c.not_after));
    live.set_limits(settings.limits);
    live.set_client_addresses(settings.client_addresses.clone());
    let metrics = metrics_listener.map(|listener| {
        let metrics = Arc::new(ProxyMetrics {
            live: live.clone(),
            agents_live: agents_live.clone(),
            sessions: sessions.clone(),
            agents: agents.clone(),
            state: state.clone(),
            stopping: AtomicBool::new(false),
        });
        let serving = metrics.clone();
        tokio::spawn(async move {
            if let Err(e) = postgrejs_gateway_core::metrics::serve(listener, serving).await {
                event!(Error, "metrics_failed", { error: e.to_string() }, "metrics: {e}");
            }
        });
        metrics
    });
    let reloads = reload_on_hangup(
        args.clone(),
        settings,
        Running {
            live: live.clone(),
            agents: agents.clone(),
            agents_live,
            interval,
            sessions: sessions.clone(),
        },
    );
    tokio::select! {
        result = serve_live(listener, config, sessions, live) => result?,
        () = shutdown_signal() => {}
    }
    drop(reloads);
    if let Some(metrics) = &metrics {
        metrics.stop();
    }
    leave(&agents, peers, state.as_ref(), advertise.as_deref()).await;
    Ok(())
}

/// How long a stopping proxy waits for its `goaway` to reach its agents.
const GOAWAY_GRACE: Duration = Duration::from_millis(500);

/// Tells the agents this proxy is stopping and takes it off the list of proxies, so that they
/// dial the others rather than wait for it.
async fn leave(
    agents: &Agents,
    peers: Option<tokio::task::JoinHandle<()>>,
    state: Option<&Arc<StateDb>>,
    advertise: Option<&str>,
) {
    if let Some(peers) = peers {
        peers.abort();
    }
    agents.go_away();
    if let (Some(db), Some(address)) = (state, advertise)
        && let Err(e) = db.withdraw(address).await
    {
        event!(Error, "state_error", { error: e.to_string() }, "state database: cannot withdraw {address}: {e}");
    }
    if !agents.is_empty() {
        tokio::time::sleep(GOAWAY_GRACE).await;
    }
}

/// Reads the configuration again on every `SIGHUP` and applies what can change while the proxy
/// runs: the origins, the trusted balancers, the limits, the TLS certificates of the relay and of the agents' listener
/// (read from their files again even when their names are the same), the registration keys, the
/// monitor interval and the log level. Everything else is reported as needing a restart. A
/// configuration with errors leaves the running one as it was.
///
/// Between signals it reads the certificate files every `certificate_check_interval`, and serves a
/// pair that changed from the next connection on. Windows has no `SIGHUP`, so there this check is
/// the only reload.
fn reload_on_hangup(args: Args, mut current: Settings, running: Running) -> Option<tokio::task::JoinHandle<()>> {
    let mut hangups = hangups();
    Some(tokio::spawn(async move {
        let mut certificates = Certificates::new(&current);
        loop {
            tokio::select! {
                () = next_hangup(&mut hangups) => {}
                () = tokio::time::sleep(current.certificate_check_interval) => {
                    certificates.check(&mut current, &running);
                    continue;
                }
            }
            let next = match config::load(&args) {
                Ok(next) => next,
                Err(errors) => {
                    for e in &errors {
                        event!(Error, "reload_failed", { error: e }, "reload: {e}");
                    }
                    event!(
                        Error,
                        "reload_failed",
                        {},
                        "reload: the configuration has errors; nothing changed"
                    );
                    continue;
                }
            };
            apply(&mut current, &next, &running);
            certificates = Certificates::new(&current);
        }
    }))
}

/// The `SIGHUP`s to the process, where there are any.
#[cfg(unix)]
fn hangups() -> Option<tokio::signal::unix::Signal> {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::hangup()) {
        Ok(hangups) => Some(hangups),
        Err(e) => {
            event!(Warn, "reload_unavailable", { error: e.to_string() }, "cannot watch for SIGHUP: {e}");
            None
        }
    }
}

#[cfg(not(unix))]
fn hangups() -> Option<()> {
    None
}

/// Resolves on the next `SIGHUP`; never, where there are none.
#[cfg(unix)]
async fn next_hangup(hangups: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(signals) = hangups
        && signals.recv().await.is_some()
    {
        return;
    }
    std::future::pending().await
}

#[cfg(not(unix))]
async fn next_hangup(_: &mut Option<()>) {
    std::future::pending().await
}

/// The certificate files the proxy serves, as last read.
struct Certificates {
    relay: Option<Watched>,
    agents: Option<Watched>,
}

impl Certificates {
    fn new(current: &Settings) -> Self {
        let watch = |files: &TlsFiles| Watched::new(&[&files.cert, &files.key]);
        Self {
            relay: current.tls.as_ref().map(watch),
            agents: current.agents.as_ref().and_then(|a| a.tls.as_ref()).map(watch),
        }
    }

    /// Serves each certificate whose files changed since they were last read.
    fn check(&mut self, current: &mut Settings, running: &Running) {
        if let (Some(watched), Some(files)) = (&mut self.relay, &current.tls)
            && watched.changed()
        {
            renew(files, &running.live, "the relay's");
        }
        let agents_files = current.agents.as_ref().and_then(|a| a.tls.as_ref());
        if let (Some(watched), Some(files), Some(live)) = (&mut self.agents, agents_files, &running.agents_live)
            && watched.changed()
        {
            renew(files, live, "the agents' listener's");
        }
    }
}

/// Reads the certificate and key `files` again and serves them through `live`: `whose` names
/// them in the log.
fn renew(files: &TlsFiles, live: &Live, whose: &str) -> bool {
    let renewed = tls::certificate(&files.cert, &files.key).and_then(|c| {
        live.set_tls(c.config)?;
        live.set_expiry(c.not_after);
        Ok(())
    });
    match renewed {
        Ok(()) => {
            event!(
                Info, "certificate_renewed", { cert: files.cert.display().to_string() },
                "serving {whose} certificate from {} again", files.cert.display()
            );
            true
        }
        Err(e) => {
            event!(
                Error, "certificate_failed", { cert: files.cert.display().to_string(), error: e.to_string() },
                "cannot serve {whose} certificate from {}: {e}; the one before stays", files.cert.display()
            );
            false
        }
    }
}

/// Applies to the running proxy what can change in `next`, and records it in `current`.
fn apply(current: &mut Settings, next: &Settings, running: &Running) {
    let Running {
        live,
        agents,
        agents_live,
        interval,
        sessions,
    } = running;
    for name in next.needs_restart(current) {
        event!(
            Warn, "restart_needed", { setting: name },
            "reload: {name} changed; restart the proxy to apply it"
        );
    }
    if next.allow_origins != current.allow_origins {
        // Checked by config::load already.
        if let Ok(origins) = Origins::new(&next.allow_origins) {
            live.set_origins(origins);
            current.allow_origins = next.allow_origins.clone();
        }
    }
    if let (Some(files), Some(_)) = (&next.tls, &current.tls)
        && renew(files, live, "the relay's")
    {
        current.tls = next.tls.clone();
    }
    if let (Some(next_agents), Some(current_agents)) = (&next.agents, &mut current.agents) {
        // Read again even when the file name is the same: the file is what changes.
        match config::read_keys(&next_agents.registration_keys_file) {
            Ok(keys) => {
                let count = keys.len();
                let closed = agents.set_keys(keys);
                current_agents.registration_keys_file = next_agents.registration_keys_file.clone();
                event!(
                    Info, "keys_reloaded", { keys: count, closed: closed },
                    "reload: {count} registration keys; closed {closed} agents' tunnels"
                );
            }
            Err(errors) => {
                for e in &errors {
                    event!(Error, "reload_failed", { error: e }, "reload: {e}");
                }
            }
        }
        if let (Some(files), Some(_), Some(live)) = (&next_agents.tls, &current_agents.tls, agents_live)
            && renew(files, live, "the agents' listener's")
        {
            current_agents.tls = next_agents.tls.clone();
        }
    }
    if next.access_tokens_file.is_some() || current.access_tokens_file.is_some() {
        reload_access_tokens(next, live, sessions);
    }
    current.access_tokens_file = next.access_tokens_file.clone();
    if next.client_addresses != current.client_addresses {
        live.set_client_addresses(next.client_addresses.clone());
        current.client_addresses = next.client_addresses.clone();
    }
    if next.limits != current.limits {
        live.set_limits(next.limits);
        current.limits = next.limits;
    }
    current.certificate_check_interval = next.certificate_check_interval;
    if next.monitor_interval != current.monitor_interval {
        let _ = interval.send(next.monitor_interval);
        current.monitor_interval = next.monitor_interval;
    }
    if next.log_level != current.log_level {
        log::set_level(next.log_level);
        current.log_level = next.log_level;
    }
    let level: Level = current.log_level;
    event!(
        Info, "reloaded", { log_level: level.as_str() },
        "reloaded the configuration"
    );
}

/// What a reload can change in the running proxy.
struct Running {
    /// The relay's origins and certificate.
    live: Live,
    /// The agents, and the keys they are checked against.
    agents: Arc<Agents>,
    /// The agents' listener's certificate, when there is that listener.
    agents_live: Option<Live>,
    /// The monitors' interval.
    interval: watch::Sender<std::time::Duration>,
    /// The sessions, of which those opened with an access token that is gone are ended.
    sessions: Arc<Sessions>,
}

/// Reads the access token file of `next` again, even when its name is the same, and ends the
/// sessions this proxy opened with a token that is no longer in it. A file that cannot be read
/// leaves the tokens as they were.
fn reload_access_tokens(next: &Settings, live: &Live, sessions: &Arc<Sessions>) {
    let tokens = match &next.access_tokens_file {
        Some(path) => match config::read_access_tokens(path) {
            Ok(tokens) => Some(Arc::new(tokens)),
            Err(errors) => {
                for e in &errors {
                    event!(Error, "reload_failed", { error: e }, "reload: {e}");
                }
                return;
            }
        },
        None => None,
    };
    let count = tokens.as_ref().map_or(0, |t| t.len());
    live.set_access_tokens(tokens.clone());
    let sessions = sessions.clone();
    tokio::spawn(async move {
        let ended = sessions
            .end_opened_by(|hash| tokens.as_ref().is_some_and(|t| t.contains_hash(hash)))
            .await;
        event!(
            Info, "access_tokens_reloaded", { tokens: count, ended: ended },
            "reload: {count} access tokens; ended {ended} sessions opened with a token no longer in the file"
        );
    });
}

/// Binds the agents' listener and serves it in the background. Returns its certificate, for a
/// reload to replace.
async fn listen_for_agents(
    settings: &config::AgentsSettings,
    agents: &Arc<Agents>,
    sessions: &Arc<Sessions>,
    role_checks: watch::Receiver<std::time::Duration>,
) -> Result<Live, postgrejs_gateway_core::Error> {
    let certificate = match &settings.tls {
        Some(files) => Some(tls::certificate(&files.cert, &files.key)?),
        None => None,
    };
    let tls = certificate.as_ref().map(|c| c.config.clone());
    let listener = TcpListener::bind(&settings.listen)
        .await
        .map_err(|e| format!("cannot listen for agents on {}: {e}", settings.listen))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("cannot read the agents' listening address: {e}"))?;
    if tls.is_none() && !addr.ip().is_loopback() {
        event!(
            Warn, "no_tls", { address: addr.to_string() },
            "warning: listening for agents on {addr} without TLS; registration keys and data cross the network in clear text. Pass --agents-tls-cert and --agents-tls-key."
        );
    }
    let scheme = if tls.is_some() { "wss" } else { "ws" };
    println!("agents listening on {scheme}://{addr}");
    let live = Live::with(Origins::any(), tls);
    live.set_expiry(certificate.and_then(|c| c.not_after));
    let serving = live.clone();
    let agents = agents.clone();
    let sessions = sessions.clone();
    tokio::spawn(async move {
        if let Err(e) = serve_agents(
            listener,
            serving,
            agents,
            sessions,
            role_checks,
            TunnelSettings::default(),
        )
        .await
        {
            event!(Error, "agents_listener_failed", { error: e.to_string() }, "agents' listener: {e}");
        }
    });
    Ok(live)
}

/// Prints a new registration key and the line of the registration key file that admits it to
/// `databases`.
fn agent_key(databases: &[String]) -> ExitCode {
    let names: Vec<&str> = databases.iter().map(String::as_str).collect();
    let key = keys::generate();
    let line = keys::file_line(&key, &names);
    if let Err(errors) = Keys::parse(&line) {
        for e in errors {
            eprintln!("{}", e.trim_start_matches("line 1: "));
        }
        return ExitCode::FAILURE;
    }
    eprintln!("The key, for the agent (PGAGENT_KEY or its key_file); keep it secret:");
    println!("{key}");
    eprintln!("The line for the proxy's registration key file:");
    println!("{line}");
    ExitCode::SUCCESS
}

/// Prints a new access token for `role` and the line of the access token file that admits it to
/// `databases` until `expires`.
fn access_token(role: &str, databases: &[String], expires: Option<&str>) -> ExitCode {
    let expires = match expires.map(|e| access::parse_expiry(e, access::today())).transpose() {
        Ok(expires) => expires,
        Err(e) => {
            eprintln!("--expires: {e}");
            return ExitCode::FAILURE;
        }
    };
    let names: Vec<&str> = databases.iter().map(String::as_str).collect();
    let token = access::generate();
    let line = access::file_line(&token, role, &names, expires);
    if let Err(errors) = access::AccessTokens::parse(&line) {
        for e in errors {
            eprintln!("{}", e.trim_start_matches("line 1: "));
        }
        return ExitCode::FAILURE;
    }
    eprintln!("The token, for the application (the postgrejs.access_token startup parameter); keep it secret:");
    println!("{token}");
    eprintln!("The line for the proxy's access token file:");
    println!("{line}");
    ExitCode::SUCCESS
}

/// What this proxy calls itself in the state database's key table: the host and the process.
fn proxy_name() -> String {
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "proxy".to_string());
    format!("{host}/{}", std::process::id())
}

/// Resolves on Ctrl-C, and on SIGTERM where there is one, which is how a container is stopped.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    () = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => ctrl_c.await,
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}
