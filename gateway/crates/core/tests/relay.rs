//! The relay against a fake PostgreSQL: a TCP listener the test drives by hand, so every edge -
//! a close right behind the last frame, a hang-up, a text frame - happens when the test says,
//! not when a real server's timing allows.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{Frame, OpCode, Payload, WebSocket, handshake};
use http_body_util::Empty;
use hyper::Request;
use hyper::header::{CONNECTION, HOST, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use postgrejs_gateway_core::{CLOSE_INTERNAL_ERROR, CLOSE_UNSUPPORTED_DATA, Config, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

type Client = WebSocket<TokioIo<Upgraded>>;

const WAIT: Duration = Duration::from_secs(5);

struct SpawnExecutor;

impl<F> hyper::rt::Executor<F> for SpawnExecutor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, fut: F) {
        tokio::spawn(fut);
    }
}

/// Starts the relay on a free port, pointed at `upstream`.
async fn start_relay(upstream: String) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, Config { upstream }));
    addr
}

/// A listener standing in for PostgreSQL, and its address.
async fn fake_upstream() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

async fn connect(relay: SocketAddr) -> Client {
    let stream = TcpStream::connect(relay).await.unwrap();
    let req = Request::builder()
        .method("GET")
        .uri(format!("http://{relay}/"))
        .header(HOST, relay.to_string())
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "upgrade")
        .header("Sec-WebSocket-Key", handshake::generate_key())
        .header("Sec-WebSocket-Version", "13")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let (ws, _) = handshake::client(&SpawnExecutor, req, stream).await.unwrap();
    ws
}

/// The close code of a close frame.
fn close_code(frame: &Frame<'_>) -> u16 {
    assert!(
        matches!(frame.opcode, OpCode::Close),
        "expected a close frame, got {:?}",
        frame.opcode
    );
    u16::from_be_bytes([frame.payload[0], frame.payload[1]])
}

#[tokio::test]
async fn relays_bytes_both_ways_as_binary_frames() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(addr).await;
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
    let relay = start_relay(addr).await;
    let mut client = connect(relay).await;

    let payload: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
    /* On a task of its own: a megabyte is more than the socket buffers between here and an
    upstream nobody has accepted yet can hold. */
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
    let relay = start_relay(addr).await;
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
    let relay = start_relay(addr).await;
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
    let relay = start_relay(addr).await;
    let mut client = connect(relay).await;

    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_INTERNAL_ERROR);
}

#[tokio::test]
async fn answers_a_plain_request_with_426() {
    let (_upstream, addr) = fake_upstream().await;
    let relay = start_relay(addr).await;
    let mut stream = TcpStream::connect(relay).await.unwrap();
    stream
        .write_all(format!("GET / HTTP/1.1\r\nHost: {relay}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    timeout(WAIT, stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 426"), "{response}");
}
