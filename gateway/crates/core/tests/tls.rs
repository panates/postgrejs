//! `wss://`: the relay behind TLS, and the PEM files its configuration is read from.

mod common;

use std::path::PathBuf;

use common::{
    WAIT, config, connect_tls, fake_upstream, read_n, self_signed, send, server_message, start_relay, startup_message,
    status_line,
};
use fastwebsockets::OpCode;
use postgrejs_gateway_core::{Config, tls};
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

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
