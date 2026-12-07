//! `postgrejs-agent`: reads its settings ([`config`]), then keeps a tunnel open to the proxy until
//! it is told to stop. `SIGHUP` reads the settings again, and so does ParamChange under a Windows
//! service (`--service`).

use std::net::IpAddr;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use postgrejs_agent::config::{self, Args, Settings};
use postgrejs_agent::metrics::AgentMetrics;
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_gateway_core::{event, log, service};

fn main() -> ExitCode {
    let args = Args::parse();
    service::run("postgrejs-agent", args.service, move || start(args))
}

/// Reads the settings and keeps the tunnels open until the agent is told to stop.
async fn start(args: Args) -> ExitCode {
    let settings = match config::load(&args) {
        Ok(settings) => settings,
        Err(errors) => {
            for e in errors {
                if service::is_service() {
                    event!(Error, "config_invalid", { error: e.clone() }, "{e}");
                } else {
                    eprintln!("{e}");
                }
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
    let agent = match Agent::new(&settings, agent_name(), Options::default()) {
        Ok(agent) => agent,
        Err(e) => {
            event!(Error, "fatal", { error: e.clone() }, "{e}");
            return ExitCode::FAILURE;
        }
    };
    let loopback = settings.gateway.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        || settings.gateway.host == "localhost";
    if !settings.gateway.tls && !loopback {
        event!(
            Warn, "no_tls", { gateway: settings.gateway.url.clone() },
            "warning: {} is ws://; the registration key and every session cross the network in clear text. Use wss://.",
            settings.gateway.url
        );
    }
    if let Some(address) = &settings.metrics_listen {
        let listener = match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(e) => {
                event!(Error, "fatal", { error: e.to_string() }, "cannot serve the metrics on {address}: {e}");
                return ExitCode::FAILURE;
            }
        };
        if let Ok(addr) = listener.local_addr() {
            service::say(&format!("metrics on http://{addr}"));
        }
        let metrics = Arc::new(AgentMetrics(agent.stats.clone()));
        tokio::spawn(async move {
            if let Err(e) = postgrejs_gateway_core::metrics::serve(listener, metrics).await {
                event!(Error, "metrics_failed", { error: e.to_string() }, "metrics: {e}");
            }
        });
    }
    let reloads = reload_on_hangup(args, settings, agent.clone());
    tokio::select! {
        () = run(agent) => {}
        () = service::shutdown() => {}
    }
    drop(reloads);
    ExitCode::SUCCESS
}

/// The name the agent gives the proxy: the host and the process.
fn agent_name() -> String {
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "agent".to_string());
    format!("{host}/{}", std::process::id())
}

/// Reads the settings again on every `SIGHUP`, or under a Windows service on every
/// `sc.exe control postgrejs-agent paramchange`, and hands them to [`Agent::reload`]. Settings
/// with errors change nothing.
fn reload_on_hangup(args: Args, mut current: Settings, agent: Arc<Agent>) -> Option<tokio::task::JoinHandle<()>> {
    let mut reloads = service::Reloads::new();
    Some(tokio::spawn(async move {
        loop {
            reloads.next().await;
            // PGAGENT_KEY is read again too: Args::parse would read the old one from argv's time.
            let args = Args {
                key: std::env::var("PGAGENT_KEY").ok(),
                ..args.clone()
            };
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
            agent.reload(&mut current, &next);
        }
    }))
}
