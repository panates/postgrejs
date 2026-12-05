//! `wss://`: the relay behind TLS, and the PEM files its configuration is read from.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{
    WAIT, config, connect_tls, fake_upstream, read_n, self_signed, send, server_message, start_relay, startup_message,
    status_line,
};
use fastwebsockets::OpCode;
use postgrejs_gateway_core::agents::Agents;
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::tunnel::{TunnelSettings, serve_agents};
use postgrejs_gateway_core::{Config, Live, Origins, serve_live, tls};
use postgrejs_gateway_protocol::TUNNEL_SUBPROTOCOL;
use postgrejs_gateway_protocol::keys::{Keys, generate};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

/// A fresh directory for one test's files.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("postgrejs-gateway-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn relays_over_wss() {
    let certs = self_signed();
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(Config {
        tls: Some(certs.server.clone()),
        ..config(addr)
    })
    .await;
    let mut client = connect_tls(relay, certs.client.clone()).await;

    let startup = startup_message("alice", None);
    send(&mut client, &startup).await;
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, startup.len()).await, startup);
    let ok = server_message(b'R', &0u32.to_be_bytes());
    pg.write_all(&ok).await.unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert!(matches!(frame.opcode, OpCode::Binary));
    assert_eq!(&frame.payload[..], &ok[..]);
}

#[tokio::test]
async fn keeps_serving_after_a_client_that_does_not_speak_tls() {
    let certs = self_signed();
    let (_upstream, addr) = fake_upstream().await;
    let relay = start_relay(Config {
        tls: Some(certs.server.clone()),
        ..config(addr)
    })
    .await;
    let status = status_line(relay, &format!("GET / HTTP/1.1\r\nHost: {relay}")).await;
    assert!(!status.starts_with("HTTP/1.1"), "{status}");
    connect_tls(relay, certs.client.clone()).await;
}

/// A renewed certificate is served from the next connection on, without a restart.
#[tokio::test]
async fn serves_a_certificate_it_is_given_while_it_runs() {
    let old = self_signed();
    let new = self_signed();
    let (_upstream, addr) = fake_upstream().await;
    let config = Config {
        tls: Some(old.server.clone()),
        ..config(addr)
    };
    let live = Live::new(&config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    let sessions = Sessions::new(config.sessions);
    tokio::spawn(serve_live(listener, config, sessions, live.clone()));

    let handshake = |client| async move {
        let stream = TcpStream::connect(relay).await.unwrap();
        let name = ServerName::try_from("127.0.0.1").unwrap();
        TlsConnector::from(client).connect(name, stream).await.is_ok()
    };
    assert!(handshake(old.client.clone()).await);
    assert!(!handshake(new.client.clone()).await);
    live.set_tls(new.server.clone()).unwrap();
    assert!(handshake(new.client.clone()).await);
    assert!(!handshake(old.client.clone()).await);
}

/// The agents' listener behind TLS: it answers a tunnel handshake only inside TLS, and serves a
/// certificate it is given while it runs.
#[tokio::test]
async fn serves_the_agents_listener_over_tls() {
    let old = self_signed();
    let new = self_signed();
    let live = Live::with(Origins::any(), Some(old.server.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve_agents(
        listener,
        live.clone(),
        Agents::new(Keys::default()),
        Sessions::new(Default::default()),
        tokio::sync::watch::channel(Duration::from_secs(60)).1,
        TunnelSettings::default(),
    ));

    let handshake = |client| async move {
        let stream = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("127.0.0.1").unwrap();
        let mut tls = TlsConnector::from(client).connect(name, stream).await.ok()?;
        let request = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Protocol: {TUNNEL_SUBPROTOCOL}\r\nAuthorization: Bearer {}\r\n\r\n",
            generate()
        );
        tls.write_all(request.as_bytes()).await.unwrap();
        let mut line = String::new();
        timeout(WAIT, BufReader::new(tls).read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        Some(line.trim_end().to_string())
    };
    assert_eq!(
        handshake(old.client.clone()).await.unwrap(),
        "HTTP/1.1 401 Unauthorized"
    );
    let plain = status_line(addr, &format!("GET / HTTP/1.1\r\nHost: {addr}")).await;
    assert!(!plain.starts_with("HTTP/1.1"), "{plain}");

    live.set_tls(new.server.clone()).unwrap();
    assert_eq!(handshake(old.client.clone()).await, None);
    assert_eq!(
        handshake(new.client.clone()).await.unwrap(),
        "HTTP/1.1 401 Unauthorized"
    );
}

#[test]
fn will_not_turn_tls_on_while_it_runs() {
    let live = Live::new(&config(String::new()));
    assert!(live.set_tls(self_signed().server).is_err());
}

#[test]
fn reads_a_certificate_and_key_from_pem_files() {
    let certs = self_signed();
    let dir = temp_dir("pem");
    std::fs::write(dir.join("cert.pem"), &certs.cert_pem).unwrap();
    std::fs::write(dir.join("key.pem"), &certs.key_pem).unwrap();
    let config = tls::server_config(&dir.join("cert.pem"), &dir.join("key.pem")).unwrap();
    assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
}

#[test]
fn refuses_files_that_do_not_make_a_configuration() {
    let certs = self_signed();
    let other = self_signed();
    let dir = temp_dir("bad-pem");
    let (cert, key, other_key, empty) = (
        dir.join("cert.pem"),
        dir.join("key.pem"),
        dir.join("other-key.pem"),
        dir.join("empty.pem"),
    );
    std::fs::write(&cert, &certs.cert_pem).unwrap();
    std::fs::write(&key, &certs.key_pem).unwrap();
    std::fs::write(&other_key, &other.key_pem).unwrap();
    std::fs::write(&empty, "").unwrap();

    let error = |cert, key| tls::server_config(cert, key).unwrap_err().to_string();
    assert!(error(&cert, &other_key).contains("do not go together"));
    assert!(error(&empty, &key).contains("holds no certificate"));
    assert!(error(&cert, &empty).contains("cannot read a private key"));
    assert!(error(&dir.join("missing.pem"), &key).contains("cannot read certificates"));
}
