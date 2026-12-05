//! The built `postgrejs-gateway` binary, read the way an operator reads it: one line per session
//! event on standard error. These tests check the login lines against a fake PostgreSQL and, when
//! `POSTGREJS_GATEWAY_TEST_PG` names one as `host:port`, against a real server that lets the
//! `postgres` role in without a password (the local Docker setup and CI's both do).

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{Frame, Payload, WebSocket, handshake};
use http_body_util::Empty;
use hyper::Request;
use hyper::header::{CONNECTION, HOST, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStderr, Command};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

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

/// A running proxy, its address and its standard error.
struct Proxy {
    _child: Child,
    addr: String,
    stderr: Lines<BufReader<ChildStderr>>,
}

impl Proxy {
    async fn start(upstream: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_postgrejs-gateway"))
            .args(["--listen", "127.0.0.1:0", "--upstream", upstream])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = timeout(WAIT, stdout.next_line()).await.unwrap().unwrap().unwrap();
        let addr = line.strip_prefix("listening on ws://").unwrap().to_string();
        let stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        Proxy {
            _child: child,
            addr,
            stderr,
        }
    }

    async fn connect(&self) -> WebSocket<TokioIo<Upgraded>> {
        let stream = TcpStream::connect(&self.addr).await.unwrap();
        let req = Request::builder()
            .method("GET")
            .uri(format!("http://{}/", self.addr))
            .header(HOST, &self.addr)
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "upgrade")
            .header("Sec-WebSocket-Key", handshake::generate_key())
            .header("Sec-WebSocket-Version", "13")
            .body(Empty::<Bytes>::new())
            .unwrap();
        handshake::client(&SpawnExecutor, req, stream).await.unwrap().0
    }

    /// The next line on standard error about a connection, other than its opening or closing.
    async fn next_event(&mut self) -> String {
        loop {
            let line = timeout(WAIT, self.stderr.next_line()).await.unwrap().unwrap().unwrap();
            if line.starts_with("connection ") && !line.contains(" opened from ") && !line.contains(" closed") {
                return line;
            }
        }
    }
}

fn startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = 196_608u32.to_be_bytes().to_vec();
    for (k, v) in [("user", user), ("database", database)] {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    msg.extend(body);
    msg
}

fn server_message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = vec![kind];
    msg.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    msg.extend_from_slice(body);
    msg
}

/// Sends a `StartupMessage` through the proxy, has the fake PostgreSQL answer it with `reply`,
/// and returns the event the proxy logs.
async fn login_against_fake(user: &str, database: &str, reply: &[u8]) -> String {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut proxy = Proxy::start(&upstream.local_addr().unwrap().to_string()).await;
    let mut client = proxy.connect().await;
    let startup = startup_message(user, database);
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = vec![0u8; startup.len()];
    pg.read_exact(&mut got).await.unwrap();
    // Byte by byte, so the proxy sees the messages cut at every point.
    for b in reply {
        pg.write_all(&[*b]).await.unwrap();
        pg.flush().await.unwrap();
    }
    proxy.next_event().await
}

#[tokio::test]
async fn logs_a_login_the_server_accepts() {
    let mut reply = server_message(b'R', &10u32.to_be_bytes());
    reply.extend(server_message(b'R', &12u32.to_be_bytes()));
    reply.extend(server_message(b'R', &0u32.to_be_bytes()));
    reply.extend(server_message(b'S', b"server_version\x0018\x00"));
    reply.extend(server_message(b'K', &[0; 8]));
    reply.extend(server_message(b'Z', b"I"));
    let event = login_against_fake("alice", "shop", &reply).await;
    assert!(
        event.starts_with("connection 1 logged in as alice to shop, session "),
        "{event}"
    );
}

#[tokio::test]
async fn logs_a_login_the_server_refuses() {
    let mut reply = server_message(b'R', &10u32.to_be_bytes());
    reply.extend(server_message(b'E', b"SFATAL\x00C28P01\x00\x00"));
    let event = login_against_fake("alice", "shop", &reply).await;
    assert_eq!(event, "connection 1 login as alice to shop failed");
}

/// PostgreSQL checks the database, `NOLOGIN` and `VALID UNTIL` only after `AuthenticationOk`.
#[tokio::test]
async fn logs_a_login_refused_after_authentication() {
    let mut reply = server_message(b'R', &0u32.to_be_bytes());
    reply.extend(server_message(b'E', b"SFATAL\x00C3D000\x00\x00"));
    let event = login_against_fake("alice", "shop", &reply).await;
    assert_eq!(event, "connection 1 login as alice to shop failed");
}

#[tokio::test]
async fn logs_a_cancel_request() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut proxy = Proxy::start(&upstream.local_addr().unwrap().to_string()).await;
    let mut client = proxy.connect().await;
    let mut cancel = 16u32.to_be_bytes().to_vec();
    cancel.extend_from_slice(&80_877_102u32.to_be_bytes());
    cancel.extend_from_slice(&[0; 8]);
    client
        .write_frame(Frame::binary(Payload::Borrowed(&cancel)))
        .await
        .unwrap();
    assert_eq!(proxy.next_event().await, "connection 1 is a cancel request");
}

/// The same two outcomes from a real PostgreSQL.
#[tokio::test]
async fn logs_logins_against_a_real_server() {
    let Ok(pg) = std::env::var("POSTGREJS_GATEWAY_TEST_PG") else {
        eprintln!("skipped: POSTGREJS_GATEWAY_TEST_PG is not set");
        return;
    };
    let mut proxy = Proxy::start(&pg).await;

    let mut client = proxy.connect().await;
    let startup = startup_message("postgres", "postgres");
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    let event = proxy.next_event().await;
    assert!(
        event.starts_with("connection 1 logged in as postgres to postgres, session "),
        "{event}"
    );
    // The token comes as the last message before `ReadyForQuery`.
    let mut stream = Vec::new();
    while !stream.ends_with(b"Z\x00\x00\x00\x05I") {
        let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
        stream.extend_from_slice(&frame.payload);
    }
    let before_ready = &stream[..stream.len() - 6];
    let marker = b"postgrejs.gateway_token\x00";
    let at = before_ready
        .windows(marker.len())
        .rposition(|w| w == marker)
        .expect("the token");
    // A ParameterStatus header right before the name, and nothing after its value.
    assert_eq!(before_ready[at - 5], b'S');
    let len = u32::from_be_bytes(before_ready[at - 4..at].try_into().unwrap()) as usize;
    assert_eq!(at - 5 + 1 + len, before_ready.len());
    drop(client);

    let mut client = proxy.connect().await;
    let startup = startup_message("postgres", "postgrejs_gateway_no_such_database");
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    assert_eq!(
        proxy.next_event().await,
        "connection 2 login as postgres to postgrejs_gateway_no_such_database failed"
    );
}

/// A state database that cannot be reached stops the proxy at startup, rather than leaving it to
/// fail every login.
#[tokio::test]
async fn exits_when_the_state_database_is_unreachable() {
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    let output = Command::new(env!("CARGO_BIN_EXE_postgrejs-gateway"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--upstream",
            "127.0.0.1:1",
            "--state-url",
            &format!("postgres://postgres@{addr}/state"),
        ])
        .output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--state-url: "), "{stderr}");
}

#[tokio::test]
async fn exits_on_a_monitor_url_that_is_not_one() {
    let output = Command::new(env!("CARGO_BIN_EXE_postgrejs-gateway"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--upstream",
            "127.0.0.1:1",
            "--monitor-url",
            "postgres://host:notaport/db",
        ])
        .output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--monitor-url: "), "{stderr}");
}
