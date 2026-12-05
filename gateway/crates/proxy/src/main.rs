//! `postgrejs-gateway`: accepts WebSocket connections from postgrejs in a browser and relays each
//! one to PostgreSQL. This is classic mode: the proxy connects to the databases itself, picking the
//! server by the database each login names. Each login opens a session, kept in this proxy's
//! memory or in the state database every proxy shares; the agent comes later
//! (docs/decisions/gateway.md, "Phases"). The settings are read by [`config`].

mod config;

use std::process::ExitCode;

use clap::Parser;
use config::{Args, Settings};
use postgrejs_gateway_core::log::{self, Level};
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::state::StateDb;
use postgrejs_gateway_core::{Config, Live, Origins, event, monitor, serve_live, session, tls};
use tokio::net::TcpListener;
use tokio::sync::watch;

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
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
    let tls = match &settings.tls {
        Some(files) => Some(tls::server_config(&files.cert, &files.key)?),
        None => None,
    };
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

    let config = Config {
        upstreams: upstreams.clone(),
        origins,
        tls,
        sessions: session::Settings {
            token_lifetime: settings.token_lifetime,
            token_renewal: settings.token_renewal,
            idle_timeout: settings.session_idle,
            max_lifetime: settings.session_lifetime,
        },
    };
    let sessions = match &settings.state_url {
        None => {
            event!(
                Warn,
                "memory_sessions",
                {},
                "sessions are kept in this proxy's memory: run one instance only, or pass --state-url"
            );
            Sessions::new(config.sessions)
        }
        Some(url) => {
            let db = StateDb::connect(url)
                .await
                .map_err(|e| format!("state database: {e}"))?;
            Sessions::with_store(config.sessions, db, &proxy_name())
                .await
                .map_err(|e| format!("state database: {e}"))?
        }
    };
    let (interval, watched) = watch::channel(settings.monitor_interval);
    for u in &settings.upstreams {
        if let Some(url) = &u.monitor_url {
            let scope = upstreams.scope(u.database.as_deref());
            monitor::spawn(url.clone(), &sessions, watched.clone(), scope)
                .map_err(|e| format!("monitor URL {}: {e}", config::mask(url)))?;
        }
    }
    let live = Live::new(&config);
    let reloads = reload_on_hangup(args.clone(), settings, live.clone(), interval);
    tokio::select! {
        result = serve_live(listener, config, sessions, live) => result?,
        () = shutdown_signal() => {}
    }
    drop(reloads);
    Ok(())
}

/// Reads the configuration again on every `SIGHUP` and applies what can change while the proxy
/// runs: the origins, the TLS certificate (read from its files again even when their names are the
/// same), the monitor interval and the log level. Everything else is reported as needing a
/// restart. A configuration with errors leaves the running one as it was.
#[cfg(unix)]
fn reload_on_hangup(
    args: Args,
    mut current: Settings,
    live: Live,
    interval: watch::Sender<std::time::Duration>,
) -> Option<tokio::task::JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangups = match signal(SignalKind::hangup()) {
        Ok(hangups) => hangups,
        Err(e) => {
            event!(Warn, "reload_unavailable", { error: e.to_string() }, "cannot watch for SIGHUP: {e}");
            return None;
        }
    };
    Some(tokio::spawn(async move {
        while hangups.recv().await.is_some() {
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
            apply(&mut current, &next, &live, &interval);
        }
    }))
}

#[cfg(not(unix))]
fn reload_on_hangup(
    _: Args,
    _: Settings,
    _: Live,
    _: watch::Sender<std::time::Duration>,
) -> Option<tokio::task::JoinHandle<()>> {
    None
}

/// Applies to the running proxy what can change in `next`, and records it in `current`.
#[cfg(unix)]
fn apply(current: &mut Settings, next: &Settings, live: &Live, interval: &watch::Sender<std::time::Duration>) {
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
    if let (Some(files), Some(_)) = (&next.tls, &current.tls) {
        match tls::server_config(&files.cert, &files.key).and_then(|c| live.set_tls(c)) {
            Ok(()) => current.tls = next.tls.clone(),
            Err(e) => event!(Error, "reload_failed", { error: e.to_string() }, "reload: TLS: {e}"),
        }
    }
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
