//! `wss://`: the relay behind TLS, and the PEM files its configuration is read from.

mod common;

use std::path::PathBuf;

use common::{
    WAIT, config, connect_tls, fake_upstream, read_n, self_signed, send, server_message, start_relay, startup_message,
    status_line,
};
use fastwebsockets::OpCode;
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::{Config, Live, serve_live, tls};
use tokio::io::AsyncWriteExt;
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
