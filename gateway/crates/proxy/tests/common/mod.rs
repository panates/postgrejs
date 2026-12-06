//! What the binary's tests share: the built proxy started on a free port, a WebSocket client of
//! it, and the few PostgreSQL messages the tests send or answer with.

// Each test file uses its own part of this module.
#![allow(dead_code)]

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use bytes::Bytes;
use fastwebsockets::{WebSocket, handshake};
use http_body_util::Empty;
use hyper::Request;
use hyper::header::{CONNECTION, HOST, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::time::timeout;

pub const WAIT: Duration = Duration::from_secs(10);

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

/// A running proxy, its address, and its standard output after the line that gave the address,
/// and its standard error.
pub struct Proxy {
    pub child: Child,
    pub addr: String,
    pub stdout: Lines<BufReader<ChildStdout>>,
    pub stderr: Lines<BufReader<ChildStderr>>,
}

/// The proxy binary, without the `PGGATEWAY_*` variables of the environment the tests run
/// in, which it would otherwise read as options.
pub fn gateway() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_postgrejs-gateway"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("PGGATEWAY_") {
            command.env_remove(name);
        }
    }
    command
}

impl Proxy {
    pub async fn start(upstream: &str) -> Self {
        let mut command = gateway();
        command.args(["--listen", "127.0.0.1:0", "--upstream", upstream]);
        Self::spawn(command).await
    }

    pub async fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = timeout(WAIT, stdout.next_line()).await.unwrap().unwrap().unwrap();
        let addr = line
            .strip_prefix("listening on ws://")
            .or_else(|| line.strip_prefix("listening on wss://"))
            .unwrap()
            .to_string();
        let stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        Proxy {
            child,
            addr,
            stdout,
            stderr,
        }
    }

    pub async fn connect(&self) -> WebSocket<TokioIo<Upgraded>> {
        self.try_connect(None).await.unwrap()
    }

    /// Opens a WebSocket, sending `origin` as the `Origin` header when given.
    pub async fn try_connect(
        &self,
        origin: Option<&str>,
    ) -> Result<WebSocket<TokioIo<Upgraded>>, fastwebsockets::WebSocketError> {
        let stream = TcpStream::connect(&self.addr).await.unwrap();
        let mut req = Request::builder()
            .method("GET")
            .uri(format!("http://{}/", self.addr))
            .header(HOST, &self.addr)
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "upgrade")
            .header("Sec-WebSocket-Key", handshake::generate_key())
            .header("Sec-WebSocket-Version", "13");
        if let Some(origin) = origin {
            req = req.header("Origin", origin);
        }
        let req = req.body(Empty::<Bytes>::new()).unwrap();
        handshake::client(&SpawnExecutor, req, stream).await.map(|(ws, _)| ws)
    }

    /// The next line on standard error about a connection, other than its opening or closing.
    pub async fn next_event(&mut self) -> String {
        loop {
            let line = timeout(WAIT, self.stderr.next_line()).await.unwrap().unwrap().unwrap();
            if line.starts_with("connection ") && !line.contains(" opened from ") && !line.contains(" closed") {
                return line;
            }
        }
    }
}

pub fn startup_message(user: &str, database: &str) -> Vec<u8> {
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

pub fn server_message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut msg = vec![kind];
    msg.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    msg.extend_from_slice(body);
    msg
}
