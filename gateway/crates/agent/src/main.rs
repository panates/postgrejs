//! `postgrejs-agent`: reads its settings ([`config`]), then keeps a tunnel open to the proxy until
//! it is told to stop. `SIGHUP` reads the settings again.

use std::net::IpAddr;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use postgrejs_agent::config::{self, Args, Settings};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_gateway_core::event;
use postgrejs_gateway_core::log::{self, Level};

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
    let reloads = reload_on_hangup(args, settings, agent.clone());
    tokio::select! {
        () = run(agent) => {}
        () = shutdown_signal() => {}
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

/// Reads the settings again on every `SIGHUP` and applies the key and the log level. Everything
/// else is reported as needing a restart, and settings with errors change nothing.
#[cfg(unix)]
fn reload_on_hangup(args: Args, mut current: Settings, agent: Arc<Agent>) -> Option<tokio::task::JoinHandle<()>> {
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
            for name in next.needs_restart(&current) {
                event!(
                    Warn, "restart_needed", { setting: name },
                    "reload: {name} changed; restart the agent to apply it"
                );
            }
            if next.key != current.key {
                agent.set_key(next.key.0.clone());
                current.key = next.key.clone();
                event!(
                    Info,
                    "key_changed",
                    {},
                    "reload: the next tunnel uses the new registration key"
                );
            }
            if next.log_level != current.log_level {
                log::set_level(next.log_level);
                current.log_level = next.log_level;
            }
            let level: Level = current.log_level;
            event!(Info, "reloaded", { log_level: level.as_str() }, "reloaded the configuration");
        }
    }))
}

#[cfg(not(unix))]
fn reload_on_hangup(_: Args, _: Settings, _: Arc<Agent>) -> Option<tokio::task::JoinHandle<()>> {
    None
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
