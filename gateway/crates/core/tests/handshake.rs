//! A client that connects and then sends nothing, or too little, is dropped once the handshake
//! timeout runs out: before its HTTP request, after a refused request on a kept-alive connection,
//! and after the WebSocket upgrade, before its first message is whole.

mod common;

use std::time::Duration;

use common::{WAIT, close_code, config, connect, fake_upstream, send, start_relay, stays_unconnected};
use postgrejs_gateway_core::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const SHORT: Duration = Duration::from_millis(300);

fn impatient(upstream: String) -> Config {
    Config {
        handshake_timeout: SHORT,
        ..config(upstream)
    }
}

/// Reads until the relay closes the TCP connection, and returns what it sent before.
async fn until_closed(tcp: &mut TcpStream) -> Vec<u8> {
    let mut got = Vec::new();
    timeout(WAIT, tcp.read_to_end(&mut got)).await.unwrap().unwrap();
    got
}

#[tokio::test]
async fn drops_a_connection_that_sends_no_request() {
    let (_upstream, addr) = fake_upstream().await;
    let relay = start_relay(impatient(addr)).await;
    let mut tcp = TcpStream::connect(relay).await.unwrap();
    assert!(until_closed(&mut tcp).await.is_empty());

    // Half a request line is no better.
    let mut tcp = TcpStream::connect(relay).await.unwrap();
    tcp.write_all(b"GET / HT").await.unwrap();
    until_closed(&mut tcp).await;
}

#[tokio::test]
async fn drops_a_kept_alive_connection_after_a_refused_request() {
    let (_upstream, addr) = fake_upstream().await;
    let relay = start_relay(impatient(addr)).await;
    let mut tcp = TcpStream::connect(relay).await.unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: relay\r\n\r\n").await.unwrap();
    let answer = until_closed(&mut tcp).await;
    assert!(
        answer.starts_with(b"HTTP/1.1 426"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
}

#[tokio::test]
async fn closes_a_websocket_whose_first_message_does_not_arrive() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(impatient(addr)).await;

    // Nothing at all after the upgrade.
    let mut client = connect(relay).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1008);

    // Only the length of a StartupMessage.
    let mut client = connect(relay).await;
    send(&mut client, &64u32.to_be_bytes()).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1008);

    assert!(stays_unconnected(&upstream).await);
}
