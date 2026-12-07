//! A login the server lets in without asking for a password is refused, unless the relay allows
//! it: through an agent on the database host, or to a server that trusts the proxy's address, it
//! would let anyone in as any role.

mod common;

use common::{
    WAIT, accept, close_code, config, connect, fake_upstream, login_ok, read_messages, read_n, send, server_message,
    start_relay, startup_message,
};
use postgrejs_gateway_core::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

fn strict(upstream: String) -> Config {
    Config {
        allow_passwordless: false,
        ..config(upstream)
    }
}

/// The fields of an `ErrorResponse` body, by their one-letter codes.
fn field(body: &[u8], code: u8) -> String {
    body.split(|&b| b == 0)
        .find(|f| f.first() == Some(&code))
        .map(|f| String::from_utf8(f[1..].to_vec()).unwrap())
        .unwrap()
}

#[tokio::test]
async fn refuses_a_login_the_server_lets_in_without_a_password() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(strict(addr)).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    pg.write_all(&login_ok()).await.unwrap();

    // The client sees none of the server's messages, only the refusal.
    let messages = read_messages(&mut client, 1).await;
    assert_eq!(messages[0].0, b'E');
    assert_eq!(field(&messages[0].1, b'C'), "28000");
    assert_eq!(field(&messages[0].1, b'M'), "login refused for role \"alice\"");
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1000);

    // Once the client is gone, so is the server connection.
    drop(client);
    let mut rest = Vec::new();
    timeout(WAIT, pg.read_to_end(&mut rest)).await.unwrap().unwrap();
    assert!(rest.is_empty());
}

#[tokio::test]
async fn relays_a_login_that_asks_for_a_password() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(strict(addr)).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;

    // A NegotiateProtocolVersion first, and the request cut in two: the relay waits for the code.
    let negotiate = server_message(b'v', &[0, 3, 0, 0, 0, 0, 0, 0]);
    let cleartext = server_message(b'R', &3u32.to_be_bytes());
    pg.write_all(&negotiate).await.unwrap();
    pg.write_all(&cleartext[..6]).await.unwrap();
    pg.flush().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    pg.write_all(&cleartext[6..]).await.unwrap();
    let messages = read_messages(&mut client, 2).await;
    assert_eq!(messages[0], (b'v', negotiate[5..].to_vec()));
    assert_eq!(messages[1], (b'R', 3u32.to_be_bytes().to_vec()));

    let password = server_message(b'p', b"secret\0");
    send(&mut client, &password).await;
    assert_eq!(read_n(&mut pg, password.len()).await, password);
    pg.write_all(&login_ok()).await.unwrap();
    // AuthenticationOk, ParameterStatus, BackendKeyData, the token, ReadyForQuery.
    let messages = read_messages(&mut client, 5).await;
    assert_eq!(messages[0], (b'R', 0u32.to_be_bytes().to_vec()));
    assert_eq!(messages[4], (b'Z', b"I".to_vec()));
}

#[tokio::test]
async fn relays_the_server_s_refusal_of_a_login() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(strict(addr)).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    let error = server_message(b'E', b"SFATAL\0C28000\0Mno pg_hba.conf entry\0\0");
    pg.write_all(&error).await.unwrap();
    drop(pg);
    let messages = read_messages(&mut client, 1).await;
    assert_eq!(messages[0], (b'E', error[5..].to_vec()));
}

#[tokio::test]
async fn closes_a_login_whose_server_hangs_up_before_answering() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(strict(addr)).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let pg = accept(&upstream, &startup).await;
    drop(pg);
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), 1000);
}

#[tokio::test]
async fn lets_a_passwordless_login_in_when_allowed() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(config(addr)).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    pg.write_all(&login_ok()).await.unwrap();
    let messages = read_messages(&mut client, 5).await;
    assert_eq!(messages[0], (b'R', 0u32.to_be_bytes().to_vec()));
}

#[tokio::test]
async fn gives_up_on_a_server_that_never_gets_to_authentication() {
    let (upstream, addr) = fake_upstream().await;
    let relay = start_relay(strict(addr)).await;
    let mut client = connect(relay).await;
    let startup = startup_message("alice", Some("shop"));
    send(&mut client, &startup).await;
    let mut pg = accept(&upstream, &startup).await;
    let notice = server_message(b'N', &[b'x'; 1000]);
    for _ in 0..70 {
        if pg.write_all(&notice).await.is_err() {
            break;
        }
    }
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), postgrejs_gateway_core::CLOSE_INTERNAL_ERROR);
}
