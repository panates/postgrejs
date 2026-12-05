//! The built `postgrejs-gateway` binary, read the way an operator reads it: one line per session
//! event on standard error. These tests check the login lines against a fake PostgreSQL and, when
//! `PGGATEWAY_TEST_PG` names one as `host:port`, against a real server that lets the
//! `postgres` role in without a password (the local Docker setup and CI's both do).

mod common;

use common::{Proxy, WAIT, gateway, server_message, startup_message};
use fastwebsockets::{Frame, Payload};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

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
    let mut reply = server_message(b'R', &10u32.to_be_bytes());
    reply.extend(server_message(b'R', &0u32.to_be_bytes()));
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

/// The same two outcomes from a real PostgreSQL, which lets the test role in without a password.
#[tokio::test]
async fn logs_logins_against_a_real_server() {
    let Ok(pg) = std::env::var("PGGATEWAY_TEST_PG") else {
        eprintln!("skipped: PGGATEWAY_TEST_PG is not set");
        return;
    };
    let mut command = gateway();
    command.args(["--listen", "127.0.0.1:0", "--upstream", &pg, "--allow-passwordless"]);
    let mut proxy = Proxy::spawn(command).await;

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
    let output = gateway()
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
    assert!(stderr.contains("state database: "), "{stderr}");
}

#[tokio::test]
async fn exits_on_a_monitor_url_that_is_not_one() {
    let output = gateway()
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
    assert!(stderr.contains("monitor URL postgres://host:notaport/db: "), "{stderr}");
}

/// Every option can come from a `PGGATEWAY_*` variable, the origins as a comma-separated
/// list.
#[tokio::test]
async fn reads_its_options_from_the_environment() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut command = gateway();
    command
        .env("PGGATEWAY_LISTEN", "127.0.0.1:0")
        .env("PGGATEWAY_UPSTREAM", upstream.local_addr().unwrap().to_string())
        .env("PGGATEWAY_ALLOW_ORIGIN", "https://a.test,https://b.test");
    let proxy = Proxy::spawn(command).await;
    assert!(proxy.try_connect(Some("https://b.test")).await.is_ok());
    assert!(proxy.try_connect(Some("https://c.test")).await.is_err());

    // The upstream from the variable is the one the proxy dials.
    let mut client = proxy.try_connect(Some("https://a.test")).await.unwrap();
    let startup = startup_message("alice", "shop");
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    let (mut pg, _) = timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
    let mut got = vec![0u8; startup.len()];
    pg.read_exact(&mut got).await.unwrap();
    assert_eq!(got, startup);
}

/// A flag wins over its variable.
#[tokio::test]
async fn prefers_a_flag_to_its_variable() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut command = gateway();
    command.env("PGGATEWAY_UPSTREAM", "127.0.0.1:1").args([
        "--listen",
        "127.0.0.1:0",
        "--upstream",
        &upstream.local_addr().unwrap().to_string(),
    ]);
    let proxy = Proxy::spawn(command).await;
    let mut client = proxy.connect().await;
    let startup = startup_message("alice", "shop");
    client
        .write_frame(Frame::binary(Payload::Borrowed(&startup)))
        .await
        .unwrap();
    timeout(WAIT, upstream.accept()).await.unwrap().unwrap();
}

/// `--help` names each variable but never shows the value of one that may hold a password.
#[tokio::test]
async fn keeps_database_urls_out_of_its_help() {
    let output = gateway()
        .env("PGGATEWAY_STATE_URL", "postgres://gateway:s3cret@state/gateway")
        .env("PGGATEWAY_MONITOR_URL", "postgres://monitor:s3cret@db/app")
        .arg("--help")
        .output();
    let output = timeout(WAIT, output).await.unwrap().unwrap();
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("PGGATEWAY_STATE_URL"), "{help}");
    assert!(help.contains("PGGATEWAY_MONITOR_URL"), "{help}");
    assert!(!help.contains("s3cret"), "{help}");
}

/// Allowing what a trusting server lets in is said once, at startup, as a warning.
#[tokio::test]
async fn warns_when_passwordless_logins_are_allowed() {
    let mut command = gateway();
    command.args([
        "--listen",
        "127.0.0.1:0",
        "--upstream",
        "127.0.0.1:1",
        "--allow-passwordless",
        "--log-format",
        "json",
    ]);
    let mut proxy = Proxy::spawn(command).await;
    loop {
        let line = timeout(WAIT, proxy.stderr.next_line()).await.unwrap().unwrap().unwrap();
        if line.contains("\"passwordless_allowed\"") {
            assert!(line.contains("\"level\":\"warn\""), "{line}");
            break;
        }
    }
}

/// Without `--allow-passwordless`, the same login to a server that trusts the proxy is refused.
#[tokio::test]
async fn refuses_a_login_a_real_server_lets_in_without_a_password() {
    let Ok(pg) = std::env::var("PGGATEWAY_TEST_PG") else {
        eprintln!("skipped: PGGATEWAY_TEST_PG is not set");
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
        event.starts_with("connection 1 refused: ")
            && event.contains("let postgres log in to postgres without a password"),
        "{event}"
    );
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert!(frame.payload.windows(6).any(|w| w == b"C28000"));
}
