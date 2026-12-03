//! The relay against a fake PostgreSQL: a TCP listener the test drives by hand, so every edge -
//! a close right behind the last frame, a hang-up, a text frame - happens when the test says,
//! not when a real server's timing allows.

mod common;

use std::time::Duration;

use common::{WAIT, close_code, config, connect, fake_upstream, start_relay, status_line};
use fastwebsockets::{Frame, OpCode, Payload};
use postgrejs_gateway_core::{CLOSE_INTERNAL_ERROR, CLOSE_UNSUPPORTED_DATA};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

#[tokio::test]
async fn relays_bytes_both_ways_as_binary_frames() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    client
        .write_frame(Frame::binary(Payload::Borrowed(b"hello")))
        .await
        .unwrap();
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = [0u8; 5];
    pg.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello");

    pg.write_all(b"world").await.unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert!(matches!(frame.opcode, OpCode::Binary));
    assert_eq!(&frame.payload[..], b"world");
}

/// A cancel request is one frame and a close right behind it. Everything sent before the close
/// must reach PostgreSQL, and only then the end of the stream.
#[tokio::test]
async fn delivers_everything_sent_before_a_close() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    let payload: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
    // On a task of its own: a megabyte is more than the socket buffers between here and an
    // upstream nobody has accepted yet can hold.
    let sent = payload.clone();
    let writer = tokio::spawn(async move {
        for chunk in sent.chunks(16 * 1024) {
            client
                .write_frame(Frame::binary(Payload::Borrowed(chunk)))
                .await
                .unwrap();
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

    // PostgreSQL saw nothing of it, only the end of the stream.
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = Vec::new();
    timeout(WAIT, pg.read_to_end(&mut got)).await.unwrap().unwrap();
    assert!(got.is_empty());
}

#[tokio::test]
async fn closes_the_websocket_when_upstream_hangs_up() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;

    client
        .write_frame(Frame::binary(Payload::Borrowed(b"x")))
        .await
        .unwrap();
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    // Read first: a socket closed with unread bytes resets the connection instead of ending it.
    let mut got = [0u8; 1];
    pg.read_exact(&mut got).await.unwrap();
    pg.write_all(b"bye").await.unwrap();
    drop(pg);

    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(&frame.payload[..], b"bye");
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
