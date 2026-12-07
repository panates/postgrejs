//! The agent against a proxy in the same process: dialling, being refused, registering what the
//! server has, relaying logins to a fake server and to the real one, and dialling again after the
//! proxy drops the tunnel.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Proxy, WAIT, monitor_url, receive, send, server_message, startup_message, test_pg};
use postgrejs_agent::config::Backend;
use postgrejs_agent::dial::{DialError, client_config, dial};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_gateway_protocol::control::{Database, Message, ServerRole};
use postgrejs_gateway_protocol::keys::{Grant, Keys, file_line, generate};
use postgrejs_gateway_protocol::version::NEWEST;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

fn hello(databases: &[&str]) -> Message {
    Message::Hello {
        v: NEWEST,
        min_v: None,
        agent: "test/1".into(),
        databases: databases
            .iter()
            .map(|name| Database {
                name: name.to_string(),
                server_version: "18.1".into(),
                role: ServerRole::Primary,
            })
            .collect(),
        token_logins: false,
        access_logins: false,
    }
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

/// Starts an agent of `proxy` relaying to `backend`, and waits until it has registered.
async fn start_agent(proxy: &Proxy, server: &str, backend: Backend, databases: Grant) -> Arc<Agent> {
    let settings = proxy.settings(backend, databases, monitor_url(server));
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent.clone()));
    proxy.wait_for_agents(1).await;
    agent
}

#[tokio::test]
async fn is_welcomed_or_refused_by_the_proxy() {
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let gateway = proxy.gateway(false);

    let tunnel = dial(&gateway, None, &proxy.key, &hello(&["shop"])).await.unwrap();
    assert_eq!(tunnel.version, NEWEST);
    proxy.wait_for_agents(1).await;
    drop(tunnel);
    proxy.wait_for_agents(0).await;

    let refused = dial(&gateway, None, &generate(), &hello(&["shop"])).await.err();
    assert_eq!(
        refused,
        Some(DialError::Refused(
            "the proxy does not know this registration key".into()
        ))
    );

    let shop = generate();
    proxy
        .agents
        .set_keys(Keys::parse(&file_line(&shop, &["shop"])).unwrap());
    let refused = dial(&gateway, None, &shop, &hello(&["shop", "hr"])).await.err();
    assert_eq!(
        refused,
        Some(DialError::Refused(
            "the registration key does not admit database hr".into()
        ))
    );

    // The relay's listener takes the WebSocket, but not as a tunnel.
    let mut relay = gateway.clone();
    relay.port = proxy.relay.port();
    let Err(DialError::Failed(why)) = dial(&relay, None, &shop, &hello(&["shop"])).await else {
        panic!("dialled the relay");
    };
    assert!(
        why.ends_with("is not a postgrejs-gateway agents' listener: it does not speak postgrejs.tunnel"),
        "{why}"
    );

    let mut nowhere = gateway;
    nowhere.port = 1;
    let Err(DialError::Failed(why)) = dial(&nowhere, None, &shop, &hello(&["shop"])).await else {
        panic!("dialled port 1");
    };
    assert!(why.contains("cannot connect"), "{why}");
}

#[tokio::test]
async fn dials_over_tls_with_its_ca_file() {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("postgrejs-agent-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert, certified.cert.pem()).unwrap();
    std::fs::write(&key, certified.signing_key.serialize_pem()).unwrap();
    let server = postgrejs_gateway_core::tls::server_config(&cert, &key).unwrap();
    let proxy = Proxy::start(Duration::from_secs(15), Some(server)).await;
    let gateway = proxy.gateway(true);

    let trusting = client_config(Some(&cert)).unwrap();
    let tunnel = dial(&gateway, Some(&trusting), &proxy.key, &hello(&["shop"])).await;
    assert!(tunnel.is_ok());

    let other = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let other_cert = dir.join("other.pem");
    std::fs::write(&other_cert, other.cert.pem()).unwrap();
    let distrusting = client_config(Some(&other_cert)).unwrap();
    let Err(DialError::Failed(why)) = dial(&gateway, Some(&distrusting), &proxy.key, &hello(&["shop"])).await else {
        panic!("trusted a certificate it does not know");
    };
    assert!(why.contains("TLS"), "{why}");
}

/// A CA file renewed in place is read again with no `SIGHUP`, and the next tunnel trusts what it
/// holds then.
#[tokio::test]
async fn trusts_a_renewed_ca_file_without_a_signal() {
    let Some(server) = test_pg() else { return };
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let dir = std::env::temp_dir().join(format!("postgrejs-agent-renewed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key, ca) = (dir.join("cert.pem"), dir.join("key.pem"), dir.join("ca.pem"));
    std::fs::write(&cert, certified.cert.pem()).unwrap();
    std::fs::write(&key, certified.signing_key.serialize_pem()).unwrap();
    let other = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    std::fs::write(&ca, other.cert.pem()).unwrap();
    let proxy = Proxy::start(
        Duration::from_secs(15),
        Some(postgrejs_gateway_core::tls::server_config(&cert, &key).unwrap()),
    )
    .await;

    let mut settings = proxy.settings(Backend::Address(server.clone()), Grant::All, monitor_url(&server));
    settings.gateway = proxy.gateway(true);
    settings.ca_file = Some(ca.clone());
    settings.certificate_check_interval = Duration::from_millis(100);
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent.clone()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        proxy.agents.links().is_empty(),
        "trusted a certificate it does not know"
    );

    std::fs::write(&ca, certified.cert.pem()).unwrap();
    proxy.wait_for_agents(1).await;
}

#[tokio::test]
async fn registers_only_the_databases_the_server_has() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let databases = Grant::Only(vec!["postgres".into(), "postgrejs_agent_nowhere".into()]);
    start_agent(&proxy, &server, Backend::Address(server.clone()), databases).await;
    let link = &proxy.agents.links()[0];
    let registered = link.databases();
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].name, "postgres");
    assert_eq!(registered[0].role, ServerRole::Primary);
    assert!(!registered[0].server_version.is_empty());
    assert_eq!(link.name, "test/1");
}

#[tokio::test]
async fn relays_a_login_to_its_server() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let fake = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = Backend::Address(fake.local_addr().unwrap().to_string());
    let agent = start_agent(&proxy, &server, backend, Grant::All).await;

    let mut client = proxy.connect().await;
    let startup = startup_message("alice", "postgres");
    send(&mut client, &startup).await;
    // The agent's own check of whether the server asks for a password may come first.
    let mut pg = loop {
        let (mut pg, _) = timeout(WAIT, fake.accept()).await.unwrap().unwrap();
        let mut received = vec![0u8; startup.len()];
        if pg.read_exact(&mut received).await.is_ok() && received == startup {
            break pg;
        }
    };
    let ok = server_message(b'R', &0u32.to_be_bytes());
    pg.write_all(&ok).await.unwrap();
    assert_eq!(receive(&mut client).await, ok);

    // The metrics count the connection while it is open, and its bytes both ways.
    assert_eq!(agent.stats.open(), 1);
    assert_eq!(agent.stats.relayed(), (startup.len() as u64, ok.len() as u64));
    drop(pg);
    timeout(WAIT, async {
        while agent.stats.open() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relays_a_login_to_the_real_server() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    start_agent(&proxy, &server, Backend::Address(server.clone()), Grant::All).await;
    let mut client = proxy.connect().await;
    send(&mut client, &startup_message("postgres", "postgres")).await;
    let reply = receive(&mut client).await;
    assert_eq!(reply[0], b'R', "{:?}", String::from_utf8_lossy(&reply));
}

#[tokio::test]
async fn tells_the_client_when_its_server_is_down() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    start_agent(&proxy, &server, Backend::Address("127.0.0.1:1".into()), Grant::All).await;
    let mut client = proxy.connect().await;
    send(&mut client, &startup_message("alice", "postgres")).await;
    let reply = String::from_utf8_lossy(&receive(&mut client).await).to_string();
    assert!(reply.starts_with('E') && reply.contains("08006"), "{reply}");
    assert!(reply.contains("the agent cannot reach the server"), "{reply}");
}

#[cfg(unix)]
#[tokio::test]
async fn relays_through_a_unix_socket() {
    let Some(server) = test_pg() else { return };
    let dir = std::env::temp_dir().join(format!("postgrejs-agent-sock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".s.PGSQL.5432");
    let _ = std::fs::remove_file(&path);
    let fake = tokio::net::UnixListener::bind(&path).unwrap();
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    // The directory, as PostgreSQL's unix_socket_directories names it.
    start_agent(&proxy, &server, Backend::Socket(dir), Grant::All).await;

    let mut client = proxy.connect().await;
    let startup = startup_message("alice", "postgres");
    send(&mut client, &startup).await;
    // The agent's own check of whether the server asks for a password may come first.
    loop {
        let (mut pg, _) = timeout(WAIT, fake.accept()).await.unwrap().unwrap();
        let mut received = vec![0u8; startup.len()];
        if pg.read_exact(&mut received).await.is_ok() && received == startup {
            break;
        }
    }
}

/// The proxy pings, the agent answers and pings back, so a quiet tunnel stays up; one the proxy
/// closes is dialled again once the key admits the agent once more.
#[tokio::test]
async fn keeps_a_quiet_tunnel_and_dials_again_after_losing_it() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start(Duration::from_millis(100), None).await;
    start_agent(&proxy, &server, Backend::Address(server.clone()), Grant::All).await;
    let first = proxy.wait_for_agents(1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(proxy.wait_for_agents(1).await, first);

    let keys = Keys::parse(&file_line(&proxy.key, &["*"])).unwrap();
    assert_eq!(proxy.agents.set_keys(Keys::default()), 1);
    proxy.wait_for_agents(0).await;
    // Refused for a while: the agent keeps trying.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(proxy.agents.is_empty());
    proxy.agents.set_keys(keys);
    let second = proxy.wait_for_agents(1).await;
    assert_ne!(second, first);
}
