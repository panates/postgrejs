//! Sessions in a state database shared by two proxies, against the PostgreSQL that
//! `PGGATEWAY_TEST_PG` names as `host:port` (the `postgres` role must get in without a
//! password and may create databases). Each test makes a database of its own and drops it after.
//! Without the variable the tests pass without doing anything, and say so.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{SUBPROTOCOL_V1, WAIT, close_code, config, fake_upstream, log_in};
use fastwebsockets::Frame;
use postgrejs_gateway_core::session::{Sessions, Settings};
use postgrejs_gateway_core::state::StateDb;
use postgrejs_gateway_core::{CLOSE_LOGOUT, CLOSE_SESSION_ENDED, Config, serve_with};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};

/// A database of the test's own, dropped when this is.
struct TestDb {
    server: String,
    name: String,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let Ok(server) = std::env::var("PGGATEWAY_TEST_PG") else {
            eprintln!("skipped: PGGATEWAY_TEST_PG is not set");
            return None;
        };
        let name = format!(
            "postgrejs_gateway_state_{}",
            postgrejs_gateway_core::token::random_hex(6)
        );
        let admin = connect(&url(&server, "postgres")).await;
        admin.batch_execute(&format!("create database {name}")).await.unwrap();
        Some(TestDb { server, name })
    }

    fn url(&self) -> String {
        url(&self.server, &self.name)
    }

    async fn client(&self) -> Client {
        connect(&self.url()).await
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let admin_url = url(&self.server, "postgres");
        let name = self.name.clone();
        // A runtime of its own: the test's is shutting down.
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async move {
                let admin = connect(&admin_url).await;
                let _ = admin
                    .batch_execute(&format!("drop database if exists {name} with (force)"))
                    .await;
            });
        })
        .join()
        .unwrap();
    }
}

fn url(server: &str, database: &str) -> String {
    format!("postgres://postgres@{server}/{database}")
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

/// A proxy on the state database `db`, with a fake PostgreSQL of its own.
async fn proxy(db: &TestDb, settings: Settings) -> (SocketAddr, Arc<Sessions>, TcpListener) {
    let store = StateDb::connect(&db.url(), None).await.unwrap();
    let sessions = Sessions::with_store(settings, store, "test").await.unwrap();
    let (upstream, addr) = fake_upstream().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    let config = Config {
        sessions: settings,
        ..config(addr)
    };
    tokio::spawn(serve_with(listener, config, sessions.clone()));
    (relay, sessions, upstream)
}

async fn count(client: &Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).await.unwrap().get(0)
}

#[tokio::test]
async fn creates_the_schema_once_however_many_proxies_start() {
    let Some(db) = TestDb::create().await else { return };
    let url = db.url();
    let (a, b) = tokio::join!(StateDb::connect(&url, None), StateDb::connect(&url, None));
    a.unwrap();
    b.unwrap();
    StateDb::connect(&url, None).await.unwrap();
    let client = db.client().await;
    assert_eq!(count(&client, "select count(*) from gateway.version").await, 1);

    assert_eq!(count(&client, "select version::bigint from gateway.version").await, 2);

    client
        .batch_execute("update gateway.version set version = 3")
        .await
        .unwrap();
    let err = StateDb::connect(&url, None).await.unwrap_err();
    assert!(err.to_string().contains("schema version 3"), "{err}");
}

/// A database a version 1 proxy made gets the proxies table, and keeps its sessions.
#[tokio::test]
async fn brings_a_version_1_schema_up_to_date() {
    let Some(db) = TestDb::create().await else { return };
    let url = db.url();
    StateDb::connect(&url, None).await.unwrap();
    let client = db.client().await;
    client
        .batch_execute(
            "drop table gateway.proxies;
             update gateway.version set version = 1;
             insert into gateway.sessions (sid, role, database, expires_at)
               values (gen_random_uuid(), 'alice', 'shop', now() + interval '1 hour')",
        )
        .await
        .unwrap();
    StateDb::connect(&url, None).await.unwrap();
    assert_eq!(count(&client, "select version::bigint from gateway.version").await, 2);
    assert_eq!(count(&client, "select count(*) from gateway.proxies").await, 0);
    assert_eq!(count(&client, "select count(*) from gateway.sessions").await, 1);
}

#[tokio::test]
async fn lists_the_proxies_that_keep_their_row_fresh() {
    let Some(db) = TestDb::create().await else { return };
    let state = StateDb::connect(&db.url(), None).await.unwrap();
    let fresh = Duration::from_secs(60);
    state.advertise("10.0.1.8:9443", "b/2").await.unwrap();
    state.advertise("10.0.1.7:9443", "a/1").await.unwrap();
    state.advertise("10.0.1.7:9443", "a/1").await.unwrap();
    assert_eq!(state.proxies(fresh).await.unwrap(), ["10.0.1.7:9443", "10.0.1.8:9443"]);

    let client = db.client().await;
    client
        .batch_execute("update gateway.proxies set seen_at = now() - interval '2 minutes' where proxy = 'b/2'")
        .await
        .unwrap();
    assert_eq!(state.proxies(fresh).await.unwrap(), ["10.0.1.7:9443"]);
    assert_eq!(count(&client, "select count(*) from gateway.proxies").await, 1);

    state.withdraw("10.0.1.7:9443").await.unwrap();
    assert!(state.proxies(fresh).await.unwrap().is_empty());
}

#[tokio::test]
async fn lets_a_token_from_one_proxy_join_on_another() {
    let Some(db) = TestDb::create().await else { return };
    let (relay_a, sessions_a, upstream_a) = proxy(&db, Settings::default()).await;
    let (relay_b, sessions_b, upstream_b) = proxy(&db, Settings::default()).await;

    let (_a, _pg_a, token) = log_in(relay_a, &upstream_a, &[SUBPROTOCOL_V1]).await;
    let sid = sessions_a.check(&token).await.unwrap().sid;
    // Proxy B has never seen the session or proxy A's key: both come from the database.
    assert_eq!(sessions_b.check(&token).await.unwrap().sid, sid);

    let presented = format!("postgrejs.token.{token}");
    let (_b, _pg_b, renewed) = log_in(relay_b, &upstream_b, &[SUBPROTOCOL_V1, &presented]).await;
    assert_eq!(sessions_a.check(&renewed).await.unwrap().sid, sid);
    assert_eq!(
        count(&db.client().await, "select count(*) from gateway.sessions").await,
        1
    );
}

#[tokio::test]
async fn logs_out_on_one_proxy_and_closes_the_session_on_the_other() {
    let Some(db) = TestDb::create().await else { return };
    let (relay_a, _sessions_a, upstream_a) = proxy(&db, Settings::default()).await;
    let (relay_b, _sessions_b, upstream_b) = proxy(&db, Settings::default()).await;

    let (mut a, _pg_a, token) = log_in(relay_a, &upstream_a, &[SUBPROTOCOL_V1]).await;
    let presented = format!("postgrejs.token.{token}");
    let (mut b, _pg_b, _) = log_in(relay_b, &upstream_b, &[SUBPROTOCOL_V1, &presented]).await;

    a.write_frame(Frame::close(CLOSE_LOGOUT, b"")).await.unwrap();
    let frame = timeout(WAIT, b.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
}

#[tokio::test]
async fn revokes_with_plain_sql() {
    let Some(db) = TestDb::create().await else { return };
    let (relay, _sessions, upstream) = proxy(&db, Settings::default()).await;
    let (mut client, _pg, _) = log_in(relay, &upstream, &[SUBPROTOCOL_V1]).await;

    db.client()
        .await
        .batch_execute("delete from gateway.sessions where role = 'alice'")
        .await
        .unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
}

/// A revocation whose notification never arrives, as when the listening connection has died
/// without the proxy knowing, still ends the session within a round of upkeep.
#[tokio::test]
async fn ends_a_session_revoked_while_its_notification_was_lost() {
    let Some(db) = TestDb::create().await else { return };
    let settings = Settings {
        idle_timeout: Duration::from_secs(1),
        ..Settings::default()
    };
    let (relay, _sessions, upstream) = proxy(&db, settings).await;
    let (mut client, _pg, _) = log_in(relay, &upstream, &[SUBPROTOCOL_V1]).await;

    // The trigger that sends the notification is off for this one delete.
    db.client()
        .await
        .batch_execute(
            "begin;
             alter table gateway.sessions disable trigger revoke;
             delete from gateway.sessions where role = 'alice';
             alter table gateway.sessions enable trigger revoke;
             commit",
        )
        .await
        .unwrap();
    let frame = timeout(WAIT, client.read_frame()).await.unwrap().unwrap();
    assert_eq!(close_code(&frame), CLOSE_SESSION_ENDED);
}

/// A session in use stays however long it lives; one nobody uses is swept after the idle timeout.
#[tokio::test]
async fn sweeps_only_the_sessions_nobody_uses() {
    let Some(db) = TestDb::create().await else { return };
    let settings = Settings {
        idle_timeout: Duration::from_secs(1),
        ..Settings::default()
    };
    let (relay, sessions, upstream) = proxy(&db, settings).await;
    let (_kept, _pg1, kept_token) = log_in(relay, &upstream, &[SUBPROTOCOL_V1]).await;
    let (left, pg2, left_token) = log_in(relay, &upstream, &[SUBPROTOCOL_V1]).await;
    drop(left);
    drop(pg2);

    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(sessions.check(&kept_token).await.is_ok());
    assert!(sessions.check(&left_token).await.is_err());
    assert_eq!(
        count(&db.client().await, "select count(*) from gateway.sessions").await,
        1
    );
}

/// Two proxies sharing a state database tell their agents about each other. One that withdraws
/// leaves the list at once, and one that stops without a word leaves it after two rounds and a
/// half.
#[tokio::test]
async fn tells_each_proxy_s_agents_about_the_others() {
    let Some(db) = TestDb::create().await else { return };
    let round = Duration::from_millis(100);
    let state = StateDb::connect(&db.url(), None).await.unwrap();
    let a = postgrejs_gateway_core::agents::Agents::new(Default::default());
    let b = postgrejs_gateway_core::agents::Agents::new(Default::default());
    let c = postgrejs_gateway_core::agents::Agents::new(Default::default());
    let spawn = |agents: &Arc<postgrejs_gateway_core::agents::Agents>, address: Option<&str>| {
        postgrejs_gateway_core::peers::spawn(
            state.clone(),
            agents.clone(),
            address.map(str::to_string),
            "test".into(),
            round,
        )
    };
    let until = async |agents: &postgrejs_gateway_core::agents::Agents, expected: &[&str]| {
        timeout(WAIT, async {
            while agents.proxies() != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{:?} is not {expected:?}", agents.proxies()));
    };
    let ta = spawn(&a, Some("10.0.1.7:9443"));
    let tb = spawn(&b, Some("10.0.1.8:9443"));
    // A proxy that advertises nothing still tells its agents about the others.
    let tc = spawn(&c, None);
    let both = ["10.0.1.7:9443", "10.0.1.8:9443"];
    until(&a, &both).await;
    until(&b, &both).await;
    until(&c, &both).await;
    assert_eq!(a.address().as_deref(), Some("10.0.1.7:9443"));
    assert_eq!(c.address(), None);

    ta.abort();
    state.withdraw("10.0.1.7:9443").await.unwrap();
    until(&b, &["10.0.1.8:9443"]).await;

    tb.abort();
    until(&c, &[]).await;
    tc.abort();
}

/// A port that forwards to a server, until it is told to go silent or to close.
struct Forwarder {
    addr: String,
    /// Set, connections made from then on are taken and never answered.
    silent: Arc<std::sync::atomic::AtomicBool>,
    pipes: Arc<std::sync::Mutex<tokio::task::JoinSet<()>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Forwarder {
    async fn to(server: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let silent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pipes = Arc::new(std::sync::Mutex::new(tokio::task::JoinSet::new()));
        let (server, quiet, spawned) = (server.to_string(), silent.clone(), pipes.clone());
        let task = tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let server = server.clone();
                let quiet = quiet.load(std::sync::atomic::Ordering::Relaxed);
                spawned.lock().unwrap().spawn(async move {
                    if quiet {
                        let _held = client;
                        return std::future::pending().await;
                    }
                    let mut upstream = tokio::net::TcpStream::connect(&server).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        Forwarder {
            addr,
            silent,
            pipes,
            task,
        }
    }

    /// Closes every connection through it, and answers no new one.
    fn go_silent(&self) {
        self.silent.store(true, std::sync::atomic::Ordering::Relaxed);
        self.pipes.lock().unwrap().abort_all();
    }

    /// Closes the port and every connection through it.
    async fn close(self) {
        self.task.abort();
        let _ = self.task.await;
        self.pipes.lock().unwrap().abort_all();
    }
}

/// The readiness check answers while the database does, and says why once it does not: silent
/// for longer than it waits, or refusing the connection.
#[tokio::test]
async fn tells_whether_the_database_answers() {
    let Some(db) = TestDb::create().await else { return };
    let forwarder = Forwarder::to(&db.server).await;
    let state = StateDb::connect(&url(&forwarder.addr, &db.name), None).await.unwrap();
    state.ping(WAIT).await.unwrap();

    forwarder.go_silent();
    // The first check may still find the connection that just closed.
    let _ = state.ping(Duration::from_millis(300)).await;
    let late = state.ping(Duration::from_millis(300)).await.unwrap_err().to_string();
    assert_eq!(late, "no answer within 300ms");

    forwarder.close().await;
    let refused = state.ping(WAIT).await.unwrap_err().to_string();
    assert!(!refused.contains("no answer"), "{refused}");
}
