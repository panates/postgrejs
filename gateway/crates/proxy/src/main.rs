//! `postgrejs-gateway`: accepts WebSocket connections from postgrejs in a browser and relays each
//! one to PostgreSQL. This is classic mode: the proxy connects to the database itself. Sessions,
//! tokens and the agent come later (docs/decisions/gateway.md, "Phases").

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use postgrejs_gateway_core::{Config, Origins, serve, tls};
use tokio::net::TcpListener;

/// Relays the PostgreSQL wire protocol from WebSocket clients to a PostgreSQL server.
#[derive(Parser, Debug)]
#[command(name = "postgrejs-gateway", version)]
struct Args {
    /// Address to accept WebSocket connections on. Port 0 picks a free one; the address in use is
    /// printed to standard output as `listening on ws://<address>` (`wss://` with TLS).
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: String,

    /// The PostgreSQL server every session is relayed to, as host:port.
    #[arg(long)]
    upstream: String,

    /// A web page origin allowed to connect, such as https://app.example.com. Repeat it for more
    /// than one, or give `*` to allow any page, for development only. Without it no browser can
    /// connect; clients that send no Origin header, which browsers always do, still can.
    #[arg(long = "allow-origin", value_name = "ORIGIN")]
    allow_origins: Vec<String>,

    /// PEM file with the certificate chain for wss://, the proxy's own certificate first.
    #[arg(long, value_name = "FILE", requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    /// PEM file with the private key for wss://.
    #[arg(long, value_name = "FILE", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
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
    let config = Config {
        upstream: args.upstream,
        origins,
        tls,
    };
    tokio::select! {
        result = serve(listener, config) => match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        () = shutdown_signal() => ExitCode::SUCCESS,
    }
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
