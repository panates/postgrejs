//! The agent as a background worker inside PostgreSQL, the library `crates/extension` builds.
//!
//! Besides `PGGATEWAY_TEST_PG`, these tests need `PGGATEWAY_TEST_EXTENSION` set, and a server
//! that preloads `postgrejs_agent` and runs on this machine: they point the worker at a proxy in
//! the test's own process with `ALTER SYSTEM`, reload, and watch what reaches the proxy. The
//! server's OS user must be able to read files in the temporary directory, where the key file is
//! written. The worker relays to the server's own socket as that OS user, so `pg_hba.conf` must
//! let the `postgres` role in over the socket without a password, as `peer` does. Each test sets
//! the settings back with `ALTER SYSTEM RESET`. Without the variable the tests pass without doing
//! anything, and say so.
//!
//! One test kills the worker with `SIGKILL`, which makes the postmaster restart every process of
//! the server. It sends the signal itself when it may, and through `sudo -n kill` when the server
//! runs as another user; when neither works it skips that part and says so.
//!
//! The token login test needs `PGGATEWAY_TEST_TOKEN_ROUTE` as well, a `host:port` that
//! `pg_hba.conf` sends to `oauth` with `validator=postgrejs_agent` and `delegate_ident_mapping=1`,
//! with `oauth_validator_libraries = 'postgrejs_agent'`. Without it that test says it is skipped.
//! So does the full ticket table's test, which also needs `postgrejs_agent.max_tickets` at 64
//! or less, since it fills the table with real logins, and `PGGATEWAY_TEST_REJECTED_DATABASE`:
//! a database name `pg_hba.conf` rejects on the token route. The test creates that database.
//!
//! `PGGATEWAY_TEST_UNLOADED_PG` and `PGGATEWAY_TEST_UNLOADED_ROUTE` name a second server, one
//! that loads the library through `oauth_validator_libraries` alone, with `logging_collector` on:
//! its `host:port` as `postgres` without a password, and its token route.

#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Client, Proxy, WAIT, monitor_url, receive, send, server_message, startup_message, test_pg};
use postgrejs_gateway_core::TOKEN_PARAMETER;
use postgrejs_gateway_core::agents::AgentLink;
use postgrejs_gateway_protocol::keys::{Keys, file_line, generate};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio_postgres::NoTls;

/// The tests share the server's one worker, so they take turns.
static TURN: Mutex<()> = Mutex::const_new(());

/// The worker's settings and the server's log level, every one of which a test may set.
const SETTINGS: [&str; 5] = [
    "postgrejs_agent.gateway",
    "postgrejs_agent.key_file",
    "postgrejs_agent.databases",
    "postgrejs_agent.token_address",
    "log_min_messages",
];

/// `host:port` of the server, or `None` after saying the test is skipped.
fn setup() -> Option<String> {
    let server = test_pg()?;
    if std::env::var_os("PGGATEWAY_TEST_EXTENSION").is_none() {
        eprintln!("skipped: PGGATEWAY_TEST_EXTENSION is not set");
        return None;
    }
    Some(server)
}

/// A connection to the server as `postgres`, which may `ALTER SYSTEM`.
async fn admin(server: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(&monitor_url(server), NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

/// Sets each of `settings` with `ALTER SYSTEM` and has the server read its configuration again.
async fn configure(admin: &tokio_postgres::Client, settings: &[(&str, &str)]) {
    for (name, value) in settings {
        let value = value.replace('\'', "''");
        admin
            .batch_execute(&format!("alter system set {name} = '{value}'"))
            .await
            .unwrap();
    }
    reload(admin).await;
}

/// Sets the worker's settings back and has the server read its configuration again.
async fn reset(admin: &tokio_postgres::Client) {
    for name in SETTINGS {
        admin
            .batch_execute(&format!("alter system reset {name}"))
            .await
            .unwrap();
    }
    reload(admin).await;
}

async fn reload(admin: &tokio_postgres::Client) {
    admin.batch_execute("select pg_reload_conf()").await.unwrap();
}

/// The process id in the name an agent registered under, which the worker gives as
/// `host/postgresql-<pid>`. On Linux, the process's title shows it is the server's worker: a
/// background worker without a database connection is not in `pg_stat_activity`.
fn worker_pid(link: &AgentLink) -> i32 {
    let pid = link
        .name
        .rsplit_once("/postgresql-")
        .and_then(|(_, pid)| pid.parse().ok())
        .unwrap_or_else(|| panic!("not the worker's name: {}", link.name));
    #[cfg(target_os = "linux")]
    {
        let title = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let title = String::from_utf8_lossy(&title);
        assert!(title.contains("postgrejs-agent"), "process {pid} is {title:?}");
    }
    pid
}

/// A key file the server's OS user can read, holding `key`.
fn key_file(key: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("postgrejs-agent-extension-{}.key", std::process::id()));
    write_key(&path, key);
    path
}

fn write_key(path: &PathBuf, key: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, key).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

/// The one agent registered with `proxy`, once it is there.
async fn the_agent(proxy: &Proxy) -> std::sync::Arc<AgentLink> {
    proxy.wait_for_agents(1).await;
    proxy.agents.links().remove(0)
}

/// Waits until the proxy's one agent is another than `id`, and returns it.
async fn another_agent(proxy: &Proxy, id: u64) -> std::sync::Arc<AgentLink> {
    timeout(WAIT, async {
        loop {
            let links = proxy.agents.links();
            if let [link] = &links[..]
                && link.id != id
            {
                return link.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the agent did not register again")
}

/// A connection to the server once it takes connections again, after a restart.
async fn admin_again(server: &str) -> tokio_postgres::Client {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok((client, connection)) = tokio_postgres::connect(&monitor_url(server), NoTls).await {
            tokio::spawn(connection);
            if client.batch_execute("select 1").await.is_ok() {
                return client;
            }
        }
        assert!(Instant::now() < deadline, "the server did not come back");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Sends `SIGKILL` to `pid`, through `sudo -n` when this process may not. `false` when neither
/// works.
fn kill(pid: i32) -> bool {
    let pid = pid.to_string();
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    run("kill", &["-KILL", &pid]) || run("sudo", &["-n", "kill", "-KILL", &pid])
}

fn gateway(proxy: &Proxy) -> String {
    format!("ws://{}", proxy.tunnel)
}

#[tokio::test]
async fn registers_relays_a_login_and_takes_a_new_key_on_a_reload() {
    let Some(server) = setup() else { return };
    let _turn = TURN.lock().await;
    let admin = admin(&server).await;
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let key = key_file(&proxy.key);
    configure(
        &admin,
        &[
            ("postgrejs_agent.gateway", &gateway(&proxy)),
            ("postgrejs_agent.key_file", key.to_str().unwrap()),
            ("postgrejs_agent.databases", "postgres"),
        ],
    )
    .await;

    // The worker that is running now registers, under the name of its own process.
    let link = the_agent(&proxy).await;
    worker_pid(&link);
    let databases: Vec<String> = link.databases().into_iter().map(|d| d.name).collect();
    assert_eq!(databases, ["postgres"]);

    // A login relayed through it reaches the server's own socket and is let in.
    let mut client = proxy.connect().await;
    send(&mut client, &startup_message("postgres", "postgres")).await;
    let reply = receive(&mut client).await;
    assert_eq!(
        reply[..9],
        *b"R\0\0\0\x08\0\0\0\0",
        "{:?}",
        String::from_utf8_lossy(&reply)
    );

    // A new key in the same file is read on a reload, without the worker starting again: once
    // the proxy knows only the new key, the agent registers again with it.
    let next = generate();
    write_key(&key, &next);
    reload(&admin).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    proxy.agents.set_keys(Keys::parse(&file_line(&next, &["*"])).unwrap());
    let again = another_agent(&proxy, link.id).await;
    assert_eq!(worker_pid(&again), worker_pid(&link));

    reset(&admin).await;
    let _ = std::fs::remove_file(key);
}

#[tokio::test]
async fn keeps_its_settings_through_errors_and_starts_again_on_a_new_gateway() {
    let Some(server) = setup() else { return };
    let _turn = TURN.lock().await;
    let admin = admin(&server).await;
    let a = Proxy::start(Duration::from_secs(15), None).await;
    let b = Proxy::start(Duration::from_secs(15), None).await;
    b.agents.set_keys(Keys::parse(&file_line(&a.key, &["*"])).unwrap());
    let key = key_file(&a.key);
    configure(
        &admin,
        &[
            ("postgrejs_agent.gateway", &gateway(&a)),
            ("postgrejs_agent.key_file", key.to_str().unwrap()),
            ("postgrejs_agent.databases", "postgres"),
        ],
    )
    .await;
    let first = the_agent(&a).await;
    let pid = worker_pid(&first);

    // Settings with errors change nothing: the same agent stays, in the same process.
    configure(&admin, &[("postgrejs_agent.gateway", "http://nowhere")]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(a.wait_for_agents(1).await, [first.id]);

    // Another gateway takes a new agent: the worker exits, and the postmaster starts it again.
    configure(&admin, &[("postgrejs_agent.gateway", &gateway(&b))]).await;
    a.wait_for_agents(0).await;
    let moved = the_agent(&b).await;
    assert_ne!(worker_pid(&moved), pid);

    reset(&admin).await;
    let _ = std::fs::remove_file(key);
}

#[tokio::test]
async fn comes_back_after_the_server_restarts_from_a_killed_worker() {
    let Some(server) = setup() else { return };
    let _turn = TURN.lock().await;
    let admin = admin(&server).await;
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let key = key_file(&proxy.key);
    configure(
        &admin,
        &[
            ("postgrejs_agent.gateway", &gateway(&proxy)),
            ("postgrejs_agent.key_file", key.to_str().unwrap()),
            ("postgrejs_agent.databases", "postgres"),
        ],
    )
    .await;
    let first = the_agent(&proxy).await;
    let pid = worker_pid(&first);

    if kill(pid) {
        // The tunnel ends with the process, and the worker the postmaster starts again registers.
        let again = another_agent(&proxy, first.id).await;
        assert_ne!(worker_pid(&again), pid);
        reset(&admin_again(&server).await).await;
    } else {
        eprintln!("skipped the kill: cannot send SIGKILL to the worker, not even through sudo -n");
        reset(&admin).await;
    }
    let _ = std::fs::remove_file(key);
}

/// The next message from the server on `pg`, as its type and body.
async fn next(pg: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    timeout(WAIT, pg.read_exact(&mut head)).await.unwrap().unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4];
    pg.read_exact(&mut body).await.unwrap();
    (head[0], body)
}

/// Presents `ticket` as a bearer token on the token route, straight to the server, and returns
/// the server's error.
async fn refused_on(route: &str, ticket: &str) -> String {
    let mut pg = TcpStream::connect(route).await.unwrap();
    pg.write_all(&startup_message("postgres", "postgres")).await.unwrap();
    let (kind, body) = next(&mut pg).await;
    assert_eq!(
        (kind, &body[..4]),
        (b'R', &[0, 0, 0, 10][..]),
        "the route asks for SASL"
    );
    let data = format!("n,,\x01auth=Bearer {ticket}\x01\x01");
    let mut response = b"OAUTHBEARER\0".to_vec();
    response.extend_from_slice(&(data.len() as u32).to_be_bytes());
    response.extend_from_slice(data.as_bytes());
    pg.write_all(&server_message(b'p', &response)).await.unwrap();
    loop {
        match next(&mut pg).await {
            // The refusal, answered with the separator, after which the server sends 28000.
            (b'R', body) if body[..4] == [0, 0, 0, 11] => {
                pg.write_all(&server_message(b'p', b"\x01")).await.unwrap();
            }
            (b'E', error) => return String::from_utf8_lossy(&error).into_owned(),
            (b'Z', _) => panic!("the server let the ticket in"),
            _ => {}
        }
    }
}

/// The server's messages until `ReadyForQuery`, as their type and body.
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

/// Logs in through `proxy` to `database` without a token, and returns the token the login
/// comes back with.
async fn token_of(proxy: &Proxy, database: &str) -> String {
    let mut first = proxy.connect().await;
    send(&mut first, &startup_message("postgres", database)).await;
    let name = format!("{TOKEN_PARAMETER}\0");
    until_ready(&mut first)
        .await
        .iter()
        .find_map(|(kind, body)| (*kind == b'S').then(|| body.strip_prefix(name.as_bytes())).flatten())
        .map(|value| String::from_utf8(value[..value.len() - 1].to_vec()).unwrap())
        .expect("the first login gets a token")
}

/// Logs in through `proxy` to `database` with `token`, and returns how the server says the
/// login was authenticated: `oauth:...` for a token login, `peer:...` or nothing for one the
/// proxy sent along the usual route instead.
async fn system_user(proxy: &Proxy, database: &str, token: &str) -> String {
    let mut client = proxy.connect_with(Some(token)).await;
    send(&mut client, &startup_message("postgres", database)).await;
    let messages = until_ready(&mut client).await;
    assert_eq!(messages[0], (b'R', vec![0, 0, 0, 0]));
    send(
        &mut client,
        &server_message(b'Q', b"select coalesce(system_user, '')\0"),
    )
    .await;
    let rows = until_ready(&mut client).await;
    let row = &rows.iter().find(|(kind, _)| *kind == b'D').expect("a row").1;
    String::from_utf8_lossy(&row[6..]).into_owned()
}

#[tokio::test]
async fn logs_a_token_in_through_the_shared_ticket_table() {
    let Some(server) = setup() else { return };
    let Ok(route) = std::env::var("PGGATEWAY_TEST_TOKEN_ROUTE") else {
        eprintln!("skipped: PGGATEWAY_TEST_TOKEN_ROUTE is not set");
        return;
    };
    let _turn = TURN.lock().await;
    let admin = admin(&server).await;
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let key = key_file(&proxy.key);
    configure(
        &admin,
        &[
            ("postgrejs_agent.gateway", &gateway(&proxy)),
            ("postgrejs_agent.key_file", key.to_str().unwrap()),
            ("postgrejs_agent.databases", "postgres"),
            ("postgrejs_agent.token_address", &route),
        ],
    )
    .await;
    let link = the_agent(&proxy).await;
    assert!(link.token_logins, "the worker found the token route");

    // The first login goes over the socket and comes back with a token. The second presents
    // it: the worker puts the ticket in the shared table, and the validator, in the backend,
    // takes it out.
    let token = token_of(&proxy, "postgres").await;
    let user = system_user(&proxy, "postgres", &token).await;
    assert!(user.starts_with("oauth:postgrejs-gateway:"), "{user}");

    // A ticket the table does not hold is refused, by the validator in the backend.
    let error = refused_on(&route, "never-issued").await;
    assert!(error.contains("C28000"), "{error}");

    reset(&admin).await;
    let _ = std::fs::remove_file(key);
}

#[tokio::test]
async fn drops_tickets_a_full_table_cannot_take() {
    let Some(server) = setup() else { return };
    let (Ok(route), Ok(rejected)) = (
        std::env::var("PGGATEWAY_TEST_TOKEN_ROUTE"),
        std::env::var("PGGATEWAY_TEST_REJECTED_DATABASE"),
    ) else {
        eprintln!("skipped: PGGATEWAY_TEST_TOKEN_ROUTE and PGGATEWAY_TEST_REJECTED_DATABASE are not set");
        return;
    };
    let _turn = TURN.lock().await;
    let admin = admin(&server).await;
    let max: i32 = admin
        .query_one("select current_setting('postgrejs_agent.max_tickets')::int", &[])
        .await
        .unwrap()
        .get(0);
    if max > 64 {
        eprintln!("skipped: postgrejs_agent.max_tickets is {max}, more than this test fills");
        return;
    }
    // Before the worker starts, which reads the server's databases when it registers.
    for statement in [
        format!("drop database if exists {rejected} with (force)"),
        format!("create database {rejected}"),
    ] {
        admin.batch_execute(&statement).await.unwrap();
    }
    let proxy = Proxy::start(Duration::from_secs(15), None).await;
    let key = key_file(&proxy.key);
    configure(
        &admin,
        &[
            ("postgrejs_agent.gateway", &gateway(&proxy)),
            ("postgrejs_agent.key_file", key.to_str().unwrap()),
            ("postgrejs_agent.databases", "*"),
            ("postgrejs_agent.token_address", &route),
        ],
    )
    .await;
    assert!(the_agent(&proxy).await.token_logins, "the worker found the token route");

    // Token logins to the database the token route rejects: the worker keeps each one's ticket,
    // the server refuses the login before it asks for the ticket, and the proxy sends the login
    // along the usual route. The tickets stay in the table until they expire.
    let token = token_of(&proxy, &rejected).await;
    let filled = Instant::now();
    for _ in 0..max {
        let user = system_user(&proxy, &rejected, &token).await;
        assert!(!user.starts_with("oauth:"), "{user}");
    }

    // The table is full: the next ticket is dropped, the validator refuses the login, and the
    // proxy sends it along the usual route.
    let token = token_of(&proxy, "postgres").await;
    let user = system_user(&proxy, "postgres", &token).await;
    assert!(!user.starts_with("oauth:"), "a full table took a ticket: {user}");
    assert!(
        filled.elapsed() < Duration::from_secs(25),
        "the tickets expired before the check"
    );

    // Once the tickets expire, thirty seconds after they were issued, there is room again.
    let deadline = filled + Duration::from_secs(45);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let user = system_user(&proxy, "postgres", &token).await;
        if user.starts_with("oauth:postgrejs-gateway:") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the table had no room after the tickets expired"
        );
    }

    reset(&admin).await;
    admin
        .batch_execute(&format!("drop database {rejected} with (force)"))
        .await
        .unwrap();
    let _ = std::fs::remove_file(key);
}

/// What the server has written to standard error, where the worker's lines go without a logging
/// collector. `pg_ctlcluster` points it at a file, which the server can read back.
#[cfg(target_os = "linux")]
async fn server_log(admin: &tokio_postgres::Client) -> String {
    admin
        .query_one("select pg_read_file('/proc/self/fd/2')", &[])
        .await
        .unwrap()
        .get(0)
}

/// Waits for `text` in what the server logs after the first `from` bytes.
#[cfg(target_os = "linux")]
async fn logged(admin: &tokio_postgres::Client, from: usize, text: &str) {
    let deadline = Instant::now() + WAIT;
    while !server_log(admin).await[from..].contains(text) {
        assert!(Instant::now() < deadline, "the server's log does not say {text:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// PostgreSQL 19 has a level for each type of process, so there the test sets the one for
/// background workers apart from the rest.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn logs_debug_lines_when_log_min_messages_asks_for_them() {
    let _turn = TURN.lock().await;
    let Some(server) = setup() else { return };
    let admin = admin_again(&server).await;
    let version: i32 = admin
        .query_one("select current_setting('server_version_num')::int", &[])
        .await
        .unwrap()
        .get(0);
    let (without, with) = if version >= 190000 {
        ("debug1,bgworker:warning", "warning,bgworker:debug1")
    } else {
        ("warning", "debug1")
    };
    let key = key_file(&generate());
    let key_path = key.to_string_lossy();

    // Nothing listens on port 1, so the worker keeps failing and waiting. It writes the wait at
    // debug, right after the failure.
    let from = server_log(&admin).await.len();
    configure(
        &admin,
        &[
            ("log_min_messages", without),
            ("postgrejs_agent.gateway", "ws://127.0.0.1:1"),
            ("postgrejs_agent.key_file", &key_path),
            ("postgrejs_agent.databases", "*"),
        ],
    )
    .await;
    logged(&admin, from, "cannot open a tunnel to ws://127.0.0.1:1").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let quiet = server_log(&admin).await;
    assert!(
        !quiet[from..].contains("dialling ws://127.0.0.1:1"),
        "{}",
        &quiet[from..]
    );

    configure(&admin, &[("log_min_messages", with)]).await;
    logged(&admin, quiet.len(), "dialling ws://127.0.0.1:1").await;

    reset(&admin).await;
    let _ = std::fs::remove_file(key);
}

#[tokio::test]
async fn refuses_tokens_where_the_library_is_not_preloaded() {
    let (Ok(server), Ok(route)) = (
        std::env::var("PGGATEWAY_TEST_UNLOADED_PG"),
        std::env::var("PGGATEWAY_TEST_UNLOADED_ROUTE"),
    ) else {
        eprintln!("skipped: PGGATEWAY_TEST_UNLOADED_PG and PGGATEWAY_TEST_UNLOADED_ROUTE are not set");
        return;
    };
    let error = refused_on(&route, "never-issued").await;
    assert!(error.contains("C28000"), "{error}");

    // The reason is in the server's log, and only there.
    assert!(!error.contains("shared_preload_libraries"), "{error}");
    let admin = admin(&server).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let log: String = admin
            .query_one("select pg_read_file(pg_current_logfile())", &[])
            .await
            .unwrap()
            .get(0);
        if log.contains("postgrejs_agent must be in shared_preload_libraries for token logins") {
            break;
        }
        assert!(Instant::now() < deadline, "the server's log does not say why");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
