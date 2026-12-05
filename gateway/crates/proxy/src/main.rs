//! `postgrejs-gateway`: accepts WebSocket connections from postgrejs in a browser and relays each
//! one to PostgreSQL. This is classic mode: the proxy connects to the database itself. Each login
//! opens a session, kept in this proxy's memory; the shared state database and the agent come later
//! (docs/decisions/gateway.md, "Phases").

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::state::StateDb;
use postgrejs_gateway_core::{Config, Origins, monitor, serve_with, session, tls};
use tokio::net::TcpListener;

/// Relays the PostgreSQL wire protocol from WebSocket clients to a PostgreSQL server.
///
/// Every option can also be given as an environment variable, named in brackets after it: a flag
/// wins over its variable. A variable keeps a password in a URL out of the process list, where any
/// user of the machine can read a command line.
#[derive(Parser, Debug)]
#[command(name = "postgrejs-gateway", version)]
struct Args {
    /// Address to accept WebSocket connections on. Port 0 picks a free one; the address in use is
    /// printed to standard output as `listening on ws://<address>` (`wss://` with TLS).
    #[arg(long, default_value = "127.0.0.1:8080", env = "PGGATEWAY_LISTEN")]
    listen: String,

    /// The PostgreSQL server every session is relayed to, as host:port.
    #[arg(long, env = "PGGATEWAY_UPSTREAM")]
    upstream: String,

    /// A web page origin allowed to connect, such as https://app.example.com. Repeat it for more
    /// than one, or give `*` to allow any page, for development only. Without it no browser can
    /// connect; clients that send no Origin header, which browsers always do, still can. The
    /// environment variable takes a comma-separated list.
    #[arg(
        long = "allow-origin",
        value_name = "ORIGIN",
        env = "PGGATEWAY_ALLOW_ORIGIN",
        value_delimiter = ','
    )]
    allow_origins: Vec<String>,

    /// PEM file with the certificate chain for wss://, the proxy's own certificate first.
    #[arg(long, value_name = "FILE", requires = "tls_key", env = "PGGATEWAY_TLS_CERT")]
    tls_cert: Option<PathBuf>,

    /// PEM file with the private key for wss://.
    #[arg(long, value_name = "FILE", requires = "tls_cert", env = "PGGATEWAY_TLS_KEY")]
    tls_key: Option<PathBuf>,

    /// How long a session token is accepted, such as 10m. Units: s, m, h.
    #[arg(long, value_name = "DURATION", default_value = "10m", value_parser = duration, env = "PGGATEWAY_TOKEN_LIFETIME")]
    token_lifetime: Duration,

    /// How long after a token is issued its connection is sent a fresh one. Shorter than
    /// --token-lifetime.
    #[arg(long, value_name = "DURATION", default_value = "6m", value_parser = duration, env = "PGGATEWAY_TOKEN_RENEWAL")]
    token_renewal: Duration,

    /// How long a session outlives its last connection.
    #[arg(long, value_name = "DURATION", default_value = "30m", value_parser = duration, env = "PGGATEWAY_SESSION_IDLE")]
    session_idle: Duration,

    /// How long a session lives in all, counted from its login.
    #[arg(long, value_name = "DURATION", default_value = "12h", value_parser = duration, env = "PGGATEWAY_SESSION_LIFETIME")]
    session_lifetime: Duration,

    /// The state database every proxy shares, as a postgres:// URL: a database of its own, never
    /// the one the proxy relays to. The proxy creates its schema there. Without it, sessions live
    /// in this proxy's memory, and only one instance may run.
    #[arg(long, value_name = "URL", env = "PGGATEWAY_STATE_URL", hide_env_values = true)]
    state_url: Option<String>,

    /// A postgres:// URL for the database the proxy relays to, as any role. With it the proxy reads
    /// pg_roles every --monitor-interval and ends the sessions of roles that can no longer log in:
    /// NOLOGIN, past VALID UNTIL, or dropped.
    #[arg(long, value_name = "URL", env = "PGGATEWAY_MONITOR_URL", hide_env_values = true)]
    monitor_url: Option<String>,

    /// How often --monitor-url is read.
    #[arg(long, value_name = "DURATION", default_value = "1m", value_parser = duration, env = "PGGATEWAY_MONITOR_INTERVAL")]
    monitor_interval: Duration,
}

/// Reads a duration such as `90s`, `10m` or `12h`.
fn duration(text: &str) -> Result<Duration, String> {
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len()));
    let n: u64 = number
        .parse()
        .map_err(|_| format!("{text} is not a duration such as 10m"))?;
    let seconds = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(format!("{text} is not a duration such as 10m: use s, m or h")),
    };
    if seconds == 0 {
        return Err("a duration must be longer than zero".to_string());
    }
    Ok(Duration::from_secs(seconds))
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let origins = match Origins::new(&args.allow_origins) {
        Ok(origins) => origins,
        Err(e) => {
            eprintln!("--allow-origin: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tls = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => match tls::server_config(cert, key) {
            Ok(config) => Some(config),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        },
        _ => None,
    };
    let listener = match TcpListener::bind(&args.listen).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", args.listen);
            return ExitCode::FAILURE;
        }
    };
    match listener.local_addr() {
        Ok(addr) => {
            if tls.is_none() && !addr.ip().is_loopback() {
                eprintln!(
                    "warning: listening on {addr} without TLS; credentials and data cross the network in clear text. Pass --tls-cert and --tls-key, or put the proxy behind a TLS terminator."
                );
            }
            let scheme = if tls.is_some() { "wss" } else { "ws" };
            println!("listening on {scheme}://{addr}");
        }
        Err(e) => {
            eprintln!("cannot read the listening address: {e}");
            return ExitCode::FAILURE;
        }
    }
    if args.token_renewal >= args.token_lifetime {
        eprintln!("--token-renewal must be shorter than --token-lifetime");
        return ExitCode::FAILURE;
    }
    let config = Config {
        upstream: args.upstream,
        origins,
        tls,
        sessions: session::Settings {
            token_lifetime: args.token_lifetime,
            token_renewal: args.token_renewal,
            idle_timeout: args.session_idle,
            max_lifetime: args.session_lifetime,
        },
    };
    let sessions = match &args.state_url {
        None => {
            eprintln!("sessions are kept in this proxy's memory: run one instance only, or pass --state-url");
            Sessions::new(config.sessions)
        }
        Some(url) => {
            let started = match StateDb::connect(url).await {
                Ok(db) => Sessions::with_store(config.sessions, db, &proxy_name()).await,
                Err(e) => Err(e),
            };
            match started {
                Ok(sessions) => sessions,
                Err(e) => {
                    eprintln!("--state-url: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    if let Some(url) = args.monitor_url
        && let Err(e) = monitor::spawn(url, &sessions, args.monitor_interval)
    {
        eprintln!("--monitor-url: {e}");
        return ExitCode::FAILURE;
    }
    tokio::select! {
        result = serve_with(listener, config, sessions) => match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        () = shutdown_signal() => ExitCode::SUCCESS,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_durations() {
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(duration("12h"), Ok(Duration::from_secs(43_200)));
        for bad in ["", "10", "m", "0s", "5d", "1.5h"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }
}
