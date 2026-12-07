//! The metrics endpoint with a source the test controls, and the relay's counts as a login
//! goes through it.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{WAIT, config, fake_upstream, log_in};
use postgrejs_gateway_core::metrics::{CONTENT_TYPE, Exposition, Kind, Source, serve};
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::{Live, serve_live};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

struct Fake {
    ready: AtomicBool,
}

impl Source for Fake {
    fn render(&self, out: &mut Exposition) {
        out.family("fake_up", Kind::Gauge, "Up.").sample(&[], 1);
    }

    async fn ready(&self) -> Result<(), String> {
        match self.ready.load(Ordering::Relaxed) {
            true => Ok(()),
            false => Err("not yet".to_string()),
        }
    }
}

/// The whole response to `method path` at `addr`.
async fn request(addr: &str, method: &str, path: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(WAIT, stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn answers_each_path() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let fake = Arc::new(Fake {
        ready: AtomicBool::new(false),
    });
    tokio::spawn(serve(listener, fake.clone()));

    let metrics = request(&addr, "GET", "/metrics").await;
    assert!(metrics.starts_with("HTTP/1.1 200 "), "{metrics}");
    assert!(
        metrics.contains(&format!("content-type: {CONTENT_TYPE}\r\n")),
        "{metrics}"
    );
    assert!(
        metrics.ends_with("\r\n\r\n# HELP fake_up Up.\n# TYPE fake_up gauge\nfake_up 1\n"),
        "{metrics}"
    );

    let not_ready = request(&addr, "GET", "/readyz").await;
    assert!(not_ready.starts_with("HTTP/1.1 503 "), "{not_ready}");
    assert!(not_ready.ends_with("\r\n\r\nnot yet\n"), "{not_ready}");
    fake.ready.store(true, Ordering::Relaxed);
    assert!(request(&addr, "GET", "/readyz").await.starts_with("HTTP/1.1 200 "));

    assert!(request(&addr, "GET", "/healthz").await.ends_with("\r\n\r\nok\n"));
    assert!(request(&addr, "POST", "/metrics").await.starts_with("HTTP/1.1 405 "));
    assert!(request(&addr, "GET", "/other").await.starts_with("HTTP/1.1 404 "));
}

/// A login counts as an open connection until it closes, and its bytes both ways.
#[tokio::test]
async fn counts_a_connection_and_its_bytes() {
    let (upstream, upstream_addr) = fake_upstream().await;
    let config = config(upstream_addr);
    let live = Live::new(&config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    let sessions = Sessions::new(config.sessions);
    tokio::spawn(serve_live(listener, config, sessions, live.clone()));

    let (client, pg, token) = log_in(relay, &upstream, &[common::SUBPROTOCOL_V1]).await;
    let stats = live.stats();
    assert_eq!(stats.open(), 1);
    assert_eq!(
        stats.to_server(),
        common::startup_message("alice", Some("shop")).len() as u64
    );
    // What the fake server sent, and the token's ParameterStatus before its ReadyForQuery.
    let token_message = 1 + 4 + "postgrejs.gateway_token".len() + 1 + token.len() + 1;
    assert_eq!(stats.to_client(), (common::login_ok().len() + token_message) as u64);

    drop(client);
    drop(pg);
    timeout(WAIT, async {
        while stats.open() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
