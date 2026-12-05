//! Sessions and tokens against a fake PostgreSQL: the token arriving before the first
//! `ReadyForQuery`, a second connection joining with it, a logout, a session ended from outside,
//! and a renewal that waits for the server to finish its message.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    WAIT, close_code, config, connect, connect_with_protocols, fake_upstream, read_messages, read_n, send,
    server_message, startup_message, stays_unconnected,
};
use fastwebsockets::Frame;
use postgrejs_gateway_core::session::{Sessions, Settings};
use postgrejs_gateway_core::{
    CLOSE_LOGOUT, CLOSE_POLICY_VIOLATION, CLOSE_SESSION_ENDED, Config, SUBPROTOCOL, TOKEN_PARAMETER, serve_with,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// A relay with sessions the test can look into, and the fake PostgreSQL behind it.
async fn start(settings: Settings) -> (std::net::SocketAddr, Arc<Sessions>, TcpListener) {
    let (upstream, addr) = fake_upstream().await;
    let sessions = Sessions::new(settings);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    let config = Config {
        sessions: settings,
        ..config(addr)
    };
    tokio::spawn(serve_with(listener, config, sessions.clone()));
    (relay, sessions, upstream)
}

/// What PostgreSQL sends for a successful login, up to and including `ReadyForQuery`.
fn login_ok() -> Vec<u8> {
    let mut reply = server_message(b'R', &0u32.to_be_bytes());
    reply.extend(server_message(b'S', b"server_version\x0018\x00"));
    reply.extend(server_message(b'K', &[0; 8]));
    reply.extend(server_message(b'Z', b"I"));
    reply
}

/// Accepts the relay's connection and reads the startup message it passes on.
async fn accept(upstream: &TcpListener, startup: &[u8]) -> TcpStream {
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    assert_eq!(read_n(&mut pg, startup.len()).await, startup);
    pg
}

/// The token in a `ParameterStatus` body, if it is the relay's.
fn token_of(body: &[u8]) -> Option<String> {
    let name = format!("{TOKEN_PARAMETER}\0");
    let rest = body.strip_prefix(name.as_bytes())?;
    Some(String::from_utf8(rest.strip_suffix(b"\0")?.to_vec()).unwrap())
}

/// Logs in as alice to shop over a new connection and returns it, its backend and its token.
async fn log_in(
    relay: std::net::SocketAddr,
    upstream: &TcpListener,
    protocols: &[&str],
) -> (common::Client, TcpStream, String) {
    let (mut client, _) = connect_with_protocols(relay, protocols).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(upstream, &startup).await;
    pg.write_all(&login_ok()).await.unwrap();
    let messages = read_messages(&mut client, 5).await;
    let token = token_of(&messages[3].1).expect("the token comes fourth");
    (client, pg, token)
}

#[tokio::test]
async fn hands_out_a_token_just_before_the_first_ready_for_query() {
    let (relay, sessions, upstream) = start(Settings::default()).await;
    let (mut client, _) = connect_with_protocols(relay, &[SUBPROTOCOL]).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    // Byte by byte, so `ReadyForQuery` arrives cut across reads.
    for b in login_ok() {
        pg.write_all(&[b]).await.unwrap();
        pg.flush().await.unwrap();
    }
    let messages = read_messages(&mut client, 5).await;
    let kinds: Vec<u8> = messages.iter().map(|(k, _)| *k).collect();
    assert_eq!(kinds, b"RSKSZ");
    let token = token_of(&messages[3].1).unwrap();
    let claims = sessions.check(&token).unwrap();
    assert_eq!((claims.sub.as_str(), claims.aud.as_str()), ("alice", "shop"));
    assert_eq!(claims.exp - claims.iat, 600);
}

#[tokio::test]
async fn gives_no_token_to_a_login_that_fails_after_authentication() {
    let (relay, sessions, upstream) = start(Settings::default()).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("gone"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    let mut reply = server_message(b'R', &0u32.to_be_bytes());
    reply.extend(server_message(b'E', b"SFATAL\x00C3D000\x00\x00"));
    pg.write_all(&reply).await.unwrap();
    drop(pg);
    let messages = read_messages(&mut client, 2).await;
    assert_eq!(messages.iter().map(|(k, _)| *k).collect::<Vec<_>>(), b"RE");
    assert!(sessions.is_empty());
}

#[tokio::test]
async fn lets_a_second_connection_join_with_the_token() {
    let (relay, sessions, upstream) = start(Settings::default()).await;
    let (_first, _pg1, token) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;
    let sid = sessions.check(&token).unwrap().sid;

    let presented = format!("postgrejs.token.{token}");
    let (mut second, chosen) = connect_with_protocols(relay, &[SUBPROTOCOL, &presented]).await;
    assert_eq!(chosen.as_deref(), Some(SUBPROTOCOL));
    let startup = startup_message("alice", Some("shop"));
    send(&mut second, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    pg.write_all(&login_ok()).await.unwrap();
    let messages = read_messages(&mut second, 5).await;
    let renewed = token_of(&messages[3].1).unwrap();
    assert_eq!(sessions.check(&renewed).unwrap().sid, sid);
    assert_eq!(sessions.len(), 1);
}

#[tokio::test]
async fn refuses_a_token_for_another_role_before_postgresql_sees_it() {
    let (relay, _sessions, upstream) = start(Settings::default()).await;
    let (_first, _pg, token) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;

    let presented = format!("postgrejs.token.{token}");
    let (mut client, _) = connect_with_protocols(relay, &[SUBPROTOCOL, &presented]).await;
    send(&mut client, &startup_message("postgres", Some("shop"))).await;
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_POLICY_VIOLATION);
    assert!(stays_unconnected(&upstream).await);
}

#[tokio::test]
async fn refuses_a_token_of_an_ended_session_with_4003() {
    let (relay, sessions, upstream) = start(Settings::default()).await;
    let (_first, _pg, token) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;
    sessions.end(&sessions.check(&token).unwrap().sid);

    for presented in [
        format!("postgrejs.token.{token}"),
        "postgrejs.token.not-a-token".to_string(),
    ] {
        let (mut client, _) = connect_with_protocols(relay, &[SUBPROTOCOL, &presented]).await;
        send(&mut client, &startup_message("alice", Some("shop"))).await;
        let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
        assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
    }
    assert!(stays_unconnected(&upstream).await);
}

#[tokio::test]
async fn logs_out_every_connection_of_the_session_on_4001() {
    let (relay, sessions, upstream) = start(Settings::default()).await;
    let (mut first, _pg1, token) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;
    let presented = format!("postgrejs.token.{token}");
    let (mut second, _pg2, _) = log_in(relay, &upstream, &[SUBPROTOCOL, &presented]).await;
    assert_eq!(sessions.len(), 1);

    first.write_frame(Frame::close(CLOSE_LOGOUT, b"")).await.unwrap();
    let frame = timeout(WAIT, second.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
    assert!(sessions.is_empty());
}

#[tokio::test]
async fn closes_live_connections_when_the_session_is_ended_elsewhere() {
    let (relay, sessions, upstream) = start(Settings::default()).await;
    let (mut client, mut pg, token) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;
    sessions.end(&sessions.check(&token).unwrap().sid);
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
    // And the backend is let go.
    let mut rest = Vec::new();
    let read = timeout(WAIT, tokio::io::AsyncReadExt::read_to_end(&mut pg, &mut rest)).await;
    assert!(read.unwrap().is_ok());
}

#[tokio::test]
async fn renews_the_token_on_an_idle_connection() {
    let settings = Settings {
        token_renewal: Duration::from_millis(300),
        ..Settings::default()
    };
    let (relay, sessions, upstream) = start(settings).await;
    let (mut client, _pg, token) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;
    let messages = read_messages(&mut client, 1).await;
    let renewed = token_of(&messages[0].1).unwrap();
    assert_eq!(
        sessions.check(&renewed).unwrap().sid,
        sessions.check(&token).unwrap().sid
    );
}

/// A renewal that falls due in the middle of a server message waits for its end.
#[tokio::test]
async fn renews_only_between_two_server_messages() {
    let settings = Settings {
        token_renewal: Duration::from_millis(300),
        ..Settings::default()
    };
    let (relay, _sessions, upstream) = start(settings).await;
    let (mut client, mut pg, _) = log_in(relay, &upstream, &[SUBPROTOCOL]).await;
    let row = server_message(b'D', b"\x00\x01\x00\x00\x00\x01x");
    pg.write_all(&row[..4]).await.unwrap();
    pg.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    pg.write_all(&row[4..]).await.unwrap();
    let messages = read_messages(&mut client, 2).await;
    assert_eq!(messages[0], (b'D', row[5..].to_vec()));
    assert!(token_of(&messages[1].1).is_some());
}
