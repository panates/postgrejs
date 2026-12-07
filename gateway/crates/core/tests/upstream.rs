//! Several upstreams behind one relay: each login goes to the server that takes its database, a
//! database no server takes is refused as PostgreSQL refuses one that does not exist, and a cancel
//! request reaches the server that holds its backend.

mod common;

use common::{
    SUBPROTOCOL_V1, WAIT, accept, cancel_request, close_code, config, connect, connect_with_protocols, fake_upstream,
    read_messages, read_n, send, server_message, start_relay, startup_message, stays_unconnected,
};
use fastwebsockets::Frame;
use postgrejs_gateway_core::{Config, Upstreams};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

/// Two fake servers: one for `accounting`, one for every other database.
async fn two_upstreams() -> (Config, TcpListener, TcpListener) {
    let (accounting, accounting_addr) = fake_upstream().await;
    let (other, other_addr) = fake_upstream().await;
    let mut upstreams = Upstreams::new();
    upstreams.add(Some("accounting"), accounting_addr).unwrap();
    upstreams.add(None, other_addr).unwrap();
    let config = Config {
        upstreams,
        ..config(String::new())
    };
    (config, accounting, other)
}

#[tokio::test]
async fn sends_each_login_to_the_upstream_of_its_database() {
    let (config, accounting, other) = two_upstreams().await;
    let relay = start_relay(config).await;

    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("accounting"));
    send(&mut client, &startup).await;
    accept(&accounting, &startup).await;
    assert!(stays_unconnected(&other).await);

    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    accept(&other, &startup).await;
    assert!(stays_unconnected(&accounting).await);
}

#[tokio::test]
async fn refuses_a_database_no_upstream_takes_as_postgresql_would() {
    let (accounting, addr) = fake_upstream().await;
    let mut upstreams = Upstreams::new();
    upstreams.add(Some("accounting"), addr).unwrap();
    let relay = start_relay(Config {
        upstreams,
        ..config(String::new())
    })
    .await;
    let mut client = connect(relay).await;
    send(&mut client, &startup_message("alice", Some("shop"))).await;

    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    let error = frame.payload.to_vec();
    assert_eq!(error[0], b'E');
    let fields = String::from_utf8_lossy(&error[5..]).into_owned();
    assert!(fields.contains("C3D000\0"), "{fields:?}");
    assert!(fields.contains("Mdatabase \"shop\" does not exist\0"), "{fields:?}");
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1000);
    assert!(stays_unconnected(&accounting).await);
}

/// The relay learns the backend from `BackendKeyData` at login, and a cancel naming it goes to
/// that backend's server only.
#[tokio::test]
async fn sends_a_cancel_to_the_upstream_of_its_backend() {
    let (config, accounting, other) = two_upstreams().await;
    let relay = start_relay(config).await;

    let (mut client, _) = connect_with_protocols(relay, &[SUBPROTOCOL_V1]).await;
    let startup = startup_message("alice", Some("accounting"));
    send(&mut client, &startup).await;
    let mut pg = accept(&accounting, &startup).await;
    let mut login = server_message(b'R', &0u32.to_be_bytes());
    login.extend(server_message(b'K', &[0, 0, 0x10, 0x92, 0xde, 0xad, 0xbe, 0xef]));
    login.extend(server_message(b'Z', b"I"));
    pg.write_all(&login).await.unwrap();
    read_messages(&mut client, 4).await;

    let mut canceller = connect(relay).await;
    let cancel = cancel_request(4242, 0xdead_beef);
    send(&mut canceller, &cancel).await;
    canceller.write_frame(Frame::close(1000, b"")).await.unwrap();
    let (mut pg, _) = timeout(WAIT, accounting.accept()).await.unwrap().unwrap();
    let mut got = Vec::new();
    timeout(WAIT, pg.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, cancel);
    assert!(stays_unconnected(&other).await);
}

/// A backend this relay has no connection to may be on another proxy behind the same address:
/// every server is asked, and the one that does not know the key ignores it.
#[tokio::test]
async fn sends_a_cancel_it_has_no_record_of_to_every_upstream() {
    let (config, accounting, other) = two_upstreams().await;
    let relay = start_relay(config).await;
    let mut client = connect(relay).await;
    let cancel = cancel_request(7, 1);
    send(&mut client, &cancel).await;

    for upstream in [&accounting, &other] {
        let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
        assert_eq!(read_n(&mut pg, cancel.len()).await, cancel);
    }
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1000);
}
