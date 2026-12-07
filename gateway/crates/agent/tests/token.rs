//! Token logins on the agent's side: the ticket a proxy puts in a login's `StartupMessage`, the
//! route such a login takes to a fake server, and the validator's socket that answers about the
//! ticket. Most tests open the agent's streams themselves; the last one goes from a client through
//! the proxy and the agent to a fake server that asks the validator's socket, as PostgreSQL's
//! validator module does.

#![cfg(unix)]

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{Client, Proxy, WAIT, monitor_url, receive, send, server_message, startup_message, test_pg};
use postgrejs_agent::config::{Backend, Validator};
use postgrejs_agent::run::{Agent, Options, run};
use postgrejs_agent::token::{TicketStore, bind};
use postgrejs_gateway_core::TOKEN_PARAMETER;
use postgrejs_gateway_core::wire::{
    FirstMessage, TICKET_PARAMETER, as_access_login, first_message_len, parse_first_message, with_ticket,
};
use postgrejs_gateway_protocol::keys::Grant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

fn quick() -> Options {
    Options {
        heartbeat: Duration::from_millis(100),
        timeout: Duration::from_millis(300),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        recheck: Duration::from_secs(60),
    }
}

/// A directory of this test's own, for its socket. Unix socket paths are short, so it sits under
/// /tmp rather than the system's temporary directory, which on macOS is long.
fn socket_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/pgagent-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Reads one first message off `stream`, whole.
async fn first_message<S: AsyncReadExt + Unpin>(stream: &mut S) -> Vec<u8> {
    let mut message = vec![0u8; 4];
    stream.read_exact(&mut message).await.unwrap();
    let len = first_message_len(&message).unwrap().unwrap();
    message.resize(len, 0);
    stream.read_exact(&mut message[4..]).await.unwrap();
    message
}

/// A fake server that answers the monitor URL's role with `reply`, the way it answers the
/// agent's checks, and sends every other login's first message to the receiver it returns.
async fn fake_server(reply: Vec<u8>) -> (String, mpsc::UnboundedReceiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (logins, received) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut pg, _) = listener.accept().await.unwrap();
            let (reply, logins) = (reply.clone(), logins.clone());
            tokio::spawn(async move {
                let message = first_message(&mut pg).await;
                let Ok(FirstMessage::Startup(startup)) = parse_first_message(&message) else {
                    return;
                };
                if startup.user == "postgres" {
                    let _ = pg.write_all(&reply).await;
                } else {
                    let _ = logins.send(message);
                }
                // Held open until the agent hangs up.
                let _ = pg.read(&mut [0u8; 16]).await;
            });
        }
    });
    (address, received)
}

fn oauth() -> Vec<u8> {
    server_message(b'R', b"\0\0\0\x0aOAUTHBEARER\0\0")
}

fn scram() -> Vec<u8> {
    server_message(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0")
}

/// Asks the validator's socket about `ticket` the way the module does, and returns the answer.
async fn ask(socket: &PathBuf, ticket: &str, role: &str, database: &str) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    stream
        .write_all(format!("{ticket}\0{role}\0{database}\0").as_bytes())
        .await
        .unwrap();
    let mut reply = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut reply)).await.unwrap().unwrap();
    reply
}

#[tokio::test]
async fn sends_a_ticketed_login_through_the_token_route() {
    let Some(server) = test_pg() else { return };
    let (normal, mut normal_logins) = fake_server(scram()).await;
    let (token, mut token_logins) = fake_server(oauth()).await;
    let dir = socket_dir("route");
    let socket = dir.join("validator.sock");
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let mut settings = proxy.settings(Backend::Address(normal), Grant::All, monitor_url(&server));
    settings.token_backend = Some(Backend::Address(token));
    settings.validator = Some(Validator {
        socket: socket.clone(),
        group: None,
        uid: None,
    });
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent.clone()));
    proxy.wait_for_agents(1).await;
    assert!(agent.token_logins().await);
    assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600);

    let link = proxy.agents.links()[0].clone();
    let plain = startup_message("alice", "shop");
    let mut stream = link.open().await.unwrap();
    stream
        .write_all(&with_ticket(&plain, "t1ck3t", "8f0c").unwrap())
        .await
        .unwrap();
    let arrived = timeout(WAIT, token_logins.recv()).await.unwrap().unwrap();
    assert_eq!(arrived, plain, "the ticket is taken out on the way");
    assert_eq!(agent.tickets.len(), 1);

    assert_eq!(
        ask(&socket, "t1ck3t", "alice", "hr").await,
        b"no\0the ticket is for another role or database\0"
    );
    let mut stream = link.open().await.unwrap();
    stream
        .write_all(&with_ticket(&plain, "s3cond", "8f0c").unwrap())
        .await
        .unwrap();
    timeout(WAIT, token_logins.recv()).await.unwrap().unwrap();
    assert_eq!(
        ask(&socket, "s3cond", "alice", "shop").await,
        b"ok\0postgrejs-gateway:8f0c\0"
    );
    assert_eq!(
        ask(&socket, "s3cond", "alice", "shop").await,
        b"no\0the agent knows no such ticket\0"
    );

    // A login without a ticket takes the usual route, unchanged.
    let mut stream = link.open().await.unwrap();
    stream.write_all(&plain).await.unwrap();
    assert_eq!(timeout(WAIT, normal_logins.recv()).await.unwrap().unwrap(), plain);

    // A ticket without its session goes nowhere.
    let mut alone = plain[..plain.len() - 1].to_vec();
    alone.extend_from_slice(format!("{TICKET_PARAMETER}\0t\0\0").as_bytes());
    let len = (alone.len() as u32).to_be_bytes();
    alone[..4].copy_from_slice(&len);
    let mut stream = link.open().await.unwrap();
    stream.write_all(&alone).await.unwrap();
    let mut rest = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut rest)).await.unwrap().unwrap();
    assert!(rest.is_empty());
    assert!(normal_logins.try_recv().is_err() && token_logins.try_recv().is_err());
}

/// A login that presented an access token reaches the token route only when its role may log in
/// that way: a superuser's gets `28000` and leaves no ticket behind, a plain role's goes through.
#[tokio::test]
async fn checks_the_role_of_a_login_with_an_access_token() {
    let Some(server) = test_pg() else { return };
    let (admin, connection) = tokio_postgres::connect(&monitor_url(&server), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let (plain, root) = (
        format!("pgagent_kiosk_{}_{nanos}", std::process::id()),
        format!("pgagent_admin_{}_{nanos}", std::process::id()),
    );
    admin
        .batch_execute(&format!("create role {plain}; create role {root} superuser"))
        .await
        .unwrap();

    let (normal, _) = fake_server(scram()).await;
    let (token, mut token_logins) = fake_server(oauth()).await;
    let dir = socket_dir("access");
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let mut settings = proxy.settings(Backend::Address(normal), Grant::All, monitor_url(&server));
    settings.token_backend = Some(Backend::Address(token));
    settings.validator = Some(Validator {
        socket: dir.join("validator.sock"),
        group: None,
        uid: None,
    });
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent.clone()));
    proxy.wait_for_agents(1).await;
    let link = proxy.agents.links()[0].clone();
    assert!(link.access_logins, "the hello offers access token logins");

    let login = |role: &str| as_access_login(&with_ticket(&startup_message(role, "shop"), "t1ck3t", "8f0c").unwrap());
    let mut stream = link.open().await.unwrap();
    stream.write_all(&login(&root).unwrap()).await.unwrap();
    let mut refused = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut refused)).await.unwrap().unwrap();

    let mut stream = link.open().await.unwrap();
    stream.write_all(&login(&plain).unwrap()).await.unwrap();
    let arrived = timeout(WAIT, token_logins.recv()).await.unwrap().unwrap();
    admin
        .batch_execute(&format!("drop role {plain}; drop role {root}"))
        .await
        .unwrap();

    let refused = String::from_utf8_lossy(&refused).to_string();
    assert!(refused.starts_with('E') && refused.contains("C28000"), "{refused}");
    assert!(
        refused.contains(&format!(
            "role \"{root}\" may not log in with an access token: {root} is a superuser"
        )),
        "{refused}"
    );
    assert_eq!(
        arrived,
        startup_message(&plain, "shop"),
        "the ticket and the mark are taken out"
    );
    assert_eq!(agent.tickets.len(), 1, "only the plain role's ticket");
}

/// A ticket store that records what it was given, as the extension's shared table will.
#[derive(Default)]
struct Recorded(std::sync::Mutex<Vec<[String; 4]>>);

impl TicketStore for Recorded {
    fn insert(&self, ticket: String, role: String, database: String, session: String) {
        self.0.lock().unwrap().push([ticket, role, database, session]);
    }

    fn take(&self, _: &str, _: &str, _: &str) -> Result<String, &'static str> {
        Err("not asked here")
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

#[tokio::test]
async fn keeps_tickets_in_the_store_it_is_given() {
    let Some(server) = test_pg() else { return };
    let (normal, _) = fake_server(scram()).await;
    let (token, mut token_logins) = fake_server(oauth()).await;
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let mut settings = proxy.settings(Backend::Address(normal), Grant::All, monitor_url(&server));
    settings.token_backend = Some(Backend::Address(token));
    let store = Arc::new(Recorded::default());
    let agent = Agent::with_tickets(&settings, "test/1".into(), quick(), store.clone()).unwrap();
    tokio::spawn(run(agent.clone()));
    proxy.wait_for_agents(1).await;

    let plain = startup_message("alice", "shop");
    let mut stream = proxy.agents.links()[0].open().await.unwrap();
    stream
        .write_all(&with_ticket(&plain, "t1ck3t", "8f0c").unwrap())
        .await
        .unwrap();
    assert_eq!(timeout(WAIT, token_logins.recv()).await.unwrap().unwrap(), plain);
    assert_eq!(
        store.0.lock().unwrap().as_slice(),
        [["t1ck3t", "alice", "shop", "8f0c"].map(String::from)]
    );
    assert_eq!(agent.tickets.len(), 1);
}

#[tokio::test]
async fn takes_no_token_logins_through_a_route_without_oauth() {
    let url = "postgres://postgres@127.0.0.1/postgres";
    let dir = socket_dir("scram");
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let agent_on = |route: String, name: &str| {
        let mut settings = proxy.settings(Backend::Address("127.0.0.1:1".into()), Grant::All, url.into());
        settings.token_backend = Some(Backend::Address(route));
        settings.validator = Some(Validator {
            socket: dir.join(name),
            group: None,
            uid: None,
        });
        Agent::new(&settings, "test/1".into(), quick()).unwrap()
    };
    let (scram_route, _) = fake_server(scram()).await;
    assert!(!agent_on(scram_route, "scram.sock").token_logins().await);

    // A route that cannot be reached is tried again, and counts once it answers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let agent = agent_on(address.clone(), "late.sock");
    assert!(!agent.token_logins().await);
    let listener = TcpListener::bind(&address).await.unwrap();
    tokio::spawn(async move {
        let (mut pg, _) = listener.accept().await.unwrap();
        first_message(&mut pg).await;
        pg.write_all(&oauth()).await.unwrap();
        let _ = pg.read(&mut [0u8; 16]).await;
    });
    assert!(agent.token_logins().await);

    let mut settings = proxy.settings(Backend::Address("127.0.0.1:1".into()), Grant::All, url.into());
    settings.validator = None;
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    assert!(!agent.token_logins().await);
}

#[tokio::test]
async fn binds_the_validator_socket() {
    let dir = socket_dir("bind");
    let path = dir.join("validator.sock");
    let gid = std::fs::metadata(&dir).unwrap().gid();
    let validator = Validator {
        socket: path.clone(),
        group: Some(gid),
        uid: Some(4242),
    };
    let first = bind(&validator).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o660);
    drop(first);
    // A socket a stopped agent left behind is replaced.
    let socket = bind(&validator).unwrap();
    let tickets = Arc::new(postgrejs_agent::token::Tickets::new());
    tickets.insert("t".into(), "alice".into(), "shop".into(), "s".into());
    tokio::spawn(socket.serve(tickets));

    // A validator that hangs up, or says too much, gets no answer and leaves the socket working.
    drop(UnixStream::connect(&path).await.unwrap());
    let mut chatty = UnixStream::connect(&path).await.unwrap();
    chatty.write_all(&[b'x'; 2048]).await.unwrap();
    let mut nothing = Vec::new();
    let read = timeout(WAIT, chatty.read_to_end(&mut nothing)).await.unwrap();
    // Closed with the question unread, the socket ends on macOS and is reset on Linux.
    assert!(
        matches!(read, Ok(0))
            || read
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset),
        "{read:?}"
    );
    assert!(nothing.is_empty());
    assert_eq!(ask(&path, "t", "alice", "shop").await, b"ok\0postgrejs-gateway:s\0");

    let file = dir.join("in-the-way");
    std::fs::write(&file, "").unwrap();
    let in_the_way = Validator {
        socket: file,
        group: None,
        uid: None,
    };
    assert!(bind(&in_the_way).unwrap_err().contains("it is not a socket"));
    let nowhere = Validator {
        socket: dir.join("missing/validator.sock"),
        group: None,
        uid: None,
    };
    assert!(
        bind(&nowhere)
            .unwrap_err()
            .starts_with("cannot make the validator socket")
    );
}

/// A connection that sends nothing is given up after a while.
#[tokio::test]
async fn gives_up_on_a_silent_validator() {
    let dir = socket_dir("silent");
    let path = dir.join("validator.sock");
    let socket = bind(&Validator {
        socket: path.clone(),
        group: None,
        uid: None,
    })
    .unwrap();
    tokio::spawn(socket.serve(Arc::new(postgrejs_agent::token::Tickets::new())));
    let mut silent = UnixStream::connect(&path).await.unwrap();
    let mut nothing = Vec::new();
    timeout(WAIT, silent.read_to_end(&mut nothing)).await.unwrap().unwrap();
    assert!(nothing.is_empty());
}

/// The server's messages to `client` until `ReadyForQuery`, by type and body.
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
            let kind = message[0];
            messages.push((kind, message[5..].to_vec()));
            if kind == b'Z' {
                return messages;
            }
        }
    }
}

/// What PostgreSQL sends once a login is in.
fn login_ok() -> Vec<u8> {
    let mut reply = server_message(b'R', &0u32.to_be_bytes());
    reply.extend(server_message(b'K', &[0; 8]));
    reply.extend(server_message(b'Z', b"I"));
    reply
}

/// A fake PostgreSQL 18 whose `pg_hba.conf` says `oauth`: it asks every login for a bearer token
/// and asks the validator's `socket` about it, as the validator module does, and sends each
/// answer to the receiver it returns. The monitor URL's role gets the request and nothing more,
/// which is all the agent's check reads.
async fn oauth_server(socket: PathBuf) -> (String, mpsc::UnboundedReceiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (answers, received) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut pg, _) = listener.accept().await.unwrap();
            let (socket, answers) = (socket.clone(), answers.clone());
            tokio::spawn(async move {
                let message = first_message(&mut pg).await;
                let Ok(FirstMessage::Startup(startup)) = parse_first_message(&message) else {
                    return;
                };
                pg.write_all(&oauth()).await.unwrap();
                if startup.user == "postgres" {
                    let _ = pg.read(&mut [0u8; 16]).await;
                    return;
                }
                let mut head = [0u8; 5];
                pg.read_exact(&mut head).await.unwrap();
                let mut body = vec![0u8; u32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4];
                pg.read_exact(&mut body).await.unwrap();
                let text = String::from_utf8_lossy(&body).into_owned();
                let ticket = text.split("Bearer ").nth(1).unwrap().trim_end_matches('\x01');
                let answer = ask(&socket, ticket, &startup.user, &startup.database).await;
                let _ = answers.send(answer.clone());
                if answer.starts_with(b"ok\0") {
                    pg.write_all(&login_ok()).await.unwrap();
                }
                let _ = pg.read(&mut [0u8; 16]).await;
            });
        }
    });
    (address, received)
}

/// A fake server that asks every login for a password and takes whatever comes back.
async fn password_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut pg, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                first_message(&mut pg).await;
                let _ = pg.write_all(&[scram(), login_ok()].concat()).await;
                let _ = pg.read(&mut [0u8; 16]).await;
            });
        }
    });
    address
}

/// The whole chain: a client logs in with its password, then a second connection presents the
/// session's token, and reaches the server without the password through the proxy's ticket, the
/// agent's token route and the validator's socket.
#[tokio::test]
async fn logs_a_token_in_from_the_client_to_the_validator() {
    let Some(server) = test_pg() else { return };
    let dir = socket_dir("chain");
    let socket = dir.join("validator.sock");
    let (token_route, mut answers) = oauth_server(socket.clone()).await;
    let proxy = Proxy::start_with(Duration::from_secs(15), None, false).await;
    let mut settings = proxy.settings(
        Backend::Address(password_server().await),
        Grant::All,
        monitor_url(&server),
    );
    settings.token_backend = Some(Backend::Address(token_route));
    settings.validator = Some(Validator {
        socket,
        group: None,
        uid: None,
    });
    let agent = Agent::new(&settings, "test/1".into(), quick()).unwrap();
    tokio::spawn(run(agent));
    proxy.wait_for_agents(1).await;
    assert!(proxy.agents.links()[0].token_logins);

    let mut first = proxy.connect().await;
    send(&mut first, &startup_message("alice", "postgres")).await;
    let messages = until_ready(&mut first).await;
    assert_eq!(messages[0].0, b'R');
    assert!(
        messages[0].1.ends_with(b"SCRAM-SHA-256\0\0"),
        "the first login asks for the password"
    );
    let name = format!("{TOKEN_PARAMETER}\0");
    let token = messages
        .iter()
        .find_map(|(kind, body)| (*kind == b'S').then(|| body.strip_prefix(name.as_bytes())).flatten())
        .map(|value| String::from_utf8(value[..value.len() - 1].to_vec()).unwrap())
        .expect("the first login gets a token");

    let mut second = proxy.connect_with(Some(&token)).await;
    send(&mut second, &startup_message("alice", "postgres")).await;
    let messages = until_ready(&mut second).await;
    assert_eq!(messages[0], (b'R', vec![0, 0, 0, 0]), "no password asked");
    let answer = timeout(WAIT, answers.recv()).await.unwrap().unwrap();
    assert!(
        answer.starts_with(b"ok\0postgrejs-gateway:"),
        "{:?}",
        String::from_utf8_lossy(&answer)
    );
    assert!(
        messages
            .iter()
            .any(|(kind, body)| *kind == b'S' && body.starts_with(name.as_bytes()))
    );
}
