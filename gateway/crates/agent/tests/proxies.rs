//! An agent and several proxies: it keeps a tunnel to every proxy the first one lists, reaching
//! the others directly but checking their certificate against the name it was given, drops the
//! tunnel of a proxy taken off the list, and keeps its tunnel through a `goaway`.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{Proxy, monitor_url, test_pg};
use postgrejs_agent::config::{Backend, Gateway};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_gateway_protocol::keys::{Grant, Keys, file_line};
use tokio_rustls::rustls::ServerConfig;

/// A certificate for `localhost` only, as a PEM file, and the server configuration that serves it.
fn certificate() -> (PathBuf, Arc<ServerConfig>) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("postgrejs-agent-proxies-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert, certified.cert.pem()).unwrap();
    std::fs::write(&key, certified.signing_key.serialize_pem()).unwrap();
    let server = postgrejs_gateway_core::tls::server_config(&cert, &key).unwrap();
    (cert, server)
}

fn quick() -> Options {
    Options {
        heartbeat: Duration::from_millis(100),
        timeout: Duration::from_millis(300),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        recheck: Duration::from_secs(60),
    }
}

#[tokio::test]
async fn keeps_a_tunnel_to_every_proxy_on_the_list() {
    let Some(server) = test_pg() else { return };
    let (cert, tls) = certificate();
    let a = Proxy::start(Duration::from_secs(15), Some(tls.clone())).await;
    let b = Proxy::start(Duration::from_secs(15), Some(tls)).await;
    // The proxies share one key file, as they would one configuration.
    b.agents.set_keys(Keys::parse(&file_line(&a.key, &["*"])).unwrap());
    let (at_a, at_b) = (a.tunnel.to_string(), b.tunnel.to_string());
    for (proxy, address) in [(&a, &at_a), (&b, &at_b)] {
        proxy.agents.set_address(Some(address.clone()));
        proxy.agents.set_proxies(vec![at_a.clone(), at_b.clone()]);
    }

    let mut settings = a.settings(Backend::Address(server.clone()), Grant::All, monitor_url(&server));
    // The name the certificate is for; the agent connects to 127.0.0.1 all the same.
    settings.gateway = Gateway {
        url: format!("wss://localhost:{}", a.tunnel.port()),
        tls: true,
        host: "127.0.0.1".into(),
        port: a.tunnel.port(),
        name: "localhost".into(),
        path: "/".into(),
    };
    settings.ca_file = Some(cert);
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    let running = tokio::spawn(run(agent));

    // One tunnel to each: the one the first tunnel reached is not dialled a second time.
    a.wait_for_agents(1).await;
    let first_b = b.wait_for_agents(1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.agents.len(), 1);
    assert_eq!(b.wait_for_agents(1).await, first_b);

    // B is off the list: its tunnel goes.
    a.agents.set_proxies(vec![at_a.clone()]);
    b.wait_for_agents(0).await;

    // A stops: the agent keeps its tunnel until A closes it, and A routes nothing through it.
    a.agents.go_away();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.agents.len(), 1);
    assert!(a.agents.pick("postgres").is_none());

    // B is back on the list.
    a.agents.set_proxies(vec![at_a.clone(), at_b.clone()]);
    b.wait_for_agents(1).await;
    running.abort();
}
