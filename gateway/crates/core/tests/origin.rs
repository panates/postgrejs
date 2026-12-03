//! The `Origin` check on the handshake, end to end: a refused page never reaches PostgreSQL.

mod common;

use std::time::Duration;

use common::{WAIT, config, fake_upstream, handshake_over, start_relay, status_line};
use fastwebsockets::{Frame, Payload};
use postgrejs_gateway_core::{Config, Origins};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

fn only(origin: &str, upstream: String) -> Config {
    Config {
        origins: Origins::new([origin]).unwrap(),
        ..config(upstream)
    }
}

fn upgrade_head(relay: std::net::SocketAddr, origin: &str) -> String {
    format!(
        "GET / HTTP/1.1\r\nHost: {relay}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: {origin}"
    )
}

/// Nothing connects to `upstream` within a moment.
async fn assert_untouched(upstream: &TcpListener) {
    assert!(timeout(Duration::from_millis(200), upstream.accept()).await.is_err());
}

#[tokio::test]
async fn refuses_an_origin_not_on_the_list_with_403() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(only("https://app.example.com", addr)).await;
    let status = status_line(relay, &upgrade_head(relay, "https://evil.example.com")).await;
    assert!(status.starts_with("HTTP/1.1 403"), "{status}");
    assert_untouched(&upstream).await;
}

#[tokio::test]
async fn relays_for_a_listed_origin() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(only("https://app.example.com", addr)).await;
    let stream = TcpStream::connect(relay).await.unwrap();
    let mut client = handshake_over(stream, relay, Some("https://app.example.com"))
        .await
        .unwrap();
    client
        .write_frame(Frame::binary(Payload::Borrowed(b"hi")))
        .await
        .unwrap();
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = [0u8; 2];
    pg.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hi");
}

#[tokio::test]
async fn lets_a_client_without_an_origin_through_an_empty_list() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(Config {
        origins: Origins::default(),
        ..config(addr)
    })
    .await;
    let stream = TcpStream::connect(relay).await.unwrap();
    handshake_over(stream, relay, None).await.unwrap();
    timeout(WAIT, upstream.accept()).await.unwrap().unwrap();

    let stream = TcpStream::connect(relay).await.unwrap();
    assert!(
        handshake_over(stream, relay, Some("http://localhost:3000"))
            .await
            .is_err()
    );
    assert_untouched(&upstream).await;
}
