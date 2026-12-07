//! The relay against a fake PostgreSQL: a TCP listener the test drives by hand, so every edge -
//! a first message cut across frames, a close right behind the last frame, a hang-up, a text
//! frame - happens when the test says, not when a real server's timing allows.

mod common;

use std::time::Duration;

use common::{
    WAIT, cancel_request, close_code, config, connect, fake_upstream, read_n, send, server_message, start_relay,
    startup_message, status_line, stays_unconnected,
};
use fastwebsockets::{Frame, OpCode, Payload};
use postgrejs_gateway_core::wire::{SESSION_PARAMETER, TICKET_PARAMETER};
use postgrejs_gateway_core::{CLOSE_INTERNAL_ERROR, CLOSE_PROTOCOL_ERROR, CLOSE_UNSUPPORTED_DATA};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

#[tokio::test]
async fn relays_bytes_both_ways_as_binary_frames() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, startup.len()).await, startup);

    let ok = server_message(b'R', &0u32.to_be_bytes());
    pg.write_all(&ok).await.unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert!(matches!(frame.opcode, OpCode::Binary));
    assert_eq!(&frame.payload[..], &ok[..]);
}

/// The relay waits for the whole first message, however the client cuts it into frames, and
/// passes it on unchanged together with whatever came behind it in the same frame.
#[tokio::test]
async fn reassembles_the_first_message_from_any_frames() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let mut stream = startup_message("alice", None);
    stream.extend_from_slice(b"Q\0\0\0\rselect 1\0");
    send(&mut client, &stream[..3]).await;
    send(&mut client, &stream[3..10]).await;
    assert!(stays_unconnected(&upstream).await);
    send(&mut client, &stream[10..]).await;

    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, stream.len()).await, stream);
}

/// PostgreSQL never sees an `SSLRequest`: the relay answers `N` itself and waits for the
/// `StartupMessage` that follows.
#[tokio::test]
async fn declines_an_ssl_request_itself() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let mut ssl_request = 8u32.to_be_bytes().to_vec();
    ssl_request.extend_from_slice(&80_877_103u32.to_be_bytes());
    send(&mut client, &ssl_request).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(&frame.payload[..], b"N");
    assert!(stays_unconnected(&upstream).await);

    let startup = startup_message("alice", None);
    send(&mut client, &startup).await;
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, startup.len()).await, startup);
}

#[tokio::test]
async fn closes_with_1002_on_a_malformed_first_message() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    // Protocol 2.0, which PostgreSQL has not spoken since version 14.
    let mut old = 8u32.to_be_bytes().to_vec();
    old.extend_from_slice(&131_072u32.to_be_bytes());
    send(&mut client, &old).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_PROTOCOL_ERROR);
    assert!(stays_unconnected(&upstream).await);
}

/// Only the proxy may give a login a ticket: a client that names the parameter itself would pick
/// its own.
#[tokio::test]
async fn closes_with_1002_on_a_ticket_the_client_sent() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    for name in [TICKET_PARAMETER, SESSION_PARAMETER] {
        let mut client = connect(relay).await;
        let mut startup = startup_message("alice", Some("shop"));
        startup.pop();
        startup.extend_from_slice(format!("{name}\0chosen\0\0").as_bytes());
        let len = (startup.len() as u32).to_be_bytes();
        startup[..4].copy_from_slice(&len);
        send(&mut client, &startup).await;
        let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
        assert_eq!(close_code(&frame), CLOSE_PROTOCOL_ERROR);
    }
    assert!(stays_unconnected(&upstream).await);
}

#[tokio::test]
async fn never_connects_for_a_client_that_closes_first() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    client.write_frame(Frame::close(1000, b"")).await.unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1000);
    assert!(stays_unconnected(&upstream).await);
}

/// A cancel request is one frame and a close right behind it. It reaches PostgreSQL untouched,
/// and only then the end of the stream.
#[tokio::test]
async fn passes_a_cancel_request_through() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let cancel = cancel_request(4242, 0xdead_beef);
    send(&mut client, &cancel).await;
    client.write_frame(Frame::close(1000, b"")).await.unwrap();

    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = Vec::new();
    timeout(WAIT, pg.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, cancel);
}

/// Everything sent before a close must reach PostgreSQL, and only then the end of the stream.
#[tokio::test]
async fn delivers_everything_sent_before_a_close() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let mut payload = startup_message("alice", None);
    payload.extend((0..1_000_000u32).map(|i| i as u8));
    // On a task of its own: a megabyte is more than the socket buffers between here and an
    // upstream nobody has accepted yet can hold.
    let sent = payload.clone();
    let writer = tokio::spawn(async move {
        for chunk in sent.chunks(16 * 1024) {
            send(&mut client, chunk).await;
        }
        client.write_frame(Frame::close(1000, b"")).await.unwrap();
        client
    });

    // Accepted late on purpose: the relay has started relaying into the backlog by now.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = Vec::new();
    timeout(WAIT, pg.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got.len(), payload.len());
    assert!(got == payload);
    drop(writer.await.unwrap());
}

#[tokio::test]
async fn closes_with_1003_on_a_text_frame() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    client
        .write_frame(Frame::text(Payload::Borrowed(b"select 1")))
        .await
        .unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_UNSUPPORTED_DATA);
    // PostgreSQL saw nothing of it.
    assert!(stays_unconnected(&upstream).await);
}

#[tokio::test]
async fn closes_with_1003_on_a_text_frame_after_the_startup() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let startup = startup_message("alice", None);
    send(&mut client, &startup).await;
    client
        .write_frame(Frame::text(Payload::Borrowed(b"select 1")))
        .await
        .unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_UNSUPPORTED_DATA);

    // PostgreSQL saw the startup message and then the end of the stream, nothing of the text.
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = Vec::new();
    timeout(WAIT, pg.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, startup);
}

#[tokio::test]
async fn closes_the_websocket_when_upstream_hangs_up() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let startup = startup_message("alice", None);
    send(&mut client, &startup).await;
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    // Read first: a socket closed with unread bytes resets the connection instead of ending it.
    read_n(&mut pg, startup.len()).await;
    let error = server_message(b'E', b"SFATAL\0\0");
    pg.write_all(&error).await.unwrap();
    drop(pg);

    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(&frame.payload[..], &error[..]);
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1000);
}

#[tokio::test]
async fn closes_with_1011_when_upstream_is_unreachable() {
    // A port that was free a moment ago and has nothing listening on it now.
    let (listener, addr) = fake_upstream().await;
    drop(listener);
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    send(&mut client, &startup_message("alice", None)).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_INTERNAL_ERROR);
}

#[tokio::test]
async fn answers_a_plain_request_with_426() {
    let (_upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let status = status_line(relay, &format!("GET / HTTP/1.1\r\nHost: {relay}")).await;
    assert!(status.starts_with("HTTP/1.1 426"), "{status}");
}
