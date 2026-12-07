//! The validator module in `gateway/validator/` inside a real PostgreSQL 18, asking a real agent.
//!
//! Besides `PGGATEWAY_TEST_PG`, these tests need a token route: `PGGATEWAY_TEST_TOKEN_ROUTE`, as
//! `host:port` or a socket directory, which `pg_hba.conf` sends to `oauth` with
//! `validator=postgrejs_gateway` and `delegate_ident_mapping=1`, for the `postgres` role and
//! database. `PGGATEWAY_TEST_VALIDATOR_SOCKET` is the server's `postgrejs_gateway.agent_socket`,
//! where each test binds the agent's socket, and its `postgrejs_gateway.agent_uid` the user the
//! tests run as. When the server runs as another user, `PGGATEWAY_TEST_VALIDATOR_UID` is that
//! user's id and `PGGATEWAY_TEST_VALIDATOR_GROUP` a group both users are in. Without the route the tests pass without doing anything, and say so.

#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{Client, Proxy, WAIT, monitor_url, receive, send, server_message, startup_message, test_pg};
use postgrejs_agent::config::{Backend, Validator};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_agent::token::{TicketStore, Tickets, bind};
use postgrejs_gateway_core::TOKEN_PARAMETER;
use postgrejs_gateway_protocol::keys::Grant;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::Mutex;
use tokio::time::timeout;

/// The tests share the server's one socket path, so they take turns.
static TURN: Mutex<()> = Mutex::const_new(());

struct Setup {
    server: String,
    route: Backend,
    validator: Validator,
}

/// The token route and the validator socket, or `None` after saying the test is skipped.
fn setup() -> Option<Setup> {
    let server = test_pg()?;
    let Ok(route) = std::env::var("PGGATEWAY_TEST_TOKEN_ROUTE") else {
        eprintln!("skipped: PGGATEWAY_TEST_TOKEN_ROUTE is not set");
        return None;
    };
    let socket = std::env::var("PGGATEWAY_TEST_VALIDATOR_SOCKET")
        .expect("PGGATEWAY_TEST_VALIDATOR_SOCKET names the server's postgrejs_gateway.agent_socket");
    let number = |name: &str| std::env::var(name).ok().map(|v| v.parse().expect(name));
    Some(Setup {
        server,
        route: if route.starts_with('/') {
            Backend::Socket(route.into())
        } else {
            Backend::Address(route)
        },
        validator: Validator {
            socket: PathBuf::from(socket),
            group: number("PGGATEWAY_TEST_VALIDATOR_GROUP"),
            uid: number("PGGATEWAY_TEST_VALIDATOR_UID"),
        },
    })
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// A connection to the token route, as the agent opens it.
async fn open(route: &Backend) -> Box<dyn Stream> {
    match route {
        Backend::Address(address) => Box::new(TcpStream::connect(address).await.unwrap()),
        Backend::Socket(dir) => Box::new(UnixStream::connect(dir.join(".s.PGSQL.5432")).await.unwrap()),
    }
}

/// The next message from the server, as its type and body.
async fn next(pg: &mut Box<dyn Stream>) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    timeout(WAIT, pg.read_exact(&mut head)).await.unwrap().unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4];
    pg.read_exact(&mut body).await.unwrap();
    (head[0], body)
}

/// The `SASLInitialResponse` that presents `ticket` as a bearer token.
fn bearer(ticket: &str) -> Vec<u8> {
    let data = format!("n,,\x01auth=Bearer {ticket}\x01\x01");
    let mut body = b"OAUTHBEARER\0".to_vec();
    body.extend_from_slice(&(data.len() as u32).to_be_bytes());
    body.extend_from_slice(data.as_bytes());
    server_message(b'p', &body)
}

/// The `SYSTEM_USER` of a session, read with a simple query, `pg` being logged in.
async fn system_user(pg: &mut Box<dyn Stream>) -> String {
    pg.write_all(&server_message(b'Q', b"select system_user\0"))
        .await
        .unwrap();
    let mut value = None;
    loop {
        match next(pg).await {
            (b'D', row) => {
                let len = u32::from_be_bytes(row[2..6].try_into().unwrap()) as usize;
                value = Some(String::from_utf8(row[6..6 + len].to_vec()).unwrap());
            }
            (b'Z', _) => return value.expect("a row"),
            (b'E', error) => panic!("{}", String::from_utf8_lossy(&error)),
            _ => {}
        }
    }
}

/// Logs in on the token route as `postgres` to `database` with `ticket`. The session when the
/// server lets it in; the server's error otherwise.
async fn log_in(route: &Backend, database: &str, ticket: &str) -> Result<Box<dyn Stream>, String> {
    let mut pg = open(route).await;
    pg.write_all(&startup_message("postgres", database)).await.unwrap();
    let (kind, body) = next(&mut pg).await;
    assert_eq!(
        (kind, &body[..4]),
        (b'R', &[0, 0, 0, 10][..]),
        "the route asks for SASL"
    );
    assert!(
        body.windows(11).any(|w| w == b"OAUTHBEARER"),
        "the route offers OAUTHBEARER: give it an oauth line in pg_hba.conf"
    );
    pg.write_all(&bearer(ticket)).await.unwrap();
    loop {
        match next(&mut pg).await {
            (b'R', body) if body[..4] == [0, 0, 0, 11] => {
                // The refusal: answered with the separator, after which the server sends 28000.
                pg.write_all(&server_message(b'p', b"\x01")).await.unwrap();
            }
            (b'E', error) => return Err(String::from_utf8_lossy(&error).into_owned()),
            (b'Z', _) => return Ok(pg),
            _ => {}
        }
    }
}

fn refused(result: Result<Box<dyn Stream>, String>) -> String {
    match result {
        Ok(_) => panic!("the server let the login in"),
        Err(error) => {
            assert!(error.contains("C28000"), "{error}");
            error
        }
    }
}

#[tokio::test]
async fn lets_a_ticket_in_once_for_its_role_and_database() {
    let Some(setup) = setup() else { return };
    let _turn = TURN.lock().await;
    let tickets = Arc::new(Tickets::new());
    let served = tokio::spawn(bind(&setup.validator).unwrap().serve(tickets.clone()));

    tickets.insert("ticket-1".into(), "postgres".into(), "postgres".into(), "8f0c".into());
    let mut pg = log_in(&setup.route, "postgres", "ticket-1").await.unwrap();
    assert_eq!(system_user(&mut pg).await, "oauth:postgrejs-gateway:8f0c");
    assert!(tickets.is_empty());

    // Used once.
    refused(log_in(&setup.route, "postgres", "ticket-1").await);
    // Issued for another database.
    tickets.insert("ticket-2".into(), "postgres".into(), "elsewhere".into(), "8f0c".into());
    refused(log_in(&setup.route, "postgres", "ticket-2").await);
    // Never issued.
    refused(log_in(&setup.route, "postgres", "ticket-3").await);
    served.abort();
}

#[tokio::test]
async fn refuses_every_ticket_while_the_agent_is_away() {
    let Some(setup) = setup() else { return };
    let _turn = TURN.lock().await;
    let tickets = Arc::new(Tickets::new());

    // Bound but not answering: the module gives up after two seconds.
    let silent = bind(&setup.validator).unwrap();
    tickets.insert("ticket-1".into(), "postgres".into(), "postgres".into(), "8f0c".into());
    let started = std::time::Instant::now();
    refused(log_in(&setup.route, "postgres", "ticket-1").await);
    assert!(
        started.elapsed() >= Duration::from_millis(1900),
        "{:?}",
        started.elapsed()
    );

    // Stopped: the socket is still there and nobody listens on it.
    drop(silent);
    refused(log_in(&setup.route, "postgres", "ticket-1").await);

    // Gone.
    std::fs::remove_file(&setup.validator.socket).unwrap();
    refused(log_in(&setup.route, "postgres", "ticket-1").await);
}

/// Sets the server's `postgrejs_gateway.agent_uid`, or resets it with `None`, and waits for the
/// server to take the change.
async fn set_agent_uid(server: &str, uid: Option<u32>) {
    let (admin, connection) = tokio_postgres::connect(&monitor_url(server), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let sql = match uid {
        Some(uid) => format!("alter system set postgrejs_gateway.agent_uid = {uid}"),
        None => "alter system reset postgrejs_gateway.agent_uid".to_string(),
    };
    admin.batch_execute(&sql).await.unwrap();
    admin.batch_execute("select pg_reload_conf()").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Something at the socket path that says yes to every ticket, run by this test's user.
fn impostor(socket: &std::path::Path) -> tokio::task::JoinHandle<()> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(socket);
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    // Anyone may connect, so a refusal can only come from the module's check.
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut question = [0u8; 256];
            let _ = stream.read(&mut question).await;
            let _ = stream.write_all(b"ok\0impostor\0").await;
        }
    })
}

/// The module believes the answer at its socket only from a process of the agent's user:
/// whoever else binds the path, while the agent is stopped, cannot say yes to a ticket.
#[tokio::test]
async fn believes_only_the_agent_s_user_at_the_socket() {
    use std::os::unix::fs::MetadataExt;
    let Some(setup) = setup() else { return };
    let _turn = TURN.lock().await;
    // This process's user, as the owner of a file it creates.
    let probe = std::env::temp_dir().join(format!("postgrejs-uid-{}", std::process::id()));
    std::fs::write(&probe, b"").unwrap();
    let own = std::fs::metadata(&probe).unwrap().uid();
    std::fs::remove_file(&probe).unwrap();
    let impostor = impostor(&setup.validator.socket);

    // Taken for the agent's user, it is believed: the path and the socket work.
    set_agent_uid(&setup.server, Some(own)).await;
    let mut pg = log_in(&setup.route, "postgres", "any").await.unwrap();
    assert_eq!(system_user(&mut pg).await, "oauth:impostor");

    // As anyone else, it is not.
    set_agent_uid(&setup.server, Some(own + 1)).await;
    refused(log_in(&setup.route, "postgres", "any").await);

    set_agent_uid(&setup.server, None).await;
    impostor.abort();
    let _ = std::fs::remove_file(&setup.validator.socket);
}

fn quick() -> Options {
    Options {
        heartbeat: Duration::from_millis(100),
        timeout: Duration::from_millis(300),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        recheck: Duration::from_secs(60),
    }
}

/// The server's messages until `ReadyForQuery`, by type.
async fn until_ready(client: &mut Client) -> Vec<(u8, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut messages = Vec::new();
    loop {
        buf.extend(receive(client).await);
        while buf.len() >= 5 {
            let len = u32::from_be_bytes(buf[1..5].try_into().unwrap()) as usize;
            if buf.len() < 1 + len {
                break;
            }
            let message: Vec<u8> = buf.drain(..1 + len).collect();
            messages.push((message[0], message[5..].to_vec()));
            if message[0] == b'Z' {
                return messages;
            }
        }
    }
}

#[tokio::test]
async fn logs_a_token_in_from_the_client_to_postgresql() {
    let Some(setup) = setup() else { return };
    let _turn = TURN.lock().await;
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let mut settings = proxy.settings(
        Backend::Address(setup.server.clone()),
        Grant::All,
        monitor_url(&setup.server),
    );
    settings.token_backend = Some(setup.route.clone());
    settings.validator = Some(setup.validator.clone());
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent));
    proxy.wait_for_agents(1).await;
    assert!(proxy.agents.links()[0].token_logins, "the agent found the token route");

    let mut first = proxy.connect().await;
    send(&mut first, &startup_message("postgres", "postgres")).await;
    let name = format!("{TOKEN_PARAMETER}\0");
    let token = until_ready(&mut first)
        .await
        .iter()
        .find_map(|(kind, body)| (*kind == b'S').then(|| body.strip_prefix(name.as_bytes())).flatten())
        .map(|value| String::from_utf8(value[..value.len() - 1].to_vec()).unwrap())
        .expect("the first login gets a token");

    let mut second = proxy.connect_with(Some(&token)).await;
    send(&mut second, &startup_message("postgres", "postgres")).await;
    let messages = until_ready(&mut second).await;
    assert_eq!(messages[0], (b'R', vec![0, 0, 0, 0]));
    send(&mut second, &server_message(b'Q', b"select system_user\0")).await;
    let rows = until_ready(&mut second).await;
    let row = &rows.iter().find(|(kind, _)| *kind == b'D').expect("a row").1;
    let user = String::from_utf8_lossy(&row[6..]).into_owned();
    assert!(user.starts_with("oauth:postgrejs-gateway:"), "{user}");
}
