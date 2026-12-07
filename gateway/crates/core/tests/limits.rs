//! The relay's limits against a fake PostgreSQL: a role over its limit is refused with `53300`
//! before the proxy connects anywhere, and a connection over a rate or over a cap on open
//! connections is dropped before its handshake. Behind a trusted balancer, the limits per address
//! count the client the PROXY protocol or `X-Forwarded-For` names.

mod common;

use std::net::SocketAddr;

use common::{WAIT, config, connect, fake_upstream, handshake_over, read_n, send, startup_message, stays_unconnected};
use fastwebsockets::OpCode;
use postgrejs_gateway_core::client::ClientAddresses;
use postgrejs_gateway_core::limits::Limits;
use postgrejs_gateway_core::session::Sessions;
use postgrejs_gateway_core::{Config, Live, serve_live};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// Starts the relay with `limits`, and returns its address and the handle that changes them.
async fn start(config: Config, limits: Limits) -> (SocketAddr, Live) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let live = Live::new(&config);
    live.set_limits(limits);
    let sessions = Sessions::new(config.sessions);
    tokio::spawn(serve_live(listener, config, sessions, live.clone()));
    (addr, live)
}

/// The fields of an `ErrorResponse` body, by their one-letter code.
fn error_field(body: &[u8], code: u8) -> String {
    body.split(|b| *b == 0)
        .find(|field| field.first() == Some(&code))
        .map(|field| String::from_utf8_lossy(&field[1..]).into_owned())
        .unwrap_or_default()
}

#[tokio::test]
async fn refuses_a_role_over_its_limit_until_one_of_its_connections_ends() {
    let (upstream, addr) = fake_upstream().await;
    let (relay, live) = start(
        config(addr.clone()),
        Limits {
            connections_per_role: Some(1),
            ..Limits::default()
        },
    )
    .await;

    let startup = startup_message("alice", Some("shop"));
    let mut first = connect(relay).await;
    send(&mut first, &startup).await;
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, startup.len()).await, startup);
    assert_eq!(live.limiter().held_by(&addr, "alice"), 1);

    let mut second = connect(relay).await;
    send(&mut second, &startup).await;
    let frame = timeout(WAIT, second.read_frame()).await.unwrap().unwrap();
    assert!(matches!(frame.opcode, OpCode::Binary));
    assert_eq!(frame.payload[0], b'E');
    assert_eq!(error_field(&frame.payload[5..], b'C'), "53300");
    assert_eq!(
        error_field(&frame.payload[5..], b'M'),
        "too many connections for role \"alice\""
    );
    assert!(stays_unconnected(&upstream).await);

    // Another role has its own count.
    let mut bob = connect(relay).await;
    send(&mut bob, &startup_message("bob", Some("shop"))).await;
    let (_bob_pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();

    // PostgreSQL hangs up on the first; its place comes back once the relay has let it go.
    drop(pg);
    let close = timeout(WAIT, first.read_frame()).await.unwrap().unwrap();
    assert!(matches!(close.opcode, OpCode::Close));
    timeout(WAIT, async {
        while live.limiter().held_by(&addr, "alice") > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first connection gives its place back");
    let mut third = connect(relay).await;
    send(&mut third, &startup).await;
    timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
}

#[tokio::test]
async fn drops_connections_from_an_address_over_its_rate() {
    let (_upstream, addr) = fake_upstream().await;
    let (relay, live) = start(
        config(addr),
        Limits {
            handshakes_per_second_per_address: Some(2),
            ..Limits::default()
        },
    )
    .await;
    // A test that ran over a second would see a token come back; the rate is far below that.
    let _a = connect(relay).await;
    let _b = connect(relay).await;
    let stream = TcpStream::connect(relay).await.unwrap();
    let refused = timeout(WAIT, handshake_over(stream, relay, None)).await.unwrap();
    assert!(refused.is_err(), "a third connection within the second was let through");

    // A reload that lifts the limit applies to the next connection.
    live.set_limits(Limits::default());
    let _c = connect(relay).await;
}

/// Whether the relay drops a new connection, retrying for a while when `dropped` is false, as a
/// connection that closed gives its place back only once the relay sees it close.
async fn drops_a_new_connection(relay: SocketAddr, dropped: bool) -> bool {
    for _ in 0..50 {
        let stream = TcpStream::connect(relay).await.unwrap();
        let refused = timeout(WAIT, handshake_over(stream, relay, None))
            .await
            .unwrap()
            .is_err();
        if refused == dropped {
            return refused;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    !dropped
}

#[tokio::test]
async fn caps_the_connections_an_address_holds_open_silent_ones_included() {
    let (_upstream, addr) = fake_upstream().await;
    let (relay, live) = start(
        config(addr),
        Limits {
            connections_per_address: Some(2),
            ..Limits::default()
        },
    )
    .await;
    // One WebSocket and one socket that never sends a byte fill the address's two places.
    let _open = connect(relay).await;
    let silent = TcpStream::connect(relay).await.unwrap();
    assert!(
        drops_a_new_connection(relay, true).await,
        "a third connection was let through"
    );

    // Closing one gives its place back.
    drop(silent);
    assert!(
        !drops_a_new_connection(relay, false).await,
        "the closed socket kept its place"
    );

    // A reload that lifts the cap applies to the next connection.
    live.set_limits(Limits::default());
    let _more: Vec<_> = futures_util::future::join_all((0..3).map(|_| connect(relay))).await;
}

#[tokio::test]
async fn caps_the_connections_open_in_all() {
    let (_upstream, addr) = fake_upstream().await;
    let (relay, live) = start(
        config(addr),
        Limits {
            connections: Some(1),
            ..Limits::default()
        },
    )
    .await;
    let open = connect(relay).await;
    assert!(
        drops_a_new_connection(relay, true).await,
        "a second connection was let through"
    );
    assert!(live.stats().refused_open().1 > 0);
    drop(open);
    assert!(
        !drops_a_new_connection(relay, false).await,
        "the closed connection kept its place"
    );
}

/// A relay that trusts 127.0.0.1 to name its clients, one connection a second from each.
async fn behind_a_balancer(proxy_protocol: bool) -> SocketAddr {
    behind_a_balancer_with(
        proxy_protocol,
        Limits {
            handshakes_per_second_per_address: Some(1),
            ..Limits::default()
        },
    )
    .await
}

/// A relay that trusts 127.0.0.1 to name its clients, with `limits`.
async fn behind_a_balancer_with(proxy_protocol: bool, limits: Limits) -> SocketAddr {
    let (_upstream, addr) = fake_upstream().await;
    let (relay, live) = start(config(addr), limits).await;
    live.set_client_addresses(ClientAddresses {
        trusted_proxies: vec!["127.0.0.1".parse().unwrap()],
        proxy_protocol,
    });
    relay
}

/// The status line the relay answers a WebSocket handshake with, sent after `before` on the
/// connection and with `headers`.
async fn answer(relay: SocketAddr, before: &[u8], headers: &str) -> String {
    answer_kept(relay, before, headers).await.0
}

/// [`answer`], and the connection, kept open.
async fn answer_kept(relay: SocketAddr, before: &[u8], headers: &str) -> (String, TcpStream) {
    let mut stream = TcpStream::connect(relay).await.unwrap();
    stream.write_all(before).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {relay}\r\nUpgrade: websocket\r\nConnection: upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{headers}\r\n"
    );
    // A connection the relay drops may refuse the write as well.
    let _ = stream.write_all(request.as_bytes()).await;
    let mut response = Vec::new();
    let mut byte = [0u8];
    while !response.ends_with(b"\r\n") {
        match timeout(WAIT, stream.read(&mut byte)).await.unwrap() {
            Ok(1) => response.push(byte[0]),
            _ => break,
        }
    }
    (String::from_utf8_lossy(&response).trim_end().to_string(), stream)
}

#[tokio::test]
async fn counts_the_client_a_proxy_protocol_header_names() {
    let relay = behind_a_balancer(true).await;
    let from = |source: &str| format!("PROXY TCP4 {source} 127.0.0.1 51234 443\r\n").into_bytes();
    let switching = "HTTP/1.1 101 Switching Protocols";
    assert_eq!(answer(relay, &from("203.0.113.5"), "").await, switching);
    // Another client behind the same balancer has its own count; the first is over its own.
    assert_eq!(answer(relay, &from("203.0.113.6"), "").await, switching);
    assert_eq!(answer(relay, &from("203.0.113.5"), "").await, "");
    // A connection from the balancer without the header is dropped.
    assert_eq!(answer(relay, b"", "").await, "");
}

#[tokio::test]
async fn counts_the_client_x_forwarded_for_names() {
    let relay = behind_a_balancer(false).await;
    let switching = "HTTP/1.1 101 Switching Protocols";
    let forwarded = |client: &str| format!("X-Forwarded-For: 198.51.100.1, {client}\r\n");
    assert_eq!(answer(relay, b"", &forwarded("203.0.113.5")).await, switching);
    assert_eq!(answer(relay, b"", &forwarded("203.0.113.6")).await, switching);
    assert_eq!(
        answer(relay, b"", &forwarded("203.0.113.5")).await,
        "HTTP/1.1 429 Too Many Requests"
    );
    // A PROXY protocol header from a balancer that is not to send one is not read as one.
    assert_eq!(
        answer(relay, b"PROXY TCP4 203.0.113.7 127.0.0.1 1 2\r\n", "").await,
        "HTTP/1.1 400 Bad Request"
    );
}

#[tokio::test]
async fn caps_the_open_connections_of_each_client_behind_a_balancer() {
    let limits = Limits {
        connections_per_address: Some(1),
        ..Limits::default()
    };
    let switching = "HTTP/1.1 101 Switching Protocols";

    let relay = behind_a_balancer_with(true, limits).await;
    let from = |source: &str| format!("PROXY TCP4 {source} 127.0.0.1 51234 443\r\n").into_bytes();
    let (status, _held) = answer_kept(relay, &from("203.0.113.5"), "").await;
    assert_eq!(status, switching);
    // Every connection comes from the balancer's own address; each client has its own count.
    let (status, _other) = answer_kept(relay, &from("203.0.113.6"), "").await;
    assert_eq!(status, switching);
    assert_eq!(answer(relay, &from("203.0.113.5"), "").await, "");

    let relay = behind_a_balancer_with(false, limits).await;
    let forwarded = |client: &str| format!("X-Forwarded-For: {client}\r\n");
    let (status, _held) = answer_kept(relay, b"", &forwarded("203.0.113.5")).await;
    assert_eq!(status, switching);
    let (status, _other) = answer_kept(relay, b"", &forwarded("203.0.113.6")).await;
    assert_eq!(status, switching);
    assert_eq!(
        answer(relay, b"", &forwarded("203.0.113.5")).await,
        "HTTP/1.1 429 Too Many Requests"
    );
}
