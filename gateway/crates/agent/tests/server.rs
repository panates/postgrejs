//! What the agent reads from its server while it runs: whether the server asks for a password, a
//! database that appears after the agent registered, and roles locked in PostgreSQL. And the
//! proxy's refusal of a login the server lets in without a password, through the agent.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Client, Proxy, WAIT, monitor_url, receive, send, server_message, startup_message, test_pg};
use fastwebsockets::OpCode;
use postgrejs_agent::config::Backend;
use postgrejs_agent::discover::{forbidden_role, lets_in_without_a_password, locked_roles};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_gateway_core::CLOSE_SESSION_ENDED;
use postgrejs_gateway_core::pg_tls::PgTls;
use postgrejs_gateway_protocol::keys::Grant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_postgres::NoTls;

fn quick() -> Options {
    Options {
        heartbeat: Duration::from_millis(100),
        timeout: Duration::from_millis(300),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        recheck: Duration::from_millis(100),
    }
}

/// A name of this run's own, so that two runs on one server do not meet.
fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{prefix}_{}_{nanos}", std::process::id())
}

/// A connection to the test server, for the test's own statements.
async fn admin(server: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(&monitor_url(server), NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

async fn start_agent(proxy: &Proxy, server: &str, databases: Grant) -> Arc<Agent> {
    start_agent_on(proxy, server, Backend::Address(server.to_string()), databases).await
}

async fn start_agent_on(proxy: &Proxy, server: &str, backend: Backend, databases: Grant) -> Arc<Agent> {
    let settings = proxy.settings(backend, databases, monitor_url(server));
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent.clone()));
    proxy.wait_for_agents(1).await;
    agent
}

/// The server's messages until `ReadyForQuery`, by type. Panics on an `ErrorResponse`.
async fn until_ready(client: &mut Client) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut kinds = Vec::new();
    loop {
        buf.extend(receive(client).await);
        while buf.len() >= 5 {
            let len = u32::from_be_bytes(buf[1..5].try_into().unwrap()) as usize;
            if buf.len() < 1 + len {
                break;
            }
            let message: Vec<u8> = buf.drain(..1 + len).collect();
            assert_ne!(message[0], b'E', "{:?}", String::from_utf8_lossy(&message));
            kinds.push(message[0]);
            if message[0] == b'Z' {
                return kinds;
            }
        }
    }
}

/// A fake server that answers any login with `reply` and returns its address.
async fn answering(reply: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (mut pg, _) = listener.accept().await.unwrap();
        let mut head = [0u8; 4];
        pg.read_exact(&mut head).await.unwrap();
        let mut rest = vec![0u8; u32::from_be_bytes(head) as usize - 4];
        pg.read_exact(&mut rest).await.unwrap();
        pg.write_all(&reply).await.unwrap();
        // Held open until the agent hangs up.
        let _ = pg.read(&mut [0u8; 16]).await;
    });
    addr
}

#[tokio::test]
async fn tells_whether_the_server_asks_for_a_password() {
    let url = "postgres://postgres@127.0.0.1/postgres";
    let sasl = server_message(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0");
    let asks = Backend::Address(answering(sasl).await);
    assert_eq!(lets_in_without_a_password(&asks, url).await, Ok(false));
    let trusts = Backend::Address(answering(server_message(b'R', &[0; 4])).await);
    assert_eq!(lets_in_without_a_password(&trusts, url).await, Ok(true));
    let refuses = Backend::Address(answering(server_message(b'E', b"SFATAL\0\0")).await);
    assert_eq!(lets_in_without_a_password(&refuses, url).await, Ok(false));
    // A server that hangs up without answering.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = Backend::Address(silent.local_addr().unwrap().to_string());
    tokio::spawn(async move {
        let (pg, _) = silent.accept().await.unwrap();
        drop(pg);
    });
    assert!(lets_in_without_a_password(&closed, url).await.is_err());
    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nowhere = Backend::Address(gone.local_addr().unwrap().to_string());
    drop(gone);
    assert!(lets_in_without_a_password(&nowhere, url).await.is_err());
    assert!(lets_in_without_a_password(&nowhere, "not a url").await.is_err());

    // The test server trusts every connection.
    let Some(server) = test_pg() else { return };
    let real = Backend::Address(server.clone());
    assert_eq!(lets_in_without_a_password(&real, &monitor_url(&server)).await, Ok(true));
}

#[tokio::test]
async fn reads_which_roles_can_no_longer_log_in() {
    let Some(server) = test_pg() else { return };
    let admin = admin(&server).await;
    let locked = unique("pgagent_nologin");
    admin
        .batch_execute(&format!("create role {locked} nologin"))
        .await
        .unwrap();
    let asked = vec!["postgres".to_string(), locked.clone(), "pgagent_no_such_role".into()];
    let url = monitor_url(&server);
    let tls = PgTls::new(&url.parse().unwrap(), None).unwrap();
    let found = locked_roles(&url, &tls, &asked).await;
    admin.batch_execute(&format!("drop role {locked}")).await.unwrap();
    assert_eq!(found, Ok(vec![locked, "pgagent_no_such_role".into()]));

    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nowhere = format!("postgres://postgres@{}/postgres", gone.local_addr().unwrap());
    drop(gone);
    assert!(locked_roles(&nowhere, &tls, &asked).await.is_err());
}

/// The roles an access token may not log in as: a superuser, a role with REPLICATION or
/// BYPASSRLS, one that can become any of them, and a member of a role that reaches the server's
/// files or programs. A plain role may.
#[tokio::test]
async fn reads_which_roles_an_access_token_may_not_become() {
    let Some(server) = test_pg() else { return };
    let admin = admin(&server).await;
    let [plain, root, replicator, bypass, climber, programs] =
        ["plain", "root", "repl", "bypass", "climber", "programs"].map(|n| unique(&format!("pgagent_{n}")));
    admin
        .batch_execute(&format!(
            "create role {plain}; create role {root} superuser; create role {replicator} replication;
             create role {bypass} bypassrls; create role {climber} in role {root};
             create role {programs} in role pg_execute_server_program"
        ))
        .await
        .unwrap();
    let url = monitor_url(&server);
    let tls = PgTls::new(&url.parse().unwrap(), None).unwrap();
    let mut found = Vec::new();
    for role in [&plain, &root, &replicator, &bypass, &climber, &programs] {
        found.push(forbidden_role(&url, &tls, role).await);
    }
    let missing = forbidden_role(&url, &tls, "pgagent_no_such_role").await;
    admin
        .batch_execute(&format!(
            "drop role {climber}; drop role {programs}; drop role {plain}; drop role {root};
             drop role {replicator}; drop role {bypass}"
        ))
        .await
        .unwrap();
    assert_eq!(
        found,
        [
            Ok(vec![]),
            Ok(vec![format!("{root} is a superuser")]),
            Ok(vec![format!("{replicator} is a role with REPLICATION")]),
            Ok(vec![format!("{bypass} is a role with BYPASSRLS")]),
            Ok(vec![format!("{climber} can become {root}, a superuser")]),
            Ok(vec![format!(
                "{programs} can become pg_execute_server_program, a role that reaches the server's files or programs"
            )]),
        ]
    );
    assert!(missing.unwrap_err().contains("pgagent_no_such_role"));
}

#[tokio::test]
async fn sends_an_update_when_a_database_appears() {
    let Some(server) = test_pg() else { return };
    let admin = admin(&server).await;
    let database = unique("pgagent_db");
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    start_agent(&proxy, &server, Grant::Only(vec!["postgres".into(), database.clone()])).await;
    let names = || {
        let links = proxy.agents.links();
        let mut names: Vec<String> = links[0].databases().into_iter().map(|d| d.name).collect();
        names.sort();
        names
    };
    assert_eq!(names(), ["postgres"]);

    admin
        .batch_execute(&format!("create database {database}"))
        .await
        .unwrap();
    let seen = timeout(WAIT, async {
        while names().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    admin.batch_execute(&format!("drop database {database}")).await.unwrap();
    seen.expect("the agent did not send the new database");
    assert!(proxy.agents.pick(&database).is_some());

    timeout(WAIT, async {
        while names().len() > 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the agent did not send the database's removal");
}

#[tokio::test]
async fn ends_the_sessions_of_a_role_locked_in_postgresql() {
    let Some(server) = test_pg() else { return };
    let admin = admin(&server).await;
    let role = unique("pgagent_role");
    admin.batch_execute(&format!("create role {role} login")).await.unwrap();
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    // CI's pg_hba.conf lets a new role in over the socket only; the local server over TCP too.
    let backend = match std::env::var("PGGATEWAY_TEST_SOCKET") {
        Ok(socket) => Backend::Socket(socket.into()),
        Err(_) => Backend::Address(server.clone()),
    };
    start_agent_on(&proxy, &server, backend, Grant::Only(vec!["postgres".into()])).await;

    let mut client = proxy.connect().await;
    send(&mut client, &startup_message(&role, "postgres")).await;
    until_ready(&mut client).await;

    admin
        .batch_execute(&format!("alter role {role} nologin"))
        .await
        .unwrap();
    proxy.role_checks.send_replace(Duration::from_millis(100));
    let close = timeout(WAIT, async {
        loop {
            let frame = client.read_frame().await.unwrap();
            if frame.opcode == OpCode::Close {
                return u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
            }
        }
    })
    .await;
    drop(client);
    admin.batch_execute(&format!("drop role {role}")).await.unwrap();
    assert_eq!(close.expect("the session was not ended"), CLOSE_SESSION_ENDED);
}

#[tokio::test]
async fn refuses_a_login_its_server_lets_in_without_a_password() {
    let Some(server) = test_pg() else { return };
    let proxy = Proxy::start_with(Duration::from_secs(15), None, false).await;
    start_agent(&proxy, &server, Grant::All).await;
    let mut client = proxy.connect().await;
    send(&mut client, &startup_message("postgres", "postgres")).await;
    let reply = receive(&mut client).await;
    assert_eq!(reply[0], b'E');
    assert!(
        reply.windows(6).any(|w| w == b"C28000"),
        "{:?}",
        String::from_utf8_lossy(&reply)
    );
}
