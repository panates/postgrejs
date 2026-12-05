//! Sessions in a state database shared by two proxies, against the PostgreSQL that
//! `POSTGREJS_GATEWAY_TEST_PG` names as `host:port` (the `postgres` role must get in without a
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
        let Ok(server) = std::env::var("POSTGREJS_GATEWAY_TEST_PG") else {
            eprintln!("skipped: POSTGREJS_GATEWAY_TEST_PG is not set");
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
    let store = StateDb::connect(&db.url()).await.unwrap();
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
    let (a, b) = tokio::join!(StateDb::connect(&url), StateDb::connect(&url));
    a.unwrap();
    b.unwrap();
    StateDb::connect(&url).await.unwrap();
    let client = db.client().await;
    assert_eq!(count(&client, "select count(*) from gateway.version").await, 1);

    client
        .batch_execute("update gateway.version set version = 2")
        .await
        .unwrap();
    let err = StateDb::connect(&url).await.unwrap_err();
    assert!(err.to_string().contains("schema version 2"), "{err}");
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
