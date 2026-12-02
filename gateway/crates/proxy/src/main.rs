//! `postgrejs-gateway`: accepts WebSocket connections from postgrejs in a browser and relays each
//! one to PostgreSQL. This is classic mode - the proxy connects to the database itself - with
//! plain `ws://` only; `wss://`, the `Origin` check and the agent come later
//! (docs/decisions/gateway.md, "Phases").

use std::process::ExitCode;

use clap::Parser;
use postgrejs_gateway_core::{Config, serve};
use tokio::net::TcpListener;

/// Relays the PostgreSQL wire protocol from WebSocket clients to a PostgreSQL server.
#[derive(Parser, Debug)]
#[command(name = "postgrejs-gateway", version)]
struct Args {
    /// Address to accept WebSocket connections on. Port 0 picks a free one; the address in use is
    /// printed to standard output as `listening on ws://<address>`.
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: String,

    /// The PostgreSQL server every session is relayed to, as host:port.
    #[arg(long)]
    upstream: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let listener = match TcpListener::bind(&args.listen).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", args.listen);
            return ExitCode::FAILURE;
        }
    };
    match listener.local_addr() {
        Ok(addr) => println!("listening on ws://{addr}"),
        Err(e) => {
            eprintln!("cannot read the listening address: {e}");
            return ExitCode::FAILURE;
        }
    }
    let config = Config {
        upstream: args.upstream,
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
